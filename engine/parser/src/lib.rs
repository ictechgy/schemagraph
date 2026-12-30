//! schemagraph-parser — SQL 몸체를 파싱해 의존 간선을 만든다.
//!
//! reader는 원문만 옮기고, 몸체의 의미는 여기서 해석한다 — 그래프 의미론의
//! 권위는 엔진 한 곳에 있다(DESIGN.md "파싱은 단일 소스"). 파싱 실패는
//! 숨기지 않고 limitation으로 실측해 돌려준다.
//!
//! 뷰는 스키마·스코프별로 컬럼을 해석하고, 절차형 몸체는 지원하는 SQL 문장을
//! 추출한다. 값의 계보와 조건절의 읽기 의존성을 구분하고 미해석은 진단한다.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::ControlFlow;

use identifiers::SqlTrim;
use schemagraph_core::{Edge, EdgeKind, Evidence, EvidenceLayer, Graph, VertexId, VertexKind};
use schemagraph_source::document::{CatalogDocument, ObjectDoc, RoutineDoc};
use schemagraph_source::names::NameCase;
use sqlparser::ast::{
    visit_expressions, visit_statements, CopySource, Expr, ObjectName, Statement, TableFactor,
    TableObject, TableWithJoins, UpdateTableFromKind,
};
use sqlparser::dialect::{
    Dialect, GenericDialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
};

mod body_relations;
mod builtins;
mod cache;
mod comments;
mod constant_sql;
mod cte_target;
mod ddl;
mod defaults;
mod identifiers;
mod mysql_text;
mod parse_limits;
pub use cache::{BodyCache, BodyResult, CacheContext};
mod scope;
#[cfg(test)]
mod scope_tests;
mod sequences;
mod sqlite;

/// document의 몸체들을 파싱해 그래프에 간선을 보강한다.
///
/// 반환값은 (간선을 만든 객체 수, 실패·주의로 limitation에 실을 메시지들).
/// 호출자가 limitations를 그래프에 싣는다 — 여기서 직접 싣지 않는 이유는
/// reader가 이미 싣은 한계와 순서를 섞지 않기 위해서다.
///
/// 문장마다 연산 사슬 길이에 상한을 두고 넘는 문장은 파싱하지 않지만, 상한 안의
/// 사슬도 분석 재귀가 release(aarch64) 기준 최대 166MiB 스택을 쓸 수 있다. 신뢰할 수
/// 없는 SQL을 다루는 호출자는 그만한 스택의 스레드에서 부른다(CLI는 512MiB).
pub fn enrich_from_document(g: &mut Graph, doc: &CatalogDocument) -> (usize, Vec<String>) {
    enrich_with_cache(g, doc, None)
}

/// 현재 카탈로그에 유효한 몸체 결과만 재사용해 구조·통계 갱신을 보존한다.
pub fn enrich_with_cache(
    g: &mut Graph,
    doc: &CatalogDocument,
    mut cache: Option<&mut dyn BodyCache>,
) -> (usize, Vec<String>) {
    let dialect = dialect_for(&doc.dialect);
    let _spelling = identifiers::Spelling::for_dialect(&doc.dialect).enter();
    // Oracle의 미인용 식별자는 대문자로 접힌다 — 카탈로그는 ORDERS인데 몸체는
    // orders라 정확 일치가 없다. 대소문자 구분 방언(PG 등)에 켜면 다른
    // 객체를 잘못 가리키므로 접힘 의미론이 확실한 방언에만 켠다.
    let ci = relation_names_fold_case(doc);
    // 다중 테이블 DELETE의 대상이 별칭과 대소문자만 다를 때의 비교 규칙. MySQL 별칭은 CTE 이름과
    // 같은 `lower_case_table_names` 경계로 비교하고, 다른 방언은 문서로 알 수 없다(`aliased_relation`).
    let names = NameRules {
        alias_case: cte_target::name_case(doc),
        folding: identifiers::Folding::for_dialect(&doc.dialect),
    };
    let format_shadowed = matches!(doc.dialect.as_str(), "postgres" | "postgresql")
        && doc
            .schemas
            .iter()
            .flat_map(|schema| &schema.routines)
            .any(|routine| routine.name.eq_ignore_ascii_case("format"));
    let catalog_index = scope::CatalogIndex::new(doc);
    let mut enriched = 0usize;
    let mut unavailable = 0usize;
    let mut notes: Vec<String> = Vec::new();

    notes.extend(unrecognized_dialect_note(doc));

    // 컬럼 기본값은 routine/view 몸체 캐시의 소유가 아니다. 현재 카탈로그에서 매번 읽는다.
    defaults::enrich(g, doc, &catalog_index, dialect.as_ref(), ci, &mut notes);

    for schema in &doc.schemas {
        for obj in &schema.objects {
            if matches!(obj.kind.as_str(), "view" | "materialized-view") {
                let kind = if obj.kind == "view" {
                    VertexKind::View
                } else {
                    VertexKind::MaterializedView
                };
                if let Some(owner) = resolve_object(
                    g,
                    &schema.name,
                    &obj.name,
                    kind,
                    &obj.kind,
                    catalog_index.lookup(false),
                ) {
                    // 캐시 키는 재사용·저장에만 쓰인다. 캐시가 없으면 만들지 않는다.
                    let context = obj
                        .body
                        .as_deref()
                        .filter(|_| cache.is_some())
                        .map(|body| catalog_index.cache_context(g, &owner, body));
                    if !cache::reuse(
                        &mut cache,
                        g,
                        &owner,
                        obj.body.as_deref(),
                        context.as_ref(),
                        &mut notes,
                        &mut enriched,
                    ) {
                        let note_start = notes.len();
                        let enriched_start = enriched;
                        // 수집한 정의에는 뷰를 만든 세션의 경로가 없다.
                        let search_path = SearchPath::undeclared(doc, &schema.name);
                        notes.extend(scope::enrich_view(
                            g,
                            &catalog_index,
                            &schema.name,
                            obj,
                            &owner,
                            dialect.as_ref(),
                            search_path.as_ref(),
                        ));
                        enriched += usize::from(obj.body.is_some());
                        cache::save(
                            &mut cache,
                            g,
                            &owner,
                            obj.body.as_deref(),
                            context.as_ref(),
                            cache::BodyOutcome {
                                notes: &notes[note_start..],
                                enriched: enriched - enriched_start,
                                dml_origins: catalog_index.take_dml_origins(&owner),
                            },
                        );
                    }
                }
            }
            for trg in &obj.triggers {
                // document_to_graph가 멤버 이름 충돌을 `name@kind`로 분리한다 —
                // 같은 규칙으로 실제 정점 id를 찾고, 못 찾으면 유령 간선 대신
                // notes로 남긴다.
                let Some(trigger_id) = resolve_member(
                    g,
                    &schema.name,
                    &obj.name,
                    &trg.name,
                    VertexKind::Trigger,
                    "trigger",
                    catalog_index.lookup(ci),
                ) else {
                    notes.push(format!(
                        "trigger {}.{}.{}: vertex not found (name collision?); body edges omitted",
                        schema.name, obj.name, trg.name
                    ));
                    continue;
                };
                let Some(body) = trg.body.as_ref().filter(|b| !b.sql_trim().is_empty()) else {
                    unavailable += 1;
                    record_body(
                        g,
                        &trigger_id,
                        None,
                        schemagraph_core::AnalysisState::Unsupported,
                        "SG_BODY_UNAVAILABLE",
                        &["trigger definition was not collected".into()],
                        &[],
                    );
                    continue;
                };
                let context = cache
                    .is_some()
                    .then(|| catalog_index.cache_context(g, &trigger_id, body));
                if cache::reuse(
                    &mut cache,
                    g,
                    &trigger_id,
                    Some(body),
                    context.as_ref(),
                    &mut notes,
                    &mut enriched,
                ) {
                    continue;
                }
                let note_start = notes.len();
                let enriched_start = enriched;
                let mut state = schemagraph_core::AnalysisState::Complete;
                let mut record_body_diagnostics = Vec::new();
                let search_path = SearchPath::undeclared(doc, &schema.name);
                let parsed_body = match doc.dialect.as_str() {
                    "db2" => parse_db2_trigger_body(dialect.as_ref(), body),
                    "informix" => parse_informix_trigger_body(dialect.as_ref(), body),
                    _ => parse_trigger_body(
                        dialect.as_ref(),
                        body,
                        doc.dialect == "sqlserver" || doc.dialect == "mssql",
                        doc.dialect == "sqlite",
                        names,
                    ),
                };
                match parsed_body {
                    Ok(mut parsed) => {
                        apply_trigger(
                            g,
                            BodyContext {
                                catalog: &catalog_index,
                                schema: &schema.name,
                                ci,
                                body_hash: scope::body_hash(body),
                                sqlserver_trigger: doc.dialect == "sqlserver"
                                    || doc.dialect == "mssql",
                                search_path: search_path.as_ref(),
                            },
                            &obj.name,
                            &trigger_id,
                            &mut parsed,
                            &mut notes,
                        );
                        if parsed.partial {
                            state = schemagraph_core::AnalysisState::Partial;
                        }
                        let diagnostics = parsed.diagnostics.clone();
                        enriched += 1;
                        record_body_diagnostics = diagnostics;
                    }
                    Err(msg) => {
                        state = schemagraph_core::AnalysisState::Unsupported;
                        notes.push(format!("trigger {trigger_id} body parse failed: {msg}"));
                    }
                }
                if let Some(path) = &search_path {
                    let undecided = path.undecided(g, &trigger_id, catalog_index.lookup(false));
                    notes.extend(
                        undecided
                            .iter()
                            .map(|diagnostic| diagnostic.message.clone()),
                    );
                    record_body_diagnostics.extend(undecided);
                }
                notes.extend(
                    mysql_limitations(dialect.as_ref(), body)
                        .into_iter()
                        .map(|message| format!("trigger {trigger_id}: {message}")),
                );
                record_body(
                    g,
                    &trigger_id,
                    Some(body),
                    state,
                    "SG_BODY_PARTIAL",
                    &notes[note_start..],
                    &record_body_diagnostics,
                );
                notes.extend(diagnostic_limitation(
                    &format!("trigger {trigger_id}"),
                    &record_body_diagnostics,
                    &notes[note_start..],
                ));
                cache::save(
                    &mut cache,
                    g,
                    &trigger_id,
                    Some(body),
                    context.as_ref(),
                    cache::BodyOutcome {
                        notes: &notes[note_start..],
                        enriched: enriched - enriched_start,
                        dml_origins: catalog_index.take_dml_origins(&trigger_id),
                    },
                );
            }
        }
        for routine in &schema.routines {
            let (kind, suffix) = match routine.kind.as_str() {
                "procedure" => (VertexKind::Procedure, "procedure"),
                "package" => (VertexKind::Package, "package"),
                "query" => (VertexKind::Query, "query"),
                _ => (VertexKind::Function, "function"),
            };
            // 패키지 멤버는 schema.pkg.member 정점 — schema 직속이 아니다.
            let owner = resolve_routine_vertex(
                g,
                &schema.name,
                routine,
                kind,
                suffix,
                catalog_index.lookup(ci),
            );
            let Some(owner) = owner else {
                notes.push(format!(
                    "routine {}.{}: vertex not found; body edges omitted",
                    schema.name, routine.name
                ));
                continue;
            };
            let Some(body) = routine
                .body
                .as_ref()
                .filter(|b| routine.kind == "query" || !b.sql_trim().is_empty())
            else {
                unavailable += 1;
                record_body(
                    g,
                    &owner,
                    None,
                    schemagraph_core::AnalysisState::Unsupported,
                    "SG_BODY_UNAVAILABLE",
                    &["routine definition was not collected".into()],
                    &[],
                );
                continue;
            };
            let context = cache
                .is_some()
                .then(|| catalog_index.cache_context(g, &owner, body));
            if cache::reuse(
                &mut cache,
                g,
                &owner,
                Some(body),
                context.as_ref(),
                &mut notes,
                &mut enriched,
            ) {
                continue;
            }
            let note_start = notes.len();
            let enriched_start = enriched;
            if routine.kind == "query" && scope::is_select(dialect.as_ref(), body) {
                let object = ObjectDoc {
                    name: routine.name.clone(),
                    kind: "query".into(),
                    columns: vec![],
                    constraints: vec![],
                    indexes: vec![],
                    triggers: vec![],
                    body: Some(body.clone()),
                    usage: None,
                };
                notes.extend(scope::enrich_view(
                    g,
                    &catalog_index,
                    &schema.name,
                    &object,
                    &owner,
                    dialect.as_ref(),
                    // 쿼리 파일의 스키마는 설정이 정했다.
                    None,
                ));
                enriched += 1;
                cache::save(
                    &mut cache,
                    g,
                    &owner,
                    Some(body),
                    context.as_ref(),
                    cache::BodyOutcome {
                        notes: &notes[note_start..],
                        enriched: enriched - enriched_start,
                        dml_origins: catalog_index.take_dml_origins(&owner),
                    },
                );
                continue;
            }
            // 정의문이 선언한 search_path 순서로 한 부분 이름을 찾는다. 경로의 불확실한 항목에
            // 실제로 기댄 이름은 해석을 마친 뒤 note로 남긴다.
            let search_path = routine_search_path(&doc.dialect, body, |name| {
                doc.schemas.iter().any(|schema| schema.name == name)
            })
            // 가져온 쿼리 파일의 스키마는 저장된 routine의 소유 스키마가 아니라 이 규칙이 없다.
            .or_else(|| {
                (routine.kind != "query")
                    .then(|| SearchPath::undeclared(doc, &schema.name))
                    .flatten()
            });
            let mut state = schemagraph_core::AnalysisState::Complete;
            let mut record_body_diagnostics = Vec::new();
            (|| {
                if matches!(doc.dialect.as_str(), "db2" | "informix")
                    && catalog_routine_language_allowed(&doc.dialect, routine.language.as_deref())
                {
                    let (mut parsed, unextracted) = parse_catalog_routine_body(&doc.dialect, body);
                    let partial = apply_routine(
                        g,
                        BodyContext {
                            catalog: &catalog_index,
                            schema: &schema.name,
                            ci,
                            body_hash: scope::body_hash(body),
                            sqlserver_trigger: false,
                            search_path: search_path.as_ref(),
                        },
                        &owner,
                        &mut parsed,
                        &mut notes,
                    );
                    if partial {
                        state = schemagraph_core::AnalysisState::Partial;
                    }
                    record_body_diagnostics = parsed.diagnostics.clone();
                    if unextracted > 0 {
                        notes.push(format!(
                        "routine {owner}: body statement(s) {unextracted} could not be extracted"
                    ));
                    }
                    enriched += 1;
                    return;
                }
                if matches!(doc.dialect.as_str(), "db2" | "informix") {
                    state = schemagraph_core::AnalysisState::Unsupported;
                    let language = routine.language.as_deref().unwrap_or("unknown");
                    notes.push(format!(
                    "routine {owner}: language {language} is unsupported for {0} catalog parsing — body edges omitted",
                    doc.dialect
                ));
                    return;
                }
                match routine.language.as_deref() {
                    // SQL 언어 함수는 몸체가 그대로 SQL이라 파싱 가능 — 나머지
                    // 언어는 몸체 문법이 SQL이 아니라 미지원으로 보고한다.
                    Some("sql") | None => {
                        match parse_routine_body(dialect.as_ref(), body, names) {
                            Ok(mut parsed) => {
                                let partial = apply_routine(
                                    g,
                                    BodyContext {
                                        catalog: &catalog_index,
                                        schema: &schema.name,
                                        ci,
                                        body_hash: scope::body_hash(body),
                                        sqlserver_trigger: false,
                                        search_path: search_path.as_ref(),
                                    },
                                    &owner,
                                    &mut parsed,
                                    &mut notes,
                                );
                                if partial {
                                    state = schemagraph_core::AnalysisState::Partial;
                                }
                                record_body_diagnostics = parsed.diagnostics.clone();
                                enriched += 1;
                            }
                            Err(msg) => {
                                // 도매 파싱이 실패한 몸체 — T-SQL의 DECLARE/IF/TRY
                                // 같은 절차형 구문이 섞이면 sqlparser가 문장 목록째
                                // 거부한다. 문장 추출로 부분 복구해 파싱된 문장의
                                // 간선만 취하고, 미추출은 limitation으로 센다.
                                let (mut parsed, unextracted) = parse_procedural_body(
                                    dialect.as_ref(),
                                    body,
                                    constant_sql::dialect(&doc.dialect),
                                    format_shadowed,
                                    names,
                                );
                                // 간선이 없어도 부분 분석으로 표시한 진단(MySQL이 거절하는 DELETE 등)은
                                // 파싱 실패가 아니라 분석 결과다.
                                if parsed.has_edges() || parsed.partial || unextracted > 0 {
                                    if !parsed.has_edges() && parsed.partial {
                                        state = schemagraph_core::AnalysisState::Partial;
                                    }
                                    if parsed.has_edges() {
                                        let partial = apply_routine(
                                            g,
                                            BodyContext {
                                                catalog: &catalog_index,
                                                schema: &schema.name,
                                                ci,
                                                body_hash: scope::body_hash(body),
                                                sqlserver_trigger: false,
                                                search_path: search_path.as_ref(),
                                            },
                                            &owner,
                                            &mut parsed,
                                            &mut notes,
                                        );
                                        if partial {
                                            state = schemagraph_core::AnalysisState::Partial;
                                        }
                                    }
                                    record_body_diagnostics = parsed.diagnostics.clone();
                                    // 미추출 0건은 완전 복구 — 한계가 아니므로 조용히 둔다.
                                    if unextracted > 0 {
                                        notes.push(format!(
                                        "routine {owner}: {unextracted} body statement(s) not extracted \
                                     (procedural syntax); body edges incomplete ({msg})"
                                    ));
                                    }
                                    enriched += 1;
                                } else {
                                    state = schemagraph_core::AnalysisState::Unsupported;
                                    notes.push(format!("routine {owner} body parse failed: {msg}"));
                                }
                            }
                        }
                    }
                    // plpgsql·plsql은 문장 단위 추출기로 SQL 문장만 꺼내 파싱한다.
                    // 꺼내지 못한 문장(동적 SQL 등)은 수를 세어 limitation으로 남긴다.
                    Some("plpgsql" | "plsql" | "pl/sql") => {
                        let (mut parsed, unextracted) = parse_procedural_body(
                            dialect.as_ref(),
                            body,
                            constant_sql::dialect(&doc.dialect),
                            format_shadowed,
                            names,
                        );
                        let partial = apply_routine(
                            g,
                            BodyContext {
                                catalog: &catalog_index,
                                schema: &schema.name,
                                ci,
                                body_hash: scope::body_hash(body),
                                sqlserver_trigger: false,
                                search_path: search_path.as_ref(),
                            },
                            &owner,
                            &mut parsed,
                            &mut notes,
                        );
                        if partial {
                            state = schemagraph_core::AnalysisState::Partial;
                        }
                        record_body_diagnostics = parsed.diagnostics.clone();
                        // 멤버가 member_of로 나오는 문서에서 패키지 몸체는 스펙이라
                        // 실행 간선이 거의 없다 — 패키지 정점에 간선이 붙는다는 건
                        // 멤버 몸체가 통째로 실린 옛 형식이라는 뜻이라 그때만 알린다.
                        if routine.kind == "package" && parsed.has_edges() {
                            notes.push(format!(
                                "routine {owner}: package body edges are attributed to the package vertex; \
                             use member_of in the document to separate members"
                            ));
                        }
                        if unextracted > 0 {
                            notes.push(format!(
                                "routine {owner}: {unextracted} body statement(s) not extracted \
                             (dynamic SQL or non-SQL syntax); body edges incomplete"
                            ));
                        }
                        enriched += 1;
                    }
                    Some(lang) => {
                        state = schemagraph_core::AnalysisState::Unsupported;
                        notes.push(format!("routine {owner}: language {lang} is unsupported; body dependencies omitted"));
                    }
                }
            })();
            if let Some(path) = &search_path {
                notes.extend(path.notes(&owner));
                let undecided = path.undecided(g, &owner, catalog_index.lookup(false));
                notes.extend(
                    undecided
                        .iter()
                        .map(|diagnostic| diagnostic.message.clone()),
                );
                record_body_diagnostics.extend(undecided);
            }
            notes.extend(
                mysql_limitations(dialect.as_ref(), body)
                    .into_iter()
                    .map(|message| format!("routine {owner}: {message}")),
            );
            record_body(
                g,
                &owner,
                Some(body),
                state,
                "SG_BODY_PARTIAL",
                &notes[note_start..],
                &record_body_diagnostics,
            );
            notes.extend(diagnostic_limitation(
                &format!("routine {owner}"),
                &record_body_diagnostics,
                &notes[note_start..],
            ));
            cache::save(
                &mut cache,
                g,
                &owner,
                Some(body),
                context.as_ref(),
                cache::BodyOutcome {
                    notes: &notes[note_start..],
                    enriched: enriched - enriched_start,
                    dml_origins: catalog_index.take_dml_origins(&owner),
                },
            );
        }
    }
    for schema in &doc.schemas {
        for routine in schema
            .routines
            .iter()
            .filter(|r| r.kind == "query" && r.source.is_some())
        {
            if let Some(id) = resolve_routine_vertex(
                g,
                &schema.name,
                routine,
                VertexKind::Query,
                "query",
                catalog_index.lookup(false),
            ) {
                if let Some(mut record) = g.analysis().get(&id).cloned() {
                    record.source = routine.source.clone();
                    g.set_analysis(id, record);
                }
            }
        }
    }
    if unavailable > 0 {
        g.add_limitation(format!("{unavailable} routine/trigger definitions were not collected; see structured analysis diagnostics"));
    }
    (enriched, notes)
}

/// MySQL 원문에서 문서만으로 확정할 수 없는 어휘 해석. 다른 방언에는 없다.
fn mysql_limitations(dialect: &dyn Dialect, body: &str) -> Vec<String> {
    if dialect.is::<MySqlDialect>() {
        mysql_text::normalize(body).limitations()
    } else {
        Vec::new()
    }
}

/// 추출기의 공통 스캐너가 읽을 몸체. MySQL은 주석과 이스케이프를, 다른 방언은 주석 경계를 먼저 정규화한다.
/// 뒤의 값은 닫히지 않은 블록 주석이 있어 경계를 믿을 수 없는가다.
fn scannable_body<'a>(
    dialect: &dyn Dialect,
    body: &'a str,
    text_dialect: constant_sql::TextDialect,
) -> (std::borrow::Cow<'a, str>, bool) {
    if dialect.is::<MySqlDialect>() {
        (mysql_text::normalize(body).text, false)
    } else {
        comments::flatten(body, comments::Lexis::of(dialect, text_dialect))
    }
}

/// 문서 방언이 정하는 몸체 이름의 비교·접기 규칙이다.
#[derive(Clone, Copy, Debug, Default)]
struct NameRules {
    /// CTE 이름과 다중 테이블 DELETE 별칭의 대소문자 규칙.
    alias_case: cte_target::NameCase,
    /// 인용하지 않은 이름의 접기.
    folding: identifiers::Folding,
}

impl NameRules {
    /// 별칭 규칙을 문서로 알 수 없는 전용 정의문 경로(Db2·Informix)의 규칙이다.
    fn folding_only(dialect: &str) -> Self {
        Self {
            alias_case: cte_target::NameCase::Unknown,
            folding: identifiers::Folding::for_dialect(dialect),
        }
    }
}

/// `diagnostic_limitation`이 만든 줄의 공통 문구다.
const BODY_DIAGNOSTICS_NOTE: &str = "body analysis is partial";

/// 부분 분석이지만 빠진 의존은 없다고 밝히는 진단 코드다. 자기 자신으로 가는 간선만 뺐거나, 흐름을 보수적으로
/// 읽었거나, 값이 데이터베이스 밖에서 온다. 실제로 빠뜨린 것이 있으면 다른 코드가 함께 남는다.
const NOTHING_MISSING_CODES: [&str; 3] = [
    "SG_TEMPORAL_SELF_LINEAGE",
    "SG_DML_CONTROL_FLOW",
    "SG_DML_COPY",
];

/// note로 알리지 않은, 의존이 빠졌을 수 있다는 구조화 진단을 코드별 건수로 묶은 limitation 한 줄이다. 그런 진단이 없으면 `None`이다.
///
/// 진단은 객체의 분석에만 실려, 이 줄이 없으면 `query`·`impact`만 읽은 소비자는 빠진 간선을 부재로 읽는다. 몸체
/// 하나에 진단이 많을 수 있어 뷰처럼 하나씩 늘어놓지 않는다.
fn diagnostic_limitation(
    subject: &str,
    diagnostics: &[schemagraph_core::Diagnostic],
    notes: &[String],
) -> Option<String> {
    // note는 진단 문구를 그대로 쓰거나 앞에 주인을 붙인다(`s.p: …`).
    let noted: BTreeSet<&str> = notes
        .iter()
        .flat_map(|note| {
            let unprefixed = note.split_once(": ").map(|(_, message)| message);
            [Some(note.as_str()), unprefixed]
        })
        .flatten()
        .collect();
    let unique: BTreeSet<&schemagraph_core::Diagnostic> = diagnostics
        .iter()
        .filter(|diagnostic| !NOTHING_MISSING_CODES.contains(&diagnostic.code.as_str()))
        .filter(|diagnostic| !noted.contains(diagnostic.message.as_str()))
        .collect();
    let mut codes: BTreeMap<&str, usize> = BTreeMap::new();
    for diagnostic in unique {
        *codes.entry(diagnostic.code.as_str()).or_default() += 1;
    }
    let codes: Vec<String> = codes
        .iter()
        .map(|(code, count)| format!("{code}: {count}"))
        .collect();
    (!codes.is_empty()).then(|| {
        format!(
            "{subject}: {BODY_DIAGNOSTICS_NOTE} and dependencies may be missing ({}); see its analysis diagnostics",
            codes.join(", ")
        )
    })
}

/// 절차형 추출기의 범위를 명시하고, 재작성 전 원문 해시만 근거로 보존한다.
fn record_body(
    g: &mut Graph,
    owner: &VertexId,
    body: Option<&str>,
    mut state: schemagraph_core::AnalysisState,
    code: &str,
    notes: &[String],
    structured_diagnostics: &[schemagraph_core::Diagnostic],
) {
    use schemagraph_core::{AnalysisState, Diagnostic, ObjectAnalysis, Origin};
    if state == AnalysisState::Complete && !notes.is_empty() {
        state = AnalysisState::Partial;
    }
    let code = if state == AnalysisState::Unsupported && code == "SG_BODY_PARTIAL" {
        "SG_BODY_UNSUPPORTED"
    } else {
        code
    };
    let hash = body.map(scope::body_hash);
    let keys: Vec<_> = g
        .outgoing(owner)
        .iter()
        .filter(|e| {
            e.evidence
                .iter()
                .any(|ev| ev.layer == EvidenceLayer::BodyParse)
        })
        .map(|e| (e.from.clone(), e.to.clone(), e.kind))
        .collect();
    if let Some(hash) = &hash {
        for key in keys {
            g.add_origin(
                key,
                Origin {
                    body_hash: hash.clone(),
                    role: "body-dependency".into(),
                    location: None,
                },
            );
        }
    }
    let mut diagnostics: Vec<Diagnostic> = structured_diagnostics.to_vec();
    // 구조화 진단이 이미 같은 문구를 싣고 있으면(후보를 실은 모호 호출 등) note로
    // 같은 진단을 한 번 더 만들지 않는다.
    let structured: BTreeSet<&str> = structured_diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    diagnostics.extend(
        notes
            .iter()
            .filter(|message| !structured.contains(message.as_str()))
            .map(|message| Diagnostic::new(code, message.clone(), None)),
    );
    g.set_analysis(
        owner.clone(),
        ObjectAnalysis {
            source: None,
            state,
            scope: "object-dependencies".into(),
            body_hash: hash,
            diagnostics,
        },
    );
}

/// `--inferred` opt-in 이름 규칙 추정 — 선언된 FK가 없는 `xxx_id` 컬럼을
/// 같은 스키마의 `xxx`/`xxxs`/`xxxes`/`xxies` 테이블의 `id` 컬럼으로 추정해
/// `inferred` 간선을 만든다. 추정은 판정 근거가 아니라 탐색 보조다 —
/// EdgeKind::Inferred는 is_dependency()가 걸러 의존성 질의에 섞이지 않고,
/// 후보가 둘 이상이면 추측하지 않고 수만 센다.
pub fn enrich_inferred(g: &mut Graph, doc: &CatalogDocument) -> (usize, Vec<String>) {
    let mut made = 0usize;
    let mut notes = Vec::new();
    let mut ambiguous = 0usize;
    for schema in &doc.schemas {
        // 스키마 안 테이블명 인덱스 — 추정이라 카탈로그 접힘(Oracle 대문자
        // 등)을 흡수하려고 대소문자를 무시한다.
        let tables: BTreeMap<String, &ObjectDoc> = schema
            .objects
            .iter()
            .filter(|o| o.kind == "table")
            .map(|o| (o.name.to_ascii_lowercase(), o))
            .collect();
        for obj in schema.objects.iter().filter(|o| o.kind == "table") {
            // 선언된 FK가 덮는 컬럼은 추정 대상이 아니다 — 추정은 선언이
            // 없는 틈만 메운다.
            let declared: BTreeSet<&str> = obj
                .constraints
                .iter()
                .filter(|c| c.kind == "fk")
                .flat_map(|c| c.columns.iter().map(|s| s.as_str()))
                .collect();
            for col in &obj.columns {
                let lower = col.name.to_ascii_lowercase();
                let Some(stem) = lower.strip_suffix("_id") else {
                    continue;
                };
                if stem.is_empty() || declared.contains(col.name.as_str()) {
                    continue;
                }
                // 후보 테이블명: 단수·복수·-es·-ies 변형.
                let mut names = vec![stem.to_owned(), format!("{stem}s"), format!("{stem}es")];
                if let Some(y) = stem.strip_suffix('y') {
                    names.push(format!("{y}ies"));
                }
                // 대상 테이블이 id 컬럼을 가질 때만 추정 근거가 성립한다.
                let candidates: Vec<&ObjectDoc> = names
                    .iter()
                    .filter_map(|n| tables.get(n.as_str()).copied())
                    .filter(|t| t.columns.iter().any(|c| c.name.eq_ignore_ascii_case("id")))
                    .collect();
                match candidates.as_slice() {
                    [target] => {
                        let from = VertexId::object(&schema.name, &obj.name);
                        let to = VertexId::object(&schema.name, &target.name);
                        if g.vertex(&from).is_none() || g.vertex(&to).is_none() {
                            continue;
                        }
                        g.add_edge(Edge {
                            from: from.clone(),
                            to: to.clone(),
                            kind: EdgeKind::Inferred,
                            evidence: vec![Evidence {
                                layer: EvidenceLayer::Inferred,
                                detail: format!(
                                    "{}.{}.{} ~ {to}.id name-rule guess (no declared FK)",
                                    schema.name, obj.name, col.name
                                ),
                            }],
                        });
                        made += 1;
                    }
                    [] => {}
                    _ => ambiguous += 1,
                }
            }
        }
    }
    if ambiguous > 0 {
        notes.push(format!(
            "inferred: {ambiguous} column(s) skipped because the candidate table is ambiguous"
        ));
    }
    (made, notes)
}

/// doc.dialect 문자열 → sqlparser 방언. 모르는 방언은 Generic으로 돌린다 —
/// 파싱을 아예 포기하는 것보다 Generic이 낫다(못 읽으면 실패로 센다). 모르는 이름인지는
/// [`recognized_dialect`]가 따로 판정해 limitation으로 알린다.
fn dialect_for(dialect: &str) -> Box<dyn Dialect> {
    match dialect {
        "sqlite" => Box::new(SQLiteDialect {}),
        // 이름 정규화(scope)·상수 SQL이 같은 방언으로 보는 별칭도 같은 파서로 읽는다.
        // JDBC 프로브는 jdbc:mariadb: URL을 "mariadb"로 싣는다.
        "postgres" | "postgresql" => Box::new(PostgreSqlDialect {}),
        "mysql" | "mariadb" => Box::new(MySqlDialect {}),
        // MsSqlDialect는 [bracket] 식별자·TOP 같은 T-SQL 표면을 이해한다 —
        // Generic으로 파싱하면 문장째 실패하던 것이 풀린다.
        "sqlserver" | "mssql" => Box::new(MsSqlDialect {}),
        _ => Box::new(GenericDialect {}),
    }
}

/// 몸체의 관계 이름을 카탈로그와 대소문자 무시로 맞춰도 되는 문서인가.
///
/// 정확 일치가 먼저이고, 없을 때 대소문자만 다른 후보가 하나일 때만 잇는다.
/// SQLite는 인용 여부와 무관하게 ASCII 대소문자를 구분하지 않는다. 대소문자를 구분할 수 있는
/// 방언(PG, 설정에 따른 MySQL·SQL Server)에 켜면 다른 객체를 가리킬 수 있어 근거가 있을 때만 켠다.
/// Oracle·Db2의 이름 비교는 정확 일치다 — 미인용 이름은 AST에서 이미 대문자로 접었으므로, 여기서 다시
/// 대소문자를 무시하면 `ORDERS`가 인용으로 만든 다른 객체 `"orders"`에 붙는다.
pub(crate) fn relation_names_fold_case(doc: &CatalogDocument) -> bool {
    NameCase::of_relations(doc) != NameCase::Exact
}

/// routine 이름을 대소문자 무시로 비교하는 방언인가. MySQL·MariaDB의 stored
/// routine 이름은 플랫폼·`lower_case_table_names`와 무관하게 대소문자를 구분하지
/// 않는다.
pub(crate) fn routine_names_fold_case(dialect: &str) -> bool {
    matches!(dialect, "mysql" | "mariadb")
}

/// sqlparser에 전용 방언이 없어 일부러 Generic으로 읽는 이름. 엔진이 이 이름들로
/// 이름 접기·몸체 추출을 따로 분기하므로 "모르는 방언"이 아니다. `external`은
/// 방언을 모르는 애플리케이션 SQL 문서(`--sql-dir`·import)의 이름이다.
const GENERIC_DIALECTS: [&str; 5] = ["oracle", "db2", "informix", "h2", "external"];

/// 엔진이 이름을 아는 방언인가 — 전용 파서가 있거나 의도적으로 Generic을 쓰는 이름.
fn recognized_dialect(dialect: &str) -> bool {
    matches!(
        dialect,
        "sqlite" | "postgres" | "postgresql" | "mysql" | "mariadb" | "sqlserver" | "mssql"
    ) || GENERIC_DIALECTS.contains(&dialect)
}

/// 모르는 방언 이름이면, 그 문서에서 Generic으로 읽게 될 SQL 원문 수를 세어 알린다.
/// 읽을 SQL이 없으면 방언이 결과를 바꾸지 않으므로 조용히 둔다.
fn unrecognized_dialect_note(doc: &CatalogDocument) -> Option<String> {
    if recognized_dialect(&doc.dialect) {
        return None;
    }
    let present = |text: Option<&String>| text.is_some_and(|text| !text.sql_trim().is_empty());
    let texts: usize = doc
        .schemas
        .iter()
        .map(|schema| {
            let objects: usize = schema
                .objects
                .iter()
                .map(|object| {
                    usize::from(present(object.body.as_ref()))
                        + object
                            .triggers
                            .iter()
                            .filter(|trigger| present(trigger.body.as_ref()))
                            .count()
                        + object
                            .columns
                            .iter()
                            .filter(|column| present(column.default.as_ref()))
                            .count()
                })
                .sum();
            objects
                + schema
                    .routines
                    .iter()
                    .filter(|routine| present(routine.body.as_ref()))
                    .count()
        })
        .sum();
    (texts > 0).then(|| {
        format!(
            "dialect '{}' is not recognized; generic SQL parsing used for {texts} body/default text(s)",
            doc.dialect
        )
    })
}

/// ObjectName → (스키마?, 테이블). 부분이 셋 이상이면 마지막 둘을 쓰고
/// 나머지는 버린다 — 카탈로그를 넘나드는 참조는 DB마다 의미가 다르다.
fn object_name_parts(name: &ObjectName) -> (Option<String>, String) {
    let parts: Vec<String> = name
        .0
        .iter()
        .filter_map(|p| p.as_ident().map(|i| i.value.clone()))
        .collect();
    match parts.as_slice() {
        [] => (None, String::new()),
        [t] => (None, t.clone()),
        [s, t] => (Some(s.clone()), t.clone()),
        rest => {
            let t = rest.last().unwrap().clone();
            let s = rest.get(rest.len() - 2).cloned();
            (s, t)
        }
    }
}

/// 테이블 관계는 database qualifier를 보존할 catalog 필드가 없으므로
/// 두 부분(schema.table)까지만 안전하게 귀속한다. routine/package 이름은
/// object_name_parts를 계속 사용해 3부분 이름을 별도로 지원한다.
fn relation_name_parts(name: &ObjectName) -> Option<(Option<String>, String)> {
    let parts: Vec<String> = name
        .0
        .iter()
        .filter_map(|part| part.as_ident().map(|ident| ident.value.clone()))
        .collect();
    match parts.as_slice() {
        [] => None,
        [table] => Some((None, table.clone())),
        [schema, table] => Some((Some(schema.clone()), table.clone())),
        _ => None,
    }
}

fn relation_name_key(name: &ObjectName) -> String {
    name.0
        .iter()
        .filter_map(|part| part.as_ident().map(|ident| ident.value.clone()))
        .collect::<Vec<_>>()
        .join(".")
}

/// 몸체가 `search_path`를 바꾼 뒤의 한 부분 이름을 쓴 방식. 가리킬 수 있는 정점을 이것으로 좁힌다.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NameUse {
    /// 테이블·뷰·시퀀스 이름.
    Object,
    /// routine 호출. 인자를 모르면 None이다.
    Routine(Option<builtins::CallArguments>),
}

/// trigger 본문 파싱 결과.
struct ParsedTrigger {
    /// INSERT/UPDATE/DELETE의 쓰기 대상 (스키마?, 테이블).
    writes: Vec<(Option<String>, String)>,
    /// 앞에 WITH가 붙은 DML이 그 WITH의 CTE 이름으로 쓰는 대상. 적용 단계에서 문서의
    /// 대소문자 규칙으로 CTE인지 가린 뒤에야 `writes`로 옮기거나 진단으로 센다.
    cte_writes: Vec<CteWrite>,
    /// 쓰기 대상을 제외한 관계 — 조인·서브쿼리의 읽기 대상.
    reads: Vec<(Option<String>, String)>,
    /// NEW./OLD.로 읽은 발사 테이블의 컬럼.
    fired_columns: Vec<String>,
    /// EXECUTE FUNCTION/PROCEDURE로 부르는 routine (스키마?, 이름).
    calls: builtins::Calls<builtins::RoutineCall>,
    /// 데이터베이스까지 한정한 T-SQL 호출(`app.dbo.f(1)`). 적용할 때 수집한 데이터베이스와 같을 때만 로컬
    /// routine으로 해석한다.
    qualified_calls: Vec<ObjectName>,
    /// 내장 함수와 이름이 같은 한 부분 호출. 사용자 routine인지는 카탈로그가 있는 적용 단계에서 가른다.
    builtin_calls: builtins::Calls<builtins::BuiltinCall>,
    /// database qualifier가 있어 local catalog로 귀속하지 않은 관계.
    ignored_relations: BTreeSet<String>,
    /// database.schema.table 3부분 관계. 적용 시 수집 context.database와
    /// 일치하는 경우에만 로컬 객체로 해석한다.
    qualified_reads: Vec<ObjectName>,
    qualified_writes: Vec<ObjectName>,
    /// AST로 확인한 DML 문장. 컬럼 효과는 카탈로그 정점이 있는 적용 단계에서
    /// 해석한다 — 파싱 단계에서 임시·미수집 정점을 만들지 않는다.
    dml_statements: Vec<Statement>,
    /// 문장 해시 → dml_statements 위치. 같은 문장인지 해시가 같은 후보와만 비교한다.
    dml_buckets: BTreeMap<u64, Vec<usize>>,
    /// 모은 DML 가운데 관계를 만드는 문장이 있는가. 그 뒤로는 같은 문장도 실행 시점마다 다른 값을 읽는다.
    creates_relation: bool,
    /// 지금까지 모은 문장이 만든 임시 relation 이름. 뒤 문장의 같은 이름만 가린다.
    local_relations: BTreeSet<(Option<String>, String)>,
    /// 임시 relation 선언 뒤에 나온 같은 이름의 참조. 선언이 실행됐다고 확정하지 못하면 실제
    /// 테이블일 수 있어 적용 단계에서 되살린다(`apply_shadowed_relations`).
    shadowed: Vec<(EdgeKind, (Option<String>, String))>,
    /// 임시 relation 선언이 조건·반복 안에 있을 수 있는가.
    conditional_locals: bool,
    /// 몸체가 `search_path`를 바꿨는가. 그 뒤의 한 부분 이름은 어느 스키마인지 모른다.
    path_changed: bool,
    /// `search_path`를 바꾼 뒤에 나온 한 부분 관계·routine·시퀀스 이름.
    unsettled_names: BTreeMap<String, BTreeSet<NameUse>>,
    /// 이름이 확정된 시퀀스 사용 (스키마?, 이름).
    sequences: Vec<(Option<String>, String)>,
    /// 앞 스키마의 사용자 타입이 내장 타입 이름을 가릴 때만 시퀀스 사용일 수 있는 이름(`setval('q', x::text)`).
    /// 선언한 경로를 아는 적용 단계에서 가른다.
    shadowed_sequences: Vec<(Option<String>, String)>,
    /// 같은 문장의 FROM 별칭으로 한정해, 시퀀스가 아니라 그 관계의 컬럼일 수 있는 의사 열.
    aliased_sequences: Vec<sequences::AliasedSequence>,
    /// 이름이 실행 때 정해지는 시퀀스 사용 수.
    dynamic_sequences: usize,
    /// DML 컬럼 계보가 보수적으로 부분 결과임을 알리는 구조화 진단.
    diagnostics: Vec<schemagraph_core::Diagnostic>,
    /// routine header나 선언부에서 실제로 선언된 scalar symbol만 보관한다.
    scalar_symbols: BTreeSet<String>,
    partial: bool,
    /// 임시 relation 상태가 모든 문장을 순서대로 관찰했다는 보수적 증명.
    temp_state_safe: bool,
    /// AST span이 변환된 조각이 아니라 원문 몸체 좌표를 직접 가리키는가.
    locations_trusted: bool,
}

impl ParsedTrigger {
    /// 간선이 될 수확이 하나라도 있나 — 부분 복구 폴백이 "못 읽은 몸체"와
    /// "읽을 게 없던 몸체"를 구분하는 기준이다.
    fn has_edges(&self) -> bool {
        !(self.writes.is_empty()
            && self.cte_writes.is_empty()
            && self.reads.is_empty()
            && self.fired_columns.is_empty()
            && self.calls.is_empty()
            && self.qualified_calls.is_empty()
            && self.builtin_calls.is_empty()
            && self.ignored_relations.is_empty()
            && self.qualified_reads.is_empty()
            && self.qualified_writes.is_empty()
            && self.dml_statements.is_empty()
            && self.shadowed.is_empty()
            && self.unsettled_names.is_empty()
            && self.sequences.is_empty()
            && self.shadowed_sequences.is_empty()
            && self.aliased_sequences.is_empty()
            && self.dynamic_sequences == 0)
    }

    /// 관계 참조 하나를 지금까지의 문장이 정한 문맥에 맞게 모은다.
    fn record_relation(&mut self, kind: EdgeKind, target: (Option<String>, String)) {
        if self.unsettles(&target, || NameUse::Object) {
            return;
        }
        if self.local_relations.contains(&target) {
            let reference = (kind, target);
            if !self.shadowed.contains(&reference) {
                self.shadowed.push(reference);
            }
            return;
        }
        let targets = if kind == EdgeKind::Writes {
            &mut self.writes
        } else {
            &mut self.reads
        };
        if !targets.contains(&target) {
            targets.push(target);
        }
    }

    /// routine 호출 하나를 모은다. `arguments`는 호출에 적은 인자들이고, 인자 수로 오버로드를 가르지 않으면 None이다.
    fn record_call(
        &mut self,
        target: (Option<String>, String),
        arguments: Option<builtins::CallArguments>,
    ) {
        let used = || NameUse::Routine(arguments.clone());
        if !target.1.is_empty() && !self.unsettles(&target, used) {
            let (schema, name) = target;
            self.calls.record(builtins::RoutineCall {
                schema,
                name,
                arguments,
            });
        }
    }

    /// SQL이 이름으로 부르는 함수 하나를 모은다. `arguments`는 호출에 적은 인자들이다.
    fn record_function(
        &mut self,
        name: &ObjectName,
        arguments: builtins::CallArguments,
        rules: CollectRules,
    ) {
        if self.record_qualified_call(name, rules) {
            return;
        }
        // 다른 방언은 한 부분 이름을 내장 함수로 먼저 해석한다. PostgreSQL만 search_path의 사용자 함수와
        // 인자까지 비교해 고른다.
        let postgres = rules.folding == identifiers::Folding::AsciiLower;
        if let Some(target) = user_routine_call(name, rules) {
            self.record_call(target, postgres.then_some(arguments));
            return;
        }
        if postgres {
            let (system_schema, name) = object_name_parts(name);
            let call = builtins::BuiltinCall {
                system_schema,
                name,
                arguments,
                path_changed: self.path_changed,
            };
            self.builtin_calls.record(call);
        }
    }

    /// T-SQL의 세 부분 이상 이름이면 한정자를 버리지 않고 따로 모으고 참이다.
    ///
    /// 다른 방언의 세 부분 이름은 패키지 멤버(`s.pkg.f`)라 `object_name_parts`의 규칙을 그대로 쓴다.
    fn record_qualified_call(&mut self, name: &ObjectName, rules: CollectRules) -> bool {
        let qualified = rules.mssql && name.0.len() > 2;
        if qualified && !self.qualified_calls.contains(name) {
            self.qualified_calls.push(name.clone());
        }
        qualified
    }

    /// 시퀀스 사용 하나를 모은다.
    fn record_sequence(&mut self, used: sequences::SequenceUse) {
        match used {
            sequences::SequenceUse::Named(schema, name) => {
                let target = (schema, name);
                if !self.unsettles(&target, || NameUse::Object) && !self.sequences.contains(&target)
                {
                    self.sequences.push(target);
                }
            }
            sequences::SequenceUse::Dynamic => self.dynamic_sequences += 1,
            sequences::SequenceUse::Session => {}
        }
    }

    /// `search_path`를 바꾼 뒤의 한 부분 이름이면 따로 모으고 참이다.
    fn unsettles(
        &mut self,
        target: &(Option<String>, String),
        used: impl FnOnce() -> NameUse,
    ) -> bool {
        let unsettled = self.path_changed && target.0.is_none() && !target.1.is_empty();
        if unsettled {
            self.unsettled_names
                .entry(target.1.clone())
                .or_default()
                .insert(used());
        }
        unsettled
    }

    /// 임시 relation이 선언된 순서를 모두 관찰해, 뒤 참조를 임시 relation이라고 확정할 수 있는가.
    fn locals_are_certain(&self) -> bool {
        self.temp_state_safe
            && !self.conditional_locals
            && !self
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "SG_DML_CONTROL_FLOW")
    }

    /// 컬럼 효과를 해석할 DML 문장을 처음 나온 순서대로 한 번씩만 보관한다.
    ///
    /// 몸체가 관계를 만든 뒤로는 반복도 그대로 보관한다. 컬럼 분석은 그 관계의 출처를 문장 순서대로 갱신하므로,
    /// `INSERT INTO dst SELECT … FROM tmp`가 두 번 나오면 그 사이에 `tmp`에 들어간 값은 두 번째에만 보인다.
    ///
    /// 위치만 다른 같은 문장은 효과와 근거가 같아 하나로 합친다. sqlparser의 비교와
    /// 해시는 둘 다 위치(span)를 보지 않으므로 해시가 다르면 다른 문장이다. 앞서 모은
    /// 문장 전체와 깊게 비교하면 문장 수의 제곱이 되므로, 해시가 같은 후보와만 비교한다.
    /// 문장은 복제하지 않고 옮긴다 — 깊은 집합 연산 사슬의 복제는 사슬 길이만큼 스택을 쓴다.
    fn retain_dml_statement(&mut self, statement: Statement) {
        self.creates_relation |= created_relation(&statement).is_some();
        if self.creates_relation {
            self.dml_statements.push(statement);
            return;
        }
        let bucket = self
            .dml_buckets
            .entry(statement_hash(&statement))
            .or_default();
        let duplicate = bucket.iter().any(|&index| {
            #[cfg(test)]
            work::compared_statement();
            self.dml_statements[index] == statement
        });
        if !duplicate {
            bucket.push(self.dml_statements.len());
            self.dml_statements.push(statement);
        }
    }
}

/// 한 실행 안에서만 쓰는 문장 해시. 후보를 고르는 데만 쓰고 출력 순서에는 쓰지 않는다.
fn statement_hash(statement: &Statement) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    statement.hash(&mut hasher);
    hasher.finish()
}

/// `CREATE TRIGGER ... BEGIN <문장들> END`를 파싱한다. sqlparser는
/// CREATE TRIGGER 자체를 못 파는 방언이 많아 껍질(BEGIN..END)은 직접
/// 벗기고 안쪽 문장만 파서에 넘긴다. 껍질이 없는 몸체(reader가 내부
/// 문장만 저장한 경우)는 통째로 파싱한다.
fn parse_trigger_body(
    dialect: &dyn Dialect,
    body: &str,
    sqlserver_trigger: bool,
    sqlite_trigger: bool,
    names: NameRules,
) -> Result<ParsedTrigger, String> {
    let (body, unclosed) = scannable_body(dialect, body, constant_sql::TextDialect::Other);
    let body = body.as_ref();
    let calls = extract_execute_targets(body, names.folding);
    let inner = extract_trigger_inner(body).unwrap_or(body);
    let locations_trusted =
        std::ptr::eq(inner.as_ptr(), body.as_ptr()) && inner.len() == body.len();
    let statements = parse_limits::parse_sql_prefix(dialect, inner.sql_trim());
    let mut parsed = ParsedTrigger {
        writes: Vec::new(),
        cte_writes: Vec::new(),
        reads: Vec::new(),
        fired_columns: Vec::new(),
        calls,
        qualified_calls: Vec::new(),
        builtin_calls: builtins::Calls::default(),
        shadowed_sequences: Vec::new(),
        ignored_relations: BTreeSet::new(),
        qualified_reads: Vec::new(),
        qualified_writes: Vec::new(),
        dml_statements: Vec::new(),
        dml_buckets: BTreeMap::new(),
        creates_relation: false,
        local_relations: BTreeSet::new(),
        shadowed: Vec::new(),
        conditional_locals: false,
        path_changed: false,
        unsettled_names: BTreeMap::new(),
        sequences: Vec::new(),
        aliased_sequences: Vec::new(),
        dynamic_sequences: 0,
        diagnostics: Vec::new(),
        scalar_symbols: BTreeSet::new(),
        partial: unclosed,
        temp_state_safe: true,
        locations_trusted,
    };
    match statements {
        Ok(parse_limits::StatementPrefix {
            statements: stmts,
            unparsed,
        }) if !stmts.is_empty() => {
            // 일부 T-SQL 파서는 DECLARE/SET/EXEC 조각을 성공으로 분류하지만
            // 변수와 동적 SQL의 의미는 AST에 남기지 않는다. 그런 몸체는
            // 절차형 추출기로 다시 읽어야 한다. trigger의 EXECUTE FUNCTION은
            // 위에서 calls를 이미 채취했으므로 예외로 둔다.
            if parsed.calls.is_empty() && needs_procedural_recovery(dialect, body) {
                return Err(
                    "procedural variables or dynamic SQL require statement extraction".to_owned(),
                );
            }
            let rules = CollectRules {
                sqlserver_trigger,
                sqlite_trigger,
                ..CollectRules::new(dialect, names)
            };
            if sqlite_trigger {
                collect_trigger_condition(dialect, body, &mut parsed, rules);
            }
            for mut stmt in stmts {
                body_relations::normalize_identifiers(&mut stmt, names.folding);
                collect_trigger_stmt(stmt, &mut parsed, rules);
            }
            if let Some(unparsed) = unparsed {
                note_unparsed_after_end(&mut parsed, &unparsed.error);
            }
            invalidate_temp_state_if_unsafe(&mut parsed, body, 0);
            Ok(parsed)
        }
        // EXECUTE FUNCTION 꼴 trigger는 본문 자체는 못 파지만 호출 대상은
        // 채취됐다 — 문장 파싱 실패를 호출 간선 포기 이유로 쓰지 않는다.
        _ if !parsed.calls.is_empty() => Ok(parsed),
        Ok(parse_limits::StatementPrefix {
            unparsed: Some(parse_limits::Unparsed { error: e, .. }),
            ..
        })
        | Err(e) => Err(e.to_string()),
        Ok(_) => Err("no statement found in the body".to_owned()),
    }
}

/// SQLite trigger의 `WHEN <식>`이 읽는 관계·발사 컬럼·호출을 모은다.
///
/// 조건은 `BEGIN` 앞에 있어 몸체 문장만 읽으면 trigger가 실행될지를 정하는 테이블이 소리 없이
/// 빠진다. 식 하나이므로 `SELECT <식>`으로 감싸 문장과 같은 수집을 쓴다. 읽지 못하면 몸체 간선은
/// 그대로 두고 부분 분석으로 표시한다.
fn collect_trigger_condition(
    dialect: &dyn Dialect,
    body: &str,
    parsed: &mut ParsedTrigger,
    rules: CollectRules,
) {
    let Some(begin) = find_all_keywords(body, "BEGIN").first().copied() else {
        return;
    };
    let header = &body[..begin];
    let Some(when) = find_top_level(header, "WHEN", true) else {
        return;
    };
    match parse_limits::parse_sql(dialect, &condition_query(header, when + "WHEN".len())) {
        Ok(statements) => {
            for statement in statements {
                collect_trigger_facts(&statement, parsed, rules);
                // 하위 질의가 읽는 컬럼은 NEW·OLD가 묶인 컬럼 분석이 찾는다. 하위 질의가 없으면
                // NEW·OLD 컬럼뿐이고, 그 읽기는 위에서 이미 모았다.
                let reads_relations =
                    sqlparser::ast::visit_relations(&statement, |_| ControlFlow::Break(()))
                        .is_break();
                if reads_relations {
                    parsed.retain_dml_statement(statement);
                }
            }
        }
        Err(error) => {
            parsed.partial = true;
            parsed.diagnostics.push(schemagraph_core::Diagnostic::new(
                "SG_BODY_PARTIAL",
                format!(
                    "trigger WHEN condition was not parsed; its dependencies are missing ({error})"
                ),
                None,
            ));
        }
    }
}

/// trigger 머리의 `condition` 바이트부터를 `SELECT <식>`으로 바꾼다.
///
/// 앞부분은 줄바꿈만 남기고 빈칸으로 덮어, 식의 줄·글자 위치가 원문과 같게 한다.
fn condition_query(header: &str, condition: usize) -> String {
    let blank = |text: &str| -> String {
        text.chars()
            .map(|c| if c == '\n' { '\n' } else { ' ' })
            .collect()
    };
    let head = &header[..condition];
    // `CREATE`와 `SELECT`는 글자 수가 같다. 머리가 다른 꼴이면 위치 대신 뜻만 지킨다.
    let (before, after) = match find_all_keywords(head, "CREATE").first() {
        Some(&create) => (&head[..create], &head[create + "CREATE".len()..]),
        None => ("", head),
    };
    format!(
        "{}SELECT{}{}",
        blank(before),
        blank(after),
        &header[condition..]
    )
}

/// 최상위 `END` 뒤를 파싱하지 못한 몸체를 부분 분석으로 표시한다(`parse_limits::parse_sql_prefix`).
///
/// 그 `END` 앞의 문장은 이전처럼 간선을 남기지만, 뒤의 문장은 분석하지 않았으므로 `complete`를
/// 주장하지 않는다.
fn note_unparsed_after_end(parsed: &mut ParsedTrigger, error: &sqlparser::parser::ParserError) {
    parsed.partial = true;
    parsed.diagnostics.push(schemagraph_core::Diagnostic {
        code: "SG_BODY_PARTIAL".into(),
        message: format!(
            "body text from a top-level END that follows a statement without a semicolon was not parsed; statements after it were not analyzed ({error})"
        ),
        location: None,
        candidates: Vec::new(),
        omitted_candidates: 0,
    });
}

/// AST 도매 파싱이 성공해도 변수·동적 실행을 잃는 표면 구문인지 확인한다.
///
/// SQLite trigger에는 변수·동적 SQL·커서가 없고, 이 단어들은 예약어가 아니라 테이블이나 컬럼 이름이 된다.
fn needs_procedural_recovery(dialect: &dyn Dialect, body: &str) -> bool {
    if dialect.is::<SQLiteDialect>() {
        return false;
    }
    // PL/SQL 커서는 `BEGIN` 앞의 선언에 질의가 있어, 블록 안의 문장만 읽으면 그 읽기가 빠진다.
    if ["DECLARE", "EXECUTE", "EXEC"]
        .iter()
        .any(|keyword| !find_all_keywords(body, keyword).is_empty())
        || declares_cursor(body)
    {
        return true;
    }
    find_all_keywords(body, "SET").into_iter().any(|position| {
        body[position + "SET".len()..]
            .sql_trim_start()
            .starts_with('@')
    })
}

/// `CURSOR c [(p)] IS|RETURN …`(PL/SQL) 선언이 있는가. `c CURSOR FOR …`는 `DECLARE`가 먼저 알린다.
///
/// `cursor`는 여러 방언에서 예약어가 아니라 `INSERT INTO cursor(id) …`처럼 테이블이나 컬럼의 이름일 수
/// 있다. 단어만 보고 절차형으로 읽으면 온전히 파싱한 몸체의 쓰기와 계보를 버린다.
fn declares_cursor(body: &str) -> bool {
    find_all_keywords(body, "CURSOR").into_iter().any(|start| {
        let name = skip_ws_comments(&body[start + "CURSOR".len()..]);
        let Some((_, after)) = identifiers::name_part(name, identifiers::Folding::Preserve) else {
            return false;
        };
        let mut tail = skip_ws_comments(after);
        if tail.starts_with('(') {
            match find_parameter_list_end(tail) {
                Some(end) => tail = skip_ws_comments(&tail[end..]),
                None => return false,
            }
        }
        starts_with_keyword(tail, "IS") || starts_with_keyword(tail, "RETURN")
    })
}

/// routine 몸체 파싱 — CREATE FUNCTION 전문이 들어오면 AS 뒤의 몸체만
/// 꺼내고, 나머지는 trigger와 같은 문장 수집 골격으로 파싱한다.
fn parse_routine_body(
    dialect: &dyn Dialect,
    body: &str,
    names: NameRules,
) -> Result<ParsedTrigger, String> {
    // 정의문 머리의 주석도 몸체와 같은 규칙으로 끝나야 `AS`를 찾는다.
    let (body, unclosed) = scannable_body(dialect, body, constant_sql::TextDialect::Other);
    let body = body.as_ref();
    let inner = quoted_routine_body(dialect, body).unwrap_or(std::borrow::Cow::Borrowed(body));
    let transformed =
        inner.as_ref().len() != body.len() || !std::ptr::eq(inner.as_ref().as_ptr(), body.as_ptr());
    let mut parsed = parse_trigger_body(dialect, &inner, false, false, names)?;
    parsed.partial |= unclosed;
    if dialect.is::<MsSqlDialect>() && tsql_text_outside_block(&inner) {
        note_text_outside_block(&mut parsed);
    }
    parsed.scalar_symbols.extend(routine_parameter_symbols(
        body,
        dialect.is::<MsSqlDialect>(),
    ));
    if transformed {
        parsed.locations_trusted = false;
    }
    Ok(parsed)
}

/// Db2 LUW와 Informix SPL의 catalog text는 `AS` 문자열이 아니라 CREATE
/// routine 전문이다. 알려진 header와 block 껍질만 벗기고 나머지는 기존
/// 문장 추출기에 넘긴다 — 동적 SQL의 값을 추측하지 않는다.
fn parse_catalog_routine_body(dialect_name: &str, body: &str) -> (ParsedTrigger, usize) {
    let Some(inner) = strip_catalog_routine_header(dialect_name, body) else {
        return (empty_parsed_trigger(), 1);
    };
    let dialect = dialect_for(dialect_name);
    parse_procedural_body(
        dialect.as_ref(),
        inner,
        constant_sql::dialect(dialect_name),
        false,
        NameRules::folding_only(dialect_name),
    )
}

fn catalog_routine_language_allowed(dialect: &str, language: Option<&str>) -> bool {
    let Some(language) = language else {
        return true;
    };
    match dialect {
        "db2" => language.eq_ignore_ascii_case("sql"),
        "informix" => language.eq_ignore_ascii_case("spl") || language.eq_ignore_ascii_case("sql"),
        _ => false,
    }
}

fn empty_parsed_trigger() -> ParsedTrigger {
    ParsedTrigger {
        writes: Vec::new(),
        cte_writes: Vec::new(),
        reads: Vec::new(),
        fired_columns: Vec::new(),
        calls: builtins::Calls::default(),
        qualified_calls: Vec::new(),
        builtin_calls: builtins::Calls::default(),
        shadowed_sequences: Vec::new(),
        ignored_relations: BTreeSet::new(),
        qualified_reads: Vec::new(),
        qualified_writes: Vec::new(),
        dml_statements: Vec::new(),
        dml_buckets: BTreeMap::new(),
        creates_relation: false,
        local_relations: BTreeSet::new(),
        shadowed: Vec::new(),
        conditional_locals: false,
        path_changed: false,
        unsettled_names: BTreeMap::new(),
        sequences: Vec::new(),
        aliased_sequences: Vec::new(),
        dynamic_sequences: 0,
        diagnostics: Vec::new(),
        scalar_symbols: BTreeSet::new(),
        partial: false,
        temp_state_safe: true,
        locations_trusted: false,
    }
}

/// Db2 `RETURN`/DML과 Informix `RETURNING;` 뒤를 routine body로 찾는다.
/// 키워드 검색기는 문자열·주석을 건너뛰므로 quoted fake SQL을 body marker로
/// 오인하지 않는다.
fn strip_catalog_routine_header<'a>(dialect: &str, body: &'a str) -> Option<&'a str> {
    let create = find_all_keywords(body, "CREATE").first().copied()?;
    let tail = &body[create + "CREATE".len()..];
    let routine = [
        find_all_keywords(tail, "FUNCTION").first().copied(),
        find_all_keywords(tail, "PROCEDURE").first().copied(),
    ]
    .into_iter()
    .flatten()
    .min()?;
    let after_routine = &tail[routine + head_word(&tail[routine..]).1..];
    if dialect == "db2" {
        return strip_db2_routine_body(after_routine);
    }
    strip_informix_routine_body(after_routine)
}

fn strip_db2_routine_body(tail: &str) -> Option<&str> {
    let markers = [
        "BEGIN", "RETURN", "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "CALL", "VALUES",
    ];
    let marker = markers
        .iter()
        .flat_map(|keyword| find_all_keywords(tail, keyword))
        .min()?;
    let body = &tail[marker..];
    if starts_with_keyword(body, "BEGIN") {
        return extract_trigger_inner(body).or(Some(body));
    }
    Some(body)
}

fn strip_informix_routine_body(tail: &str) -> Option<&str> {
    if let Some(returning) = find_all_keywords(tail, "RETURNING").first().copied() {
        let after_returning = &tail[returning + "RETURNING".len()..];
        let end = find_top_level_semicolon(after_returning)?;
        return Some(after_returning[end..].sql_trim_start());
    }
    if let Some(end) = find_parameter_list_end(tail) {
        return Some(tail[end..].sql_trim_start());
    }
    [
        "DEFINE", "LET", "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "RETURN",
    ]
    .iter()
    .flat_map(|keyword| find_all_keywords(tail, keyword).into_iter())
    .min()
    .map(|position| tail[position..].sql_trim_start())
}

fn find_parameter_list_end(text: &str) -> Option<usize> {
    let quotes = QuoteScanner::new(text);
    let bytes = text.as_bytes();
    let mut open = None;
    let mut scan = 0;
    while scan < bytes.len() {
        if let Some(end) = quotes.end(scan) {
            scan = end;
            continue;
        }
        if bytes[scan] == b'(' {
            open = Some(scan);
            break;
        }
        scan += 1;
    }
    let open = open?;
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        if let Some(end) = quotes.end(index) {
            index = end;
            continue;
        }
        match bytes[index] {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn find_top_level_semicolon(text: &str) -> Option<usize> {
    let quotes = QuoteScanner::new(text);
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = quotes.end(index) {
            index = end;
            continue;
        }
        if bytes[index] == b';' {
            return Some(index + 1);
        }
        index += 1;
    }
    None
}

fn parse_informix_trigger_body(dialect: &dyn Dialect, body: &str) -> Result<ParsedTrigger, String> {
    let inner = strip_catalog_trigger_header("informix", body)
        .and_then(strip_outer_parentheses)
        .or_else(|| strip_catalog_trigger_header("informix", body))
        .or_else(|| strip_outer_parentheses(body))
        .unwrap_or(body);
    if let Some(alias) = informix_new_alias(body) {
        let normalized = replace_trigger_alias(inner, &alias);
        return parse_trigger_body(
            dialect,
            &normalized,
            false,
            false,
            NameRules::folding_only("informix"),
        );
    }
    parse_trigger_body(
        dialect,
        inner,
        false,
        false,
        NameRules::folding_only("informix"),
    )
}

fn informix_new_alias(body: &str) -> Option<String> {
    let referencing = find_all_keywords(body, "REFERENCING").first().copied()?;
    let rest = &body[referencing + "REFERENCING".len()..];
    let new_position = find_all_keywords(rest, "NEW").first().copied()?;
    let after_new = rest[new_position + "NEW".len()..].sql_trim_start();
    if !starts_with_keyword(after_new, "AS") {
        return None;
    }
    let after_as = after_new["AS".len()..].sql_trim_start();
    let (alias, length) = head_word(after_as);
    (length > 0).then(|| alias.to_owned())
}

fn replace_trigger_alias(body: &str, alias: &str) -> String {
    let quotes = QuoteScanner::new(body);
    let bytes = body.as_bytes();
    let mut output = String::with_capacity(body.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = quotes.end(index) {
            output.push_str(&body[index..end]);
            index = end;
            continue;
        }
        let remaining = &body[index..];
        if remaining
            .get(..alias.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(alias))
            && (index == 0 || !is_identifier_byte(bytes[index - 1]))
            && bytes.get(index + alias.len()) == Some(&b'.')
        {
            output.push_str("NEW.");
            index += alias.len() + 1;
            continue;
        }
        let width = body[index..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        output.push_str(&body[index..index + width]);
        index += width;
    }
    output
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'#' | b'.') || byte >= 128
}

fn parse_db2_trigger_body(dialect: &dyn Dialect, body: &str) -> Result<ParsedTrigger, String> {
    let inner = strip_catalog_trigger_header("db2", body).unwrap_or(body);
    parse_trigger_body(dialect, inner, false, false, NameRules::folding_only("db2"))
}

fn strip_catalog_trigger_header<'a>(dialect: &str, body: &'a str) -> Option<&'a str> {
    let for_each_row = find_all_keywords(body, "FOR")
        .into_iter()
        .filter_map(|position| {
            let rest = body[position + "FOR".len()..].sql_trim_start();
            if !starts_with_keyword(rest, "EACH") {
                return None;
            }
            let rest = rest["EACH".len()..].sql_trim_start();
            starts_with_keyword(rest, "ROW").then_some(rest["ROW".len()..].sql_trim_start())
        })
        .next()?;
    if dialect == "db2" {
        let mut rest = for_each_row;
        if starts_with_keyword(rest, "MODE") {
            let after_mode = rest["MODE".len()..].sql_trim_start();
            let (_, length) = head_word(after_mode);
            rest = after_mode[length..].sql_trim_start();
        }
        return Some(rest);
    }
    Some(for_each_row)
}

fn strip_outer_parentheses(text: &str) -> Option<&str> {
    let trimmed = text.sql_trim();
    if !trimmed.starts_with('(') {
        return None;
    }
    let end = trimmed.trim_end_matches(';').sql_trim_end().len();
    if end == 0 || trimmed.as_bytes().get(end - 1) != Some(&b')') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let quotes = QuoteScanner::new(trimmed);
    let mut depth = 0usize;
    let mut index = 0;
    while index < end {
        if let Some(end) = quotes.end(index) {
            index = end;
            continue;
        }
        match bytes[index] {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && index + 1 != end {
                    return None;
                }
            }
            _ => {}
        }
        index += 1;
    }
    (depth == 0).then(|| trimmed[1..end - 1].sql_trim())
}

/// routine 몸체가 `AS` 뒤 문자열로 감싸였으면 그 안쪽을 꺼낸다(`extract_as_body`).
///
/// MySQL·MariaDB·SQL Server·SQLite의 routine 몸체는 문자열로 감싸이지 않는다 — MySQL `ROUTINE_DEFINITION`은
/// 몸체 문장 자체이고, T-SQL `CREATE PROCEDURE … AS`는 `AS` 뒤가 바로 문장이며, SQLite에는 저장 routine이
/// 없어 routine은 `--sql-dir`·가져온 쿼리 파일의 SQL 원문뿐이다. 이 방언들은 문자열 별칭(`SELECT COUNT(*) AS
/// 'total' FROM orders`)을 받는데, 그 별칭이 몸체로 오인되어 routine 전체가 `total` 한 단어로 바뀌고
/// `body parse failed`로 간선을 모두 잃었다. 그래서 이 방언들에서는 꺼내지 않는다. 다른 방언(PostgreSQL
/// `AS $$…$$`, H2 `CREATE ALIAS … AS $$…$$` 등)은 이전과 같다.
fn quoted_routine_body<'a>(
    dialect: &dyn Dialect,
    body: &'a str,
) -> Option<std::borrow::Cow<'a, str>> {
    if dialect.is::<MySqlDialect>() || dialect.is::<MsSqlDialect>() || dialect.is::<SQLiteDialect>()
    {
        return None;
    }
    extract_as_body(body)
}

/// `AS $$...$$`·`AS $tag$...$tag$`·`AS '...'` 안의 몸체를 꺼낸다 —
/// pg_get_functiondef·SHOW CREATE FUNCTION류 정의문은 몸체를 AS 뒤에
/// 문자열로 담으므로, 그 껍질을 벗겨야 SQL 문장이 나온다.
fn extract_as_body(body: &str) -> Option<std::borrow::Cow<'_, str>> {
    as_body(body).map(|(_, inner)| inner)
}

/// 몸체를 감싼 `AS` 키워드의 위치와 그 안쪽 몸체. 정의문 머리는 그 앞까지다.
fn as_body(body: &str) -> Option<(usize, std::borrow::Cow<'_, str>)> {
    for i in find_all_keywords(body, "AS") {
        let rest = body[i + "AS".len()..].sql_trim_start();
        if rest.starts_with('\'') {
            if let Some(inner) = unquote_sql_string(rest) {
                return Some((i, inner));
            }
        } else if rest.starts_with('$') {
            if let Some(inner) = undollar_quote(rest) {
                return Some((i, inner));
            }
        }
    }
    None
}

/// PostgreSQL routine 정의문이 선언한 `SET search_path`.
///
/// pg_get_functiondef는 proconfig를 ` SET search_path TO 'app', 'public'` 줄로 싣고, 손으로 쓴
/// 정의문은 `SET search_path = app, "Public"`처럼 쓴다. 한 부분 이름의 해석 순서만 바꾼다.
/// 수집하지 않은 스키마와 호출 role에 따른 `$user`는 순서 안 자리를 지켜 두고, 이름이 실제로
/// 그 자리를 지나 해석됐을 때만 알린다 — 스키마를 모두 적은 몸체는 경로의 영향을 받지 않는다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchPath {
    /// 선언 순서의 항목. pg_catalog·pg_temp는 사용자 객체를 담지 않아 뺀다.
    entries: Vec<PathEntry>,
    /// 수집하지 않은 항목을 지나(또는 그곳에 있을 수 있는 채로) 해석한 한 부분 이름.
    uncertain: RefCell<BTreeSet<String>>,
    /// 경로에 수집한 스키마가 없어 해석하지 않은 한 부분 이름.
    unresolved: RefCell<BTreeSet<String>>,
    /// 정의문이 순서를 선언했는가. 아니면 항목은 수집한 모든 스키마(소유 스키마가 처음)이고
    /// 순서에 뜻이 없다.
    declared: bool,
    /// `pg_catalog`보다 먼저 찾는 스키마가 있는가. 그러면 그곳의 타입이 내장 타입 이름을 가린다.
    catalog_late: bool,
    /// 선언이 없는데 둘 이상의 스키마가 담아 고르지 않은 관계 이름.
    ambiguous: RefCell<BTreeSet<String>>,
}

/// search_path 항목 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PathEntry {
    /// 문서에 있는 스키마.
    Collected(String),
    /// 문서에 없는 스키마나 `$user` — 그곳의 같은 이름이 뒤 스키마를 가릴 수 있다.
    Outside(String),
}

impl SearchPath {
    /// 경로를 선언하지 않은 PostgreSQL 몸체의 이름 해석. 다른 방언에는 이 규칙이 없다.
    ///
    /// PostgreSQL은 호출 세션의 `search_path`로 한 부분 이름을 찾고 소유 스키마를 먼저 보지 않는다.
    /// 세션 경로는 문서에 없으므로 이름을 담은 스키마가 하나뿐일 때만 잇고, 둘 이상이면 후보로 남긴다.
    fn undeclared(doc: &CatalogDocument, owner_schema: &str) -> Option<Self> {
        if !matches!(doc.dialect.as_str(), "postgres" | "postgresql") {
            return None;
        }
        let others = doc
            .schemas
            .iter()
            .map(|schema| schema.name.as_str())
            .filter(|name| *name != owner_schema);
        Some(Self {
            entries: std::iter::once(owner_schema)
                .chain(others)
                .map(|name| PathEntry::Collected(name.to_owned()))
                .collect(),
            uncertain: RefCell::default(),
            unresolved: RefCell::default(),
            declared: false,
            catalog_late: false,
            ambiguous: RefCell::default(),
        })
    }

    /// 선언이 없어 고르지 않은 관계 이름마다 후보 정점을 실은 진단이다.
    fn undecided(
        &self,
        g: &Graph,
        owner: &VertexId,
        lookup: Lookup<'_>,
    ) -> Vec<schemagraph_core::Diagnostic> {
        self.ambiguous
            .borrow()
            .iter()
            .map(|name| {
                let candidates: Vec<VertexId> = self
                    .collected()
                    .filter_map(|schema| relation_hit(g, &VertexId::object(schema, name), lookup))
                    // 뷰는 자신을 읽을 수 없다.
                    .filter(|candidate| candidate != owner)
                    .collect();
                schemagraph_core::Diagnostic::new(
                    "SG_SEARCH_PATH_UNDECLARED",
                    format!(
                        "{owner} references {name}, which {} collected schemas hold; the caller's search_path decides and was not declared, so no edge was recorded",
                        candidates.len()
                    ),
                    None,
                )
                .with_candidates(candidates)
            })
            .collect()
    }

    /// 앞 스키마의 사용자 타입이나 도메인이 `regclass` 같은 내장 타입 이름을 가릴 수 있는가.
    ///
    /// 선언이 없으면 호출 세션의 경로가 정한다. 수집기는 도메인을 싣지 않으므로 실제로 가리는지는 문서로 알 수 없다.
    pub(crate) fn shadows_types(&self) -> bool {
        !self.declared || self.catalog_late
    }

    /// 수집한 스키마를 경로 순서로 돌려준다.
    fn collected(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().filter_map(|entry| match entry {
            PathEntry::Collected(schema) => Some(schema.as_str()),
            PathEntry::Outside(_) => None,
        })
    }

    /// 한 부분 관계 이름의 스키마. 이름을 담은 첫 수집 스키마이고, 어느 수집 스키마에도
    /// 없으면 첫 수집 스키마의 누락이다 — PostgreSQL도 경로 밖 스키마를 보지 않는다. 경로에
    /// 수집한 스키마가 없으면 None이다(routine 스키마로 대신 잇지 않는다).
    pub(crate) fn relation_schema(&self, name: &str, holds: impl Fn(&str) -> bool) -> Option<&str> {
        if !self.declared {
            let mut holders = self.collected().filter(|schema| holds(schema));
            let first = holders.next();
            if first.is_some() && holders.next().is_some() {
                self.ambiguous.borrow_mut().insert(name.to_owned());
                return None;
            }
            return first.or_else(|| self.collected().next());
        }
        let mut passed_outside = false;
        for entry in &self.entries {
            match entry {
                PathEntry::Collected(schema) if holds(schema) => {
                    if passed_outside {
                        self.uncertain.borrow_mut().insert(name.to_owned());
                    }
                    return Some(schema);
                }
                PathEntry::Collected(_) => {}
                PathEntry::Outside(_) => passed_outside = true,
            }
        }
        self.missing(name)
    }

    /// 어느 수집 스키마도 담지 않은 이름. 수집하지 않은 항목이 있으면 그곳에 있을 수 있다.
    fn missing(&self, name: &str) -> Option<&str> {
        let first = self.collected().next();
        if first.is_none() {
            self.unresolved.borrow_mut().insert(name.to_owned());
        } else if self
            .entries
            .iter()
            .any(|entry| matches!(entry, PathEntry::Outside(_)))
        {
            self.uncertain.borrow_mut().insert(name.to_owned());
        }
        first
    }

    /// 한 부분 routine 이름의 후보. PostgreSQL처럼 경로의 모든 수집 스키마에서 같은 이름을
    /// 모으고, 앞 스키마와 인자 목록이 같은 뒤 스키마의 routine만 가린다. 인자 목록은 문서가 밝힌
    /// 시그니처 문자열로 비교해, 표기가 다르거나 어느 쪽이든 시그니처를 모르면 둘 다 후보로 남긴다
    /// (하나로 추측하지 않음). 경로에 수집한 스키마가 없으면 None이다.
    ///
    /// 서버는 이 호출을 받을 수 있는 함수만 놓고 가린다. 시그니처에는 기본값이 없으므로, 매개변수가 호출의 인자보다
    /// 많은 앞 함수는 부를 수 없을 수 있어 뒤 함수를 가린다고 보지 않는다. `arguments`가 없으면 인자 없이 부른다.
    fn routine_hit(
        &self,
        g: &Graph,
        catalog: &scope::CatalogIndex<'_>,
        name: &str,
        arguments: Option<&builtins::CallArguments>,
        lookup: Lookup<'_>,
    ) -> Option<RoutineHit> {
        let routines = &lookup.index.routines(g, lookup.ci).routines;
        let mut signatures = BTreeSet::new();
        let mut candidates = Vec::new();
        for schema in self.collected() {
            for id in routines
                .get(&(lookup.key(schema), lookup.key(name)))
                .into_iter()
                .flatten()
            {
                // 순서를 모르면 앞 스키마가 뒤 스키마를 가린다고 볼 수 없어 모두 후보다.
                let signature = self
                    .declared
                    .then(|| builtins::known_signature(g, catalog, id))
                    .flatten();
                if signature.is_some_and(|signature| signatures.contains(signature)) {
                    continue;
                }
                if let Some(signature) = signature {
                    if builtins::takes_exactly(g, catalog, id, arguments) {
                        signatures.insert(signature);
                    }
                }
                candidates.push(id.clone());
            }
        }
        // 함수 해석은 경로 전체를 보므로 수집하지 않은 항목은 어디에 있든 후보를 바꿀 수 있다.
        if candidates.is_empty() {
            self.missing(name)?;
        } else if self
            .entries
            .iter()
            .any(|entry| matches!(entry, PathEntry::Outside(_)))
        {
            self.uncertain.borrow_mut().insert(name.to_owned());
        }
        Some(routine_hit(Some(&candidates)))
    }

    /// 해석하지 못한 routine 이름을 메시지에 적는 방식.
    fn routine_label(&self, name: &str) -> String {
        let mut schemas = self.collected();
        if self.declared {
            let schemas = schemas.collect::<Vec<_>>().join(", ");
            format!("{name} in search_path {schemas}")
        } else {
            // 선언이 없으면 첫 항목이 소유 스키마다.
            schemas
                .next()
                .map_or_else(|| name.to_owned(), |schema| format!("{schema}.{name}"))
        }
    }

    /// 해석이 실제로 경로의 불확실한 항목에 기댄 이름만 note로 만든다.
    fn notes(&self, owner: &VertexId) -> Vec<String> {
        let mut notes = Vec::new();
        let join = |names: &BTreeSet<String>| names.iter().cloned().collect::<Vec<_>>().join(", ");
        let unresolved = self.unresolved.borrow();
        if !unresolved.is_empty() {
            notes.push(format!(
                "routine {owner}: search_path names no collected schema; \
                 unqualified names {} were not resolved",
                join(&unresolved)
            ));
        }
        let uncertain = self.uncertain.borrow();
        if !uncertain.is_empty() {
            let outside: Vec<&str> = self
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    PathEntry::Outside(name) => Some(name.as_str()),
                    PathEntry::Collected(_) => None,
                })
                .collect();
            notes.push(format!(
                "routine {owner}: search_path entries outside the collection ({}) \
                 may hold unqualified names {}",
                outside.join(", "),
                join(&uncertain)
            ));
        }
        notes
    }
}

/// 정의문의 마지막 `SET search_path` 선언을 읽는다. AS 몸체 앞의 머리와, 손으로 쓴 정의문이
/// SET 절을 둘 수 있는 몸체 뒤를 본다. 정의문이 아니거나(몸체 원문만 실린 문서) 선언이
/// 없거나 값을 알 수 없으면(`FROM CURRENT`·`DEFAULT`) None이다. `collected`는 문서에 있는
/// 스키마인지 답한다.
fn routine_search_path(
    dialect: &str,
    body: &str,
    collected: impl Fn(&str) -> bool,
) -> Option<SearchPath> {
    if !matches!(dialect, "postgres" | "postgresql") {
        return None;
    }
    let (body, _) = comments::flatten(body, comments::Lexis::POSTGRES);
    let body = body.as_ref();
    let (start, end) = as_body_span(body)?;
    if !starts_with_keyword(skip_ws_comments(&body[..start]), "CREATE") {
        return None;
    }
    let mut declared = None;
    for clauses in [&body[..start], &body[end..]] {
        for set in find_all_keywords(clauses, "SET") {
            let rest = clauses[set + "SET".len()..].sql_trim_start();
            if !starts_with_keyword(rest, "search_path") {
                continue;
            }
            let rest = rest["search_path".len()..].sql_trim_start();
            let value = if let Some(value) = rest.strip_prefix('=') {
                value
            } else if starts_with_keyword(rest, "TO") {
                &rest["TO".len()..]
            } else {
                continue;
            };
            declared = parse_search_path_value(value, &collected);
        }
    }
    declared
}

/// 몸체를 감싼 `AS` 키워드의 위치와, 닫는 따옴표 바로 뒤의 위치.
fn as_body_span(body: &str) -> Option<(usize, usize)> {
    for i in find_all_keywords(body, "AS") {
        let after = i + "AS".len();
        let rest = body[after..].sql_trim_start();
        let offset = body.len() - rest.len();
        let end = if rest.starts_with('\'') {
            quoted_literal_end(rest)
        } else if rest.starts_with('$') {
            as_dollar_body_end(rest)
        } else {
            None
        };
        if let Some(end) = end {
            return Some((i, offset + end));
        }
    }
    None
}

/// `'...'` 리터럴이 끝나는 바이트 위치('' 이스케이프 포함).
fn quoted_literal_end(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut j = 1;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            if bytes.get(j + 1) == Some(&b'\'') {
                j += 2;
                continue;
            }
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

/// `$tag$...$tag$`가 끝나는 바이트 위치. `undollar_quote`와 같은 태그 규칙이라 같은 몸체를 가리킨다.
fn as_dollar_body_end(rest: &str) -> Option<usize> {
    let tag_end = rest[1..].find('$').map(|k| k + 1)?;
    let tag = &rest[..=tag_end];
    let close = rest[tag.len()..].find(tag)? + tag.len();
    Some(close + tag.len())
}

/// `'a', "B", c` 꼴 값 목록을 읽는다. 문자열·큰따옴표 이름은 그대로, 따옴표 없는 이름은
/// PostgreSQL처럼 소문자로 접는다. 목록은 쉼표가 끊기는 곳(다음 절)에서 끝난다.
fn parse_search_path_value(value: &str, collected: &impl Fn(&str) -> bool) -> Option<SearchPath> {
    let mut entries = Vec::new();
    // `pg_catalog`를 적지 않으면 적은 스키마보다 먼저 찾고, `pg_temp`를 적지 않으면 그보다도 먼저 찾는다. 임시
    // 스키마는 함수를 찾을 때만 빠지고 타입은 찾는다. 세션이 만든 임시 도메인은 문서에 없으므로 앞설 수 있다는
    // 사실만으로 확정하지 않는다. `pg_temp_3`은 이 세션의 임시 스키마가 아닐 수 있어 `pg_temp`를 적은 것으로 치지
    // 않는다.
    let mut catalog_late = None;
    let (mut named_before, mut temp_listed) = (false, false);
    let mut rest = value.sql_trim_start();
    if starts_with_keyword(rest, "FROM") || starts_with_keyword(rest, "DEFAULT") {
        return None;
    }
    loop {
        let (name, after) = search_path_entry(rest)?;
        if name == "pg_catalog" {
            catalog_late.get_or_insert(named_before);
        }
        named_before |= !name.is_empty();
        temp_listed |= name == "pg_temp";
        let entry = match name.as_str() {
            // 빈 이름(`SET search_path TO ''`)과 수집하지 않는 시스템 스키마는 사용자 객체를
            // 담지 않는다. pg_temp_N도 세션 임시 스키마다.
            "" | "pg_catalog" => None,
            temp if temp == "pg_temp" || temp.starts_with("pg_temp_") => None,
            schema if schema != "$user" && collected(schema) => {
                Some(PathEntry::Collected(name.clone()))
            }
            _ => Some(PathEntry::Outside(name.clone())),
        };
        if let Some(entry) = entry.filter(|entry| !entries.contains(entry)) {
            entries.push(entry);
        }
        rest = after.sql_trim_start();
        match rest.strip_prefix(',') {
            Some(next) => rest = next.sql_trim_start(),
            None => {
                return Some(SearchPath {
                    entries,
                    uncertain: RefCell::default(),
                    unresolved: RefCell::default(),
                    declared: true,
                    catalog_late: catalog_late.unwrap_or(false) || !temp_listed,
                    ambiguous: RefCell::default(),
                })
            }
        }
    }
}

/// 목록 항목 하나와 그 뒤 나머지. 알 수 없는 모양이면 None으로 선언 전체를 무시한다.
fn search_path_entry(rest: &str) -> Option<(String, &str)> {
    let quote = rest.chars().next()?;
    if quote == '\'' || quote == '"' {
        let bytes = rest.as_bytes();
        let mut name = String::new();
        let mut i = 1;
        let mut run = 1;
        while i < bytes.len() {
            if bytes[i] == quote as u8 {
                name.push_str(&rest[run..i]);
                if bytes.get(i + 1) == Some(&(quote as u8)) {
                    name.push(quote);
                    i += 2;
                    run = i;
                    continue;
                }
                return Some((name, &rest[i + 1..]));
            }
            i += 1;
        }
        return None;
    }
    let end = identifiers::name_len(rest);
    (end > 0).then(|| {
        let folded = identifiers::Folding::AsciiLower.fold(&rest[..end]);
        (folded, &rest[end..])
    })
}

/// '...' 리터럴의 내용 — '' 이스케이프는 따옴표 하나로 되돌린다.
fn unquote_sql_string(rest: &str) -> Option<std::borrow::Cow<'_, str>> {
    let bytes = rest.as_bytes();
    let mut j = 1;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            if j + 1 < bytes.len() && bytes[j + 1] == b'\'' {
                j += 2;
                continue;
            }
            let inner = &rest[1..j];
            return Some(if inner.contains("''") {
                std::borrow::Cow::Owned(inner.replace("''", "'"))
            } else {
                std::borrow::Cow::Borrowed(inner)
            });
        }
        j += 1;
    }
    None
}

/// $tag$body$tag$ dollar-quote의 내용 — 태그는 $ 사이의 식별자다.
fn undollar_quote(rest: &str) -> Option<std::borrow::Cow<'_, str>> {
    let tag_end = rest[1..].find('$').map(|k| k + 1)?;
    let tag = &rest[..=tag_end]; // "$tag$"
    let inner_start = tag.len();
    let close = rest[inner_start..].find(tag).map(|k| inner_start + k)?;
    Some(std::borrow::Cow::Borrowed(
        rest[inner_start..close].sql_trim(),
    ))
}

/// `EXECUTE FUNCTION f(...)`·`EXECUTE PROCEDURE p(...)` 꼴의 호출 대상을
/// 껍질에서 직접 채취한다 — PG·Oracle 계열은 trigger가 내부 문장 대신
/// routine을 호출하고, 그 이름은 파서가 못 읽는 CREATE TRIGGER 안에 있다.
fn extract_execute_targets(
    body: &str,
    folding: identifiers::Folding,
) -> builtins::Calls<builtins::RoutineCall> {
    let mut out = builtins::Calls::default();
    for i in find_all_keywords(body, "EXECUTE") {
        let rest = body[i + "EXECUTE".len()..].sql_trim_start();
        let name_part = if starts_with_keyword(rest, "FUNCTION") {
            rest["FUNCTION".len()..].sql_trim_start()
        } else if starts_with_keyword(rest, "PROCEDURE") {
            rest["PROCEDURE".len()..].sql_trim_start()
        } else {
            continue;
        };
        // 인용 이름은 공백과 점도 이름의 일부다(`"foo.bar"()`). 글자 종류로 자르지 않고 부분마다 읽는다.
        let Some((mut parts, _)) = identifiers::split_name(name_part, folding) else {
            continue;
        };
        // split_name은 부분이 하나 이상일 때만 돌려준다.
        let name = parts.pop().unwrap_or_default();
        out.record(builtins::RoutineCall {
            schema: parts.pop(),
            name,
            arguments: None,
        });
    }
    out
}

/// 대소문자 무관 접두 + 단어 경계 검사.
fn starts_with_keyword(s: &str, kw: &str) -> bool {
    s.len() >= kw.len()
        && s.as_bytes()[..kw.len()].eq_ignore_ascii_case(kw.as_bytes())
        && s.as_bytes()
            .get(kw.len())
            .is_none_or(|&next| !continues_name(next))
}

/// BEGIN..END 안쪽을 꺼낸다. 인용·주석 안의 키워드는 블록 경계가 아니다.
fn extract_trigger_inner(body: &str) -> Option<&str> {
    // 대문자 사본을 만들지 않는다 — to_uppercase는 비ASCII에서 바이트
    // 오프셋을 바꿔 슬라이스를 틀어뜨린다. 원문에서 case-insensitive로 찾는다.
    let begin = find_all_keywords(body, "BEGIN").first().copied()? + "BEGIN".len();
    let end = find_all_keywords(body, "END").last().copied()?;
    let mut inner = body.get(begin..end)?.sql_trim();
    // SQL/PSM의 BEGIN ATOMIC — ATOMIC은 문장이 아니라 벗겨야 파싱된다.
    if starts_with_keyword(inner, "ATOMIC") {
        inner = inner["ATOMIC".len()..].sql_trim_start();
    }
    (!inner.is_empty()).then_some(inner)
}

/// 첫 `BEGIN`과 마지막 `END` 사이만 읽은 T-SQL routine 몸체를 부분 분석으로 표시한다.
///
/// routine 몸체는 trigger처럼 그 둘 사이를 벗겨 읽는다(`extract_trigger_inner`). 다른 방언의 routine
/// 몸체는 문장 하나(MySQL 복합문, PostgreSQL `BEGIN ATOMIC`)라 벗겨도 잃는 것이 없지만, T-SQL routine
/// 몸체는 문장 목록이고 `BEGIN … END`는 그 안의 블록 문장 하나일 뿐이다. 블록 앞뒤에 문장이 있으면
/// (`CREATE PROCEDURE p AS UPDATE audit …; IF @@ROWCOUNT = 0 BEGIN … END UPDATE orders …`) 그 문장이
/// 소리 없이 빠진 채 `complete`였다. 몸체 전체를 읽으면 sqlparser 0.58이 괄호 없는 T-SQL 매개변수 머리와
/// 세미콜론 없이 이어진 문장을 읽지 못하고, 절차형 추출기는 머리 뒤 텍스트를 선언으로 삼켜 블록 안의
/// 간선까지 잃는 몸체가 있다. 그래서 읽은 간선은 이전과 같게 두고, 블록 밖을 분석하지 않았다고 알린다.
fn note_text_outside_block(parsed: &mut ParsedTrigger) {
    parsed.partial = true;
    parsed.diagnostics.push(schemagraph_core::Diagnostic {
        code: "SG_BODY_PARTIAL".into(),
        message: "T-SQL body text before the first BEGIN or after the last END was not analyzed; only the statements inside that BEGIN/END block were read".into(),
        location: None,
        candidates: Vec::new(),
        omitted_candidates: 0,
    });
}

/// routine 몸체에서 벗긴 블록(첫 `BEGIN`부터 마지막 `END`까지) 밖에, 정의문 머리 말고도 텍스트가 남는가.
///
/// 블록을 벗기지 않는 몸체(`BEGIN`이나 `END`가 없거나 그 사이가 비었다)는 통째로 읽으므로 거짓이다. 남지
/// 않으려면 첫 `BEGIN` 앞에는 공백·주석이나 정의문 머리(`CREATE PROCEDURE … AS`, 마지막 `AS` 키워드까지)만
/// 오고, 마지막 `END` 뒤에는 공백·주석·`;`만 와야 한다. 머리의 끝을 마지막 `AS`로 보는 것은 `AS` 바로 뒤에
/// `BEGIN`이 오는 자리가 정의문 머리뿐이기 때문이다 — 문장 안의 `AS`(`SELECT id AS x`, `CAST(@v AS int)`)
/// 뒤에는 `BEGIN`이 올 수 없어, 그 `AS`가 마지막이면 뒤에 문장 텍스트가 남는다. 함수 머리는 `AS`를 생략할 수
/// 있어(`CREATE FUNCTION f(@a int) RETURNS int BEGIN …`) 따로 본다(`tsql_function_header`). `END TRY`·`END CATCH`로
/// 끝나는 몸체는 꼬리 단어가 남아 참이지만, 벗긴 안쪽에 `BEGIN CATCH`가 남아 문장 파서가 실패하므로 표시되지
/// 않는다(그 몸체는 이전처럼 절차형 추출기가 통째로 읽는다). 첫 `BEGIN`과 마지막 `END`가 서로 짝인지는 보지
/// 않는다(`BEGIN … END UPDATE … BEGIN … END`는 이전처럼 안쪽의 최상위 `END`에서 부분 분석이다).
fn tsql_text_outside_block(body: &str) -> bool {
    if extract_trigger_inner(body).is_none() {
        return false;
    }
    let begins = find_all_keywords(body, "BEGIN");
    let ends = find_all_keywords(body, "END");
    let (Some(&begin), Some(&end)) = (begins.first(), ends.last()) else {
        return false;
    };
    let before = &body[..begin];
    let header_end = if tsql_function_header(before) {
        before.len()
    } else {
        find_all_keywords(before, "AS")
            .last()
            .map_or(0, |at| at + "AS".len())
    };
    let mut after = skip_ws_comments(body.get(end + "END".len()..).unwrap_or(""));
    while let Some(rest) = after.strip_prefix(';') {
        after = skip_ws_comments(rest);
    }
    !skip_ws_comments(&before[header_end..]).is_empty() || !after.is_empty()
}

/// 첫 `BEGIN` 앞 텍스트가 T-SQL 함수 정의 머리(`CREATE [OR ALTER] FUNCTION … RETURNS <형> [WITH <옵션>] [AS]`)
/// 뿐인가.
///
/// T-SQL 스칼라 함수와 다중 문장 테이블 반환 함수의 머리는 `AS`를 생략할 수 있고, 몸체는 `BEGIN … END` 하나라
/// 그 앞에 문장이 올 수 없다. 그래서 `RETURNS` 뒤(반환 형과 옵션)에 문장 머리(`next_statement_start`)가 없으면 첫
/// `BEGIN` 앞 전체를 머리로 본다. `WITH EXECUTE AS`처럼 머리 안에 `EXECUTE`가 오면 거짓이지만, 그 몸체는
/// `EXECUTE` 단어 때문에 절차형 추출기로 가서 블록 밖 표시 경로에 닿지 않는다.
fn tsql_function_header(before: &str) -> bool {
    let mut text = skip_ws_comments(before);
    for word in ["CREATE", "OR", "ALTER", "FUNCTION"] {
        if starts_with_keyword(text, word) {
            text = skip_ws_comments(&text[word.len()..]);
        } else if matches!(word, "CREATE" | "FUNCTION") {
            return false;
        }
    }
    find_all_keywords(text, "RETURNS")
        .first()
        .is_some_and(|&returns| next_statement_start(&text[returns + "RETURNS".len()..]).is_none())
}

/// 인용·주석 바깥의 키워드만 찾는다 — 문자열에 든 SQL은 실행 문맥에서만 푼다.
fn find_all_keywords(s: &str, kw: &str) -> Vec<usize> {
    let quotes = QuoteScanner::new(s);
    let bytes = s.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    // 방금 끝난 인용의 끝. `$$…$$LANGUAGE`의 `$`는 앞 이름의 글자가 아니다.
    let mut quoted = 0;
    while i < bytes.len() {
        if let Some(end) = quotes.end(i) {
            (i, quoted) = (end, end);
            continue;
        }
        if bytes
            .get(i..i + kw.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(kw.as_bytes()))
            && word_boundary(s, i, kw.len(), quoted)
        {
            found.push(i);
        }
        i += 1;
    }
    found
}

/// 위치 i부터 len 바이트가 독립 단어인지 — 식별자 문자로 붙어 있으면
/// 키워드가 아니다. `quoted`는 바로 앞 인용이 끝난 위치다.
fn word_boundary(s: &str, i: usize, len: usize, quoted: usize) -> bool {
    let bytes = s.as_bytes();
    let before_ok = i == 0 || i == quoted || !continues_name(bytes[i - 1]);
    before_ok && bytes.get(i + len).is_none_or(|&next| !continues_name(next))
}

/// 이름을 잇는 글자인가. `from$alt`는 `FROM`이 아니라 이름 하나고, ASCII 밖 글자도 이름의 일부다.
fn continues_name(byte: u8) -> bool {
    is_ident_char(byte) || byte >= 0x80
}

/// 절차형 몸체에서 안전하게 재사용할 수 있는 텍스트 변수 상태.
///
/// 외부 함수 호출·분기·루프·중첩 블록을 만나면 전체 평가를 끄고 변수 값을
/// 비운다. 경로가 여러 개일 때 한 경로의 값으로 다른 경로의 SQL을 추측하지
/// 않기 위해서다.
struct ExtractionState {
    dialect: constant_sql::TextDialect,
    variables: BTreeMap<String, String>,
    capacities: BTreeMap<String, constant_sql::TextCapacity>,
    unicode_capable: BTreeSet<String>,
    format_shadowed: bool,
    evaluation_enabled: bool,
    outer_block_seen: bool,
    declared_symbols: BTreeSet<String>,
    /// PL/pgSQL `ALIAS FOR` 이름 → 같은 저장 위치의 추적 변수 키. 어느 변수인지 모르면 None이다.
    aliases: BTreeMap<String, Option<String>>,
    /// T-SQL 변수 키 → 선언된 철자. 대소문자를 구분하는 collation에서는 `@s`와 `@S`가 다른 변수다.
    spellings: BTreeMap<String, String>,
    /// 철자가 다른 선언이 함께 있어 어느 변수의 값인지 모르는 키.
    collided: BTreeSet<String>,
    /// 지금 몸체를 꺼내 내려간 중첩 DO 블록 수.
    do_depth: usize,
    /// 추적 중인 변수 이름과 값의 바이트 합.
    tracked_bytes: usize,
    /// 추적 상한을 처음 넘은 사유. 그 뒤 동적 SQL을 실제로 접지 못했을 때만 진단에 싣는다.
    tracking_overflow: Option<String>,
    /// 추적 상한이 평가를 끈 뒤, 분기 같은 다른 이유로 꺼지기 전에 변수 값이 필요한 동적
    /// SQL을 접지 못했는가.
    overflow_blocked_folding: bool,
    /// 추출기가 `REPEAT … UNTIL` 블록을 읽었는가. 다른 제어 흐름은 단어로 찾는다.
    repeats: bool,
}

impl ExtractionState {
    fn new(dialect: constant_sql::TextDialect, format_shadowed: bool) -> Self {
        Self {
            dialect,
            variables: BTreeMap::new(),
            capacities: BTreeMap::new(),
            unicode_capable: BTreeSet::new(),
            format_shadowed,
            evaluation_enabled: true,
            outer_block_seen: false,
            declared_symbols: BTreeSet::new(),
            aliases: BTreeMap::new(),
            spellings: BTreeMap::new(),
            collided: BTreeSet::new(),
            do_depth: 0,
            tracked_bytes: 0,
            tracking_overflow: None,
            overflow_blocked_folding: false,
            repeats: false,
        }
    }

    fn invalidate(&mut self) {
        self.evaluation_enabled = false;
        self.invalidate_all_variables();
    }

    fn observe_begin(&mut self) {
        if self.outer_block_seen {
            self.invalidate_control_flow();
        } else {
            self.outer_block_seen = true;
        }
    }

    /// 분기·루프·중첩 블록 뒤로는 추적 상한과 무관하게 평가가 꺼진다. 그 전까지 상한 때문에
    /// 접지 못한 동적 SQL이 없었다면 상한은 결과를 바꾸지 않으므로 사유를 버린다.
    fn invalidate_control_flow(&mut self) {
        if !self.overflow_blocked_folding {
            self.tracking_overflow = None;
        }
        self.invalidate();
    }

    /// 동적 SQL 식을 접지 못했다. 추적 상한이 평가를 끈 뒤라면 그 탓일 수 있으므로 상한
    /// 사유를 몸체 진단으로 남기게 표시한다.
    fn record_unfolded_dynamic_sql(&mut self) {
        if self.tracking_overflow.is_some() {
            self.overflow_blocked_folding = true;
        }
    }

    /// 몸체 진단에 실을 추적 상한 사유. 상한 뒤 동적 SQL을 실제로 접지 못했을 때만 돌려준다
    /// — 그런 동적 SQL이 없으면 변수 값을 버린 것이 결과를 바꾸지 않았다.
    fn take_tracking_limit(&mut self) -> Option<String> {
        let blocked = self.overflow_blocked_folding;
        self.tracking_overflow.take().filter(|_| blocked)
    }

    /// 대입 하나를 지금 변수 환경으로 평가해 값을 싣거나, 불명확하면 지운다.
    fn assign(&mut self, name: &str, expression: &str) {
        let Some(key) = constant_sql::variable_key(name, self.dialect) else {
            self.invalidate_variable(name);
            return;
        };
        if key.is_empty() {
            return;
        }
        let Some(key) = self.storage_key(key) else {
            self.invalidate_all_variables();
            return;
        };
        let value = self.assigned_value(&key, expression);
        self.set_variable(key, value);
    }

    /// 대입식의 확정 텍스트 값. 추적하지 않는 타입·용량 초과·평가 실패는 None이다.
    ///
    /// 변수 환경은 빌려서 평가한다 — 대입마다 환경 전체(값당 최대 64KiB)를 복제하면
    /// 대입 수의 제곱만큼 복사하게 된다.
    fn assigned_value(&self, key: &str, expression: &str) -> Option<String> {
        if !self.evaluation_enabled {
            return None;
        }
        let capacity = self.capacities.get(key).copied()?;
        let value = constant_sql::evaluate_with_format(
            expression,
            self.dialect,
            self.known_variables(),
            !self.format_shadowed,
        )?;
        let unicode_safe = self.dialect != constant_sql::TextDialect::MsSql
            || self.unicode_capable.contains(key)
            || value.is_ascii();
        (unicode_safe && constant_sql::fits_capacity(&value, capacity)).then_some(value)
    }

    /// 확정 값을 싣는다. 값이 없거나 평가가 꺼졌으면 지우고, 추적 상한을 넘으면
    /// 평가를 끄고 사유를 남긴다 — 참조 대입(`b := a`)은 값을 통째로 복사하므로 변수
    /// 수와 총량을 묶지 않으면 작은 몸체 하나가 GB 단위 메모리를 잡는다.
    fn set_variable(&mut self, key: String, value: Option<String>) {
        let previous = self
            .variables
            .get(&key)
            .map_or(0, |old| key.len() + old.len());
        // ASCII 밖 이름의 대소문자 규칙은 서버마다 달라 같은 변수인지 증명하지 못한다.
        let trackable = self.evaluation_enabled && key.is_ascii();
        let Some(value) = value.filter(|_| trackable) else {
            self.remove_variable(&key);
            return;
        };
        let bytes = self.tracked_bytes - previous + key.len() + value.len();
        let count = self.variables.len() + usize::from(previous == 0);
        if let Some(reason) = constant_sql::tracking_overflow(count, bytes) {
            self.tracking_overflow.get_or_insert(reason);
            self.invalidate();
            return;
        }
        self.tracked_bytes = bytes;
        self.variables.insert(key, value);
    }

    fn remove_variable(&mut self, key: &str) {
        if let Some(old) = self.variables.remove(key) {
            self.tracked_bytes -= key.len() + old.len();
        }
    }

    /// 이름이 가리키는 저장 위치의 키. 별칭의 대상을 모르면 None이다.
    fn storage_key(&self, key: String) -> Option<String> {
        match self.aliases.get(&key) {
            Some(target) => target.clone(),
            None => Some(key),
        }
    }

    fn known_variables(&self) -> constant_sql::Variables<'_> {
        constant_sql::Variables {
            values: &self.variables,
            aliases: &self.aliases,
        }
    }

    /// `alt ALIAS FOR sql_cmd`는 `alt`와 `sql_cmd`를 한 변수로 만든다. 어느 쪽에 쓰든 두 이름의 값이 함께 바뀐다.
    fn declare_alias(&mut self, name: Option<&str>, target: &str) {
        let Some(key) = name.and_then(|name| constant_sql::variable_key(name, self.dialect)) else {
            // 별칭의 이름을 모르면 뒤의 어떤 쓰기가 추적 변수를 바꾸는지 알 수 없다.
            self.invalidate();
            return;
        };
        self.declared_symbols.insert(key.clone());
        self.remove_variable(&key);
        self.capacities.remove(&key);
        self.aliases.remove(&key);
        let target = read_target(target);
        let known = match (target.reading, target.names.as_slice()) {
            // `ALIAS FOR user`의 `user`는 값이 아니라 `"user"`로 선언한 변수다.
            (TargetReading::Named | TargetReading::Constant, [name]) => {
                constant_sql::variable_key(name, self.dialect)
            }
            // `blk.v`의 `v`는 이 블록의 변수일 수도, 같은 이름의 매개변수일 수도 있다.
            _ => None,
        };
        let target = known.and_then(|known| self.storage_key(known));
        match target {
            // 추적하지 않는 변수(`$1`, 매개변수, `NEW`)의 별칭에 쓰는 것은 추적 값을 바꾸지 않는다.
            Some(target) if !self.capacities.contains_key(&target) => {}
            target => {
                self.aliases.insert(key, target);
            }
        }
    }

    fn declare(&mut self, name: &str, type_text: &str, expression: Option<&str>) {
        let Some(key) = constant_sql::variable_key(name, self.dialect) else {
            self.invalidate_variable(name);
            return;
        };
        self.declared_symbols.insert(key.clone());
        self.aliases.remove(&key);
        self.remove_variable(&key);
        self.capacities.remove(&key);
        self.unicode_capable.remove(&key);
        self.observe_spelling(name, &key);
        if self.collided.contains(&key) {
            return;
        }
        let Some(capacity) = constant_sql::declared_text_capacity(type_text) else {
            return;
        };
        self.capacities.insert(key.clone(), capacity);
        if constant_sql::is_unicode_text_type(type_text) {
            self.unicode_capable.insert(key);
        }
        if let Some(expression) = expression {
            self.assign(name, expression);
        }
    }

    /// T-SQL 변수·매개변수 선언의 철자를 기억하고, 대소문자만 다른 선언이 이미 있으면 그 키의 값을 더는
    /// 추적하지 않는다. 문서로는 서버 collation을 증명할 수 없어 둘을 한 변수로 접지 않는다.
    fn observe_spelling(&mut self, name: &str, key: &str) {
        if self.dialect != constant_sql::TextDialect::MsSql {
            return;
        }
        let spelling = name.sql_trim().trim_start_matches('@');
        let known = self
            .spellings
            .entry(key.to_owned())
            .or_insert_with(|| spelling.to_owned());
        if known != spelling {
            self.collided.insert(key.to_owned());
        }
    }

    fn invalidate_all_variables(&mut self) {
        self.variables.clear();
        self.tracked_bytes = 0;
    }

    /// 원문에 적힌 이름의 변수 값을 버린다. 어느 변수인지 모르는 인용 이름이면 대소문자만 다른 이름의
    /// 값도 바뀌었을 수 있으므로 그 값을 버린다.
    fn invalidate_variable(&mut self, name: &str) {
        let key = constant_sql::variable_key(name, self.dialect);
        if key.is_none() && identifiers::unicode_body(name.sql_trim()).is_some() {
            self.invalidate_all_variables();
            return;
        }
        let key = key.unwrap_or_else(|| {
            identifiers::name_part(name.sql_trim(), identifiers::Folding::Preserve)
                .map_or_else(String::new, |(value, _)| value.to_ascii_lowercase())
        });
        match self.storage_key(key) {
            Some(key) => self.remove_variable(&key),
            None => self.invalidate_all_variables(),
        }
    }

    /// 출력 대상이 가리킬 수 있는 변수의 값을 모두 버리고, 대상을 어디까지 읽었는지 돌려준다.
    fn invalidate_target(&mut self, target: &str) -> TargetReading {
        let target = read_target(target);
        for name in &target.names {
            self.invalidate_variable(name);
        }
        if target.reading == TargetReading::Named && !target.call && self.is_unresolved(&target) {
            return TargetReading::Unknown;
        }
        target.reading
    }

    /// 대상의 이름 가운데 이 몸체가 선언한 것이 있는가.
    fn declares_any(&self, target: &str) -> bool {
        read_target(target).names.iter().any(|name| {
            constant_sql::variable_key(name, self.dialect)
                .is_some_and(|key| self.declared_symbols.contains(&key))
        })
    }

    /// 대상의 어느 이름도 이 몸체가 선언하지 않았는가. 그러면 무엇을 바꾸는지 모른다.
    fn is_unresolved(&self, target: &OutputTarget<'_>) -> bool {
        target.names.iter().all(|name| {
            // `@v`는 선언 없이도 쓰는 세션 변수라 지역 변수와 겹치지 않는다.
            !name.starts_with('@')
                && constant_sql::variable_key(name, self.dialect)
                    .is_some_and(|key| !self.declared_symbols.contains(&key))
        })
    }

    /// 값이 바뀔 수 있는 인자나 INTO 대상 하나의 값을 버린다. 대상을 끝까지 읽지 못했거나 선언에서 찾지 못했으면
    /// 어느 변수든 바뀌었을 수 있으므로 모두 버린다.
    fn invalidate_possible_output(&mut self, target: &str) {
        // T-SQL 출력 인자는 `@변수`뿐이고, 인자 목록의 끝을 알 수 없어 뒤 문장이 붙어 올 수 있다.
        let every_name_is_written = self.dialect == constant_sql::TextDialect::MsSql;
        if self.invalidate_target(target) == TargetReading::Unknown && !every_name_is_written {
            self.invalidate_all_variables();
        }
    }

    fn evaluate(&self, expression: &str) -> Option<String> {
        let allow_format = !self.format_shadowed;
        if self.evaluation_enabled {
            constant_sql::evaluate_with_format(
                expression,
                self.dialect,
                self.known_variables(),
                allow_format,
            )
        } else {
            // 분기 이후에도 경로와 무관한 리터럴·리터럴 format은 복구한다.
            // 변수는 이미 비웠으므로 이 호출이 값을 추측하지 않는다.
            constant_sql::evaluate_with_format(
                expression,
                self.dialect,
                constant_sql::Variables {
                    values: &BTreeMap::new(),
                    aliases: &self.aliases,
                },
                allow_format,
            )
        }
    }
}

/// plpgsql/plsql 몸체 — 문장 추출기가 꺼낸 SQL을 문장별로 파싱한다.
/// 한 문장이 이상해도 나머지가 살도록 개별 파싱하고, 실패는 미추출 수에
/// 합산한다. 반환의 usize는 추출·파싱에 실패한 문장 수다.
fn parse_procedural_body(
    dialect: &dyn Dialect,
    body: &str,
    text_dialect: constant_sql::TextDialect,
    format_shadowed: bool,
    names: NameRules,
) -> (ParsedTrigger, usize) {
    let (body, unclosed) = scannable_body(dialect, body, text_dialect);
    let body = body.as_ref();
    // 인용 안의 몸체는 바깥 텍스트를 펼 때 문자열로 보고 건너뛴 것이라 따로 편다. 닫히지 않은 주석은 어디까지가
    // 문장인지 모르므로 미추출로 센다. MySQL 텍스트에는 이미 주석이 없다.
    let quoted = quoted_routine_body(dialect, body);
    let (flat, unclosed_inside) = comments::flatten(
        quoted.as_deref().unwrap_or(body),
        comments::Lexis::of(dialect, text_dialect),
    );
    let extracted = quoted.is_some().then_some(flat);
    let starts_in_declare = extracted
        .as_ref()
        .is_some_and(|inner| !starts_with_keyword(skip_ws_comments(inner), "BEGIN"));
    let inner = extracted.unwrap_or(std::borrow::Cow::Borrowed(body));
    let mut state = ExtractionState::new(text_dialect, format_shadowed);
    for name in routine_parameter_names(body, dialect.is::<MsSqlDialect>()) {
        let Some(key) = constant_sql::variable_key(name, text_dialect) else {
            continue;
        };
        // 매개변수의 값은 모른다. 철자를 지역 선언보다 먼저 기억해야 대소문자만 다른 `DECLARE @s`의
        // 값이 매개변수 `@S`의 값으로 접히지 않는다.
        state.observe_spelling(name, &key);
        state.declared_symbols.insert(key);
    }
    let (stmts, mut unextracted) =
        extract_procedural_statements(&inner, &mut state, starts_in_declare);
    unextracted += usize::from(unclosed || unclosed_inside);
    let mut parsed = ParsedTrigger {
        writes: Vec::new(),
        cte_writes: Vec::new(),
        reads: Vec::new(),
        fired_columns: Vec::new(),
        calls: builtins::Calls::default(),
        qualified_calls: Vec::new(),
        builtin_calls: builtins::Calls::default(),
        shadowed_sequences: Vec::new(),
        ignored_relations: BTreeSet::new(),
        qualified_reads: Vec::new(),
        qualified_writes: Vec::new(),
        dml_statements: Vec::new(),
        dml_buckets: BTreeMap::new(),
        creates_relation: false,
        local_relations: BTreeSet::new(),
        shadowed: Vec::new(),
        conditional_locals: false,
        path_changed: false,
        unsettled_names: BTreeMap::new(),
        sequences: Vec::new(),
        aliased_sequences: Vec::new(),
        dynamic_sequences: 0,
        diagnostics: Vec::new(),
        scalar_symbols: state.declared_symbols.clone(),
        partial: false,
        temp_state_safe: true,
        locations_trusted: false,
    };
    note_tracking_limit(&mut parsed, &mut state);
    let body_rules = ExtractedBody {
        dialect,
        rules: CollectRules::new(dialect, names),
        text_dialect,
        format_shadowed,
    };
    for stmt in &stmts {
        collect_extracted(stmt, &mut parsed, &mut unextracted, body_rules);
    }
    // `REPEAT`는 문자열 함수의 이름이기도 해 단어만 찾지 않고, 추출기가 블록으로 읽은 것만 센다.
    let control_flow = state.repeats
        || ["IF", "ELSIF", "ELSEIF", "WHILE", "FOR", "CASE", "LOOP"]
            .iter()
            .any(|keyword| !find_all_keywords(body, keyword).is_empty());
    // 추출한 조각에는 블록 구조가 없어 임시 relation 선언이 어느 갈래 안인지 모른다.
    parsed.conditional_locals = control_flow && !parsed.local_relations.is_empty();
    if control_flow && parsed.dml_statements.iter().any(is_column_dml_statement) {
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic {
            code: "SG_DML_CONTROL_FLOW".into(),
            message: "DML extracted from a control-flow body is analyzed conservatively".into(),
            location: None,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
    }
    invalidate_temp_state_if_unsafe(&mut parsed, body, unextracted);
    (parsed, unextracted)
}

/// 변수 추적 상한에 걸렸으면 그 뒤 동적 SQL을 접지 못했다고 부분 분석으로 표시한다.
fn note_tracking_limit(parsed: &mut ParsedTrigger, state: &mut ExtractionState) {
    if let Some(reason) = state.take_tracking_limit() {
        // 상한 뒤의 변수 값은 버렸으므로 그 뒤 동적 SQL을 상수로 접지 못했다.
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic {
            code: "SG_VARIABLE_STATE_LIMIT".into(),
            message: format!(
                "{reason}; dynamic SQL after the limit was not folded from variable values"
            ),
            location: None,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
    }
}

/// 절차형 몸체에서 꺼낸 문장을 파싱해 모을 때 몸체 전체에 같은 판정이다.
#[derive(Clone, Copy)]
struct ExtractedBody<'a> {
    /// 문장을 읽는 sqlparser 방언.
    dialect: &'a dyn Dialect,
    /// 문장 수집 판정(`collect_trigger_stmt`).
    rules: CollectRules,
    /// 동적 SQL 상수 접기의 방언.
    text_dialect: constant_sql::TextDialect,
    /// PostgreSQL `format`이 사용자 함수로 가려졌는가.
    format_shadowed: bool,
}

/// 추출한 조각 하나에서 최상위 `END` 뒤를 다시 꺼내는 횟수 상한.
///
/// 세미콜론 없는 조각은 다음 `;`까지 이어져, 다시 꺼낼 때마다 남은 텍스트 전체를 다시
/// 토큰화한다. 상한이 없으면 일은 `END` 수 × 조각 길이로 늘어난다(TRY·CATCH 2천 쌍, 200KB 몸체에서
/// 상한 64는 디버그 빌드로 이전의 20배인 7초였다). 상한까지의 일은 조각 길이에 선형이고, 넘은
/// 나머지는 미추출로 센다. T-SQL `TRY`·`CATCH` 한 쌍이 두 번을 쓰므로 세미콜론 없는 한 조각에
/// 그런 블록 여덟 쌍까지는 모두 꺼낸다.
const MAX_REEXTRACTIONS: usize = 16;

/// 추출한 문장 조각 하나를 파싱해 모은다.
///
/// 조각은 다음 `;`까지라, 세미콜론을 생략한 T-SQL `UPDATE a … END TRY BEGIN CATCH UPDATE b … END
/// CATCH`는 한 조각이다. sqlparser는 `UPDATE a` 뒤의 `END`에서 멈추고, 거기서 다시 읽어도
/// `END TRY` 뒤에 `;`가 없어 실패한다(`parse_limits::parse_sql_prefix`). 그러면 앞 문장은 거두고
/// `END`부터의 나머지를 같은 추출기로 다시 꺼낸다 — `END`·`BEGIN`·`TRY`·`CATCH`를 벗기면 `UPDATE b`가
/// 문장 머리로 나온다. 다시 꺼낸 문장은 원문 순서대로 모은다(임시 relation 상태가 순서에 달렸다).
fn collect_extracted(
    stmt: &str,
    parsed: &mut ParsedTrigger,
    unextracted: &mut usize,
    body: ExtractedBody<'_>,
) {
    let mut rounds = 0usize;
    let mut pending = collect_extracted_piece(stmt, parsed, unextracted, body, &mut rounds);
    pending.reverse();
    while let Some(piece) = pending.pop() {
        let mut more = collect_extracted_piece(&piece, parsed, unextracted, body, &mut rounds);
        more.reverse();
        pending.extend(more);
    }
}

/// 조각 하나를 파싱해 모으고, 최상위 `END` 뒤를 읽지 못했으면 그 나머지에서 다시 꺼낸 조각을
/// 돌려준다.
///
/// 나머지는 블록이 끝난 자리라 변수 값을 모르므로, 평가를 끈 새 상태로 꺼낸다(동적 SQL을 변수 값으로
/// 접지 않고 미추출로 센다). 나머지의 위치를 모르면 조각 하나를 미추출로 세고, `MAX_REEXTRACTIONS`를
/// 넘으면 그에 더해 남은 크기를 진단에 싣는다.
fn collect_extracted_piece(
    piece: &str,
    parsed: &mut ParsedTrigger,
    unextracted: &mut usize,
    body: ExtractedBody<'_>,
    rounds: &mut usize,
) -> Vec<String> {
    let prefix = match parse_limits::parse_sql_prefix(body.dialect, piece) {
        Ok(prefix) => prefix,
        // 추출기가 SQL이 아닌 조각을 문장으로 오인한 경우 — 하나의
        // 실패가 전체를 쓰러뜨리지 않게 수만 센다.
        Err(_) => {
            *unextracted += 1;
            // 값을 읽지 못한 경로 변경(`SET search_path FROM CURRENT`)도 뒤 이름의 스키마를 바꾼다.
            parsed.path_changed |= body.dialect.is::<PostgreSqlDialect>()
                && starts_with_keyword(piece.sql_trim_start(), "SET")
                && !find_all_keywords(piece, "search_path").is_empty();
            return Vec::new();
        }
    };
    for mut s in prefix.statements {
        body_relations::normalize_identifiers(&mut s, body.rules.folding);
        collect_trigger_stmt(s, parsed, body.rules);
    }
    let Some(unparsed) = prefix.unparsed else {
        return Vec::new();
    };
    let Some(rest) = unparsed.from.and_then(|from| piece.get(from..)) else {
        *unextracted += 1;
        return Vec::new();
    };
    if *rounds >= MAX_REEXTRACTIONS {
        // 미추출 수는 조각 하나로 세지만 그 안에 문장이 몇 개 남았는지는 모른다 — 남은 크기를
        // 진단에 실어 손실의 범위를 알린다.
        *unextracted += 1;
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic {
            code: "SG_BODY_PARTIAL".into(),
            message: format!(
                "statement extraction stopped after {MAX_REEXTRACTIONS} re-extractions after top-level END in one semicolon-free piece; its remaining {} bytes, which may hold many statements, were not analyzed",
                rest.len()
            ),
            location: None,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
        return Vec::new();
    }
    *rounds += 1;
    let mut state = ExtractionState::new(body.text_dialect, body.format_shadowed);
    state.invalidate();
    let (pieces, missed) = extract_procedural_statements(rest, &mut state, false);
    *unextracted += missed;
    note_tracking_limit(parsed, &mut state);
    parsed.scalar_symbols.extend(state.declared_symbols);
    pieces
}

/// 동적·미추출·DROP 뒤의 임시 relation은 실행 순서를 완전히 복원하지 못하면
/// 이전 바인딩을 재사용하지 않는다.
fn invalidate_temp_state_if_unsafe(parsed: &mut ParsedTrigger, body: &str, unextracted: usize) {
    if parsed.local_relations.is_empty() {
        return;
    }
    let unsafe_state = unextracted > 0
        || !find_all_keywords(body, "DROP").is_empty()
        || !find_all_keywords(body, "EXECUTE").is_empty()
        || !find_all_keywords(body, "EXEC").is_empty();
    if !unsafe_state {
        return;
    }
    parsed.temp_state_safe = false;
    parsed.partial = true;
    parsed.diagnostics.push(schemagraph_core::Diagnostic {
        code: "SG_DML_TEMP_STATE".into(),
        message: "temporary relation state crosses dynamic, dropped, or unextracted SQL; local lineage omitted".into(),
        location: None,
        candidates: Vec::new(),
        omitted_candidates: 0,
    });
}

/// 절차형 몸체(plpgsql·plsql)에서 SQL 문장을 문장 단위로 추출한다.
///
/// 전체 문법을 파싱하는 대신 `;`로 나눈 조각에서 제어 구조 키워드를 벗겨
/// SQL 문장만 복원한다 — 조건식은 서브쿼리를 담을 수 있어 `(`가 있을 때
/// `SELECT`로 싸고, `FOR .. IN <질의>`·`PERFORM`·`EXECUTE '리터럴'`·
/// `:=` 대입·PL/SQL bare 호출은 그에 맞는 SQL로 재작성한다. 꺼내지 못한
/// 문장(동적 SQL 식, 인식 못 한 구문)은 수를 돌려 limitation으로 남긴다 —
/// 추측으로 채우지 않는다.
fn extract_procedural_statements(
    body: &str,
    state: &mut ExtractionState,
    starts_in_declare: bool,
) -> (Vec<String>, usize) {
    let mut stmts: Vec<String> = Vec::new();
    let mut unextracted = 0usize;
    // DECLARE/IS 섹션 안의 조각은 선언문 — 의존 대상이 아니라 미추출로 세지
    // 않되, DEFAULT/:= 안의 서브쿼리는 추출한다. T-SQL에는 선언 섹션이 없어 `DECLARE` 문장 자신의 텍스트에서만
    // 참이다 — 정의문 머리의 `AS` 뒤도, `;` 조각 경계 너머도 선언이 아니다(`has_no_declaration_section`).
    let mut in_declare = starts_in_declare;
    // PL/pgSQL 선언부는 `DECLARE`부터 `BEGIN`까지다. 그 사이의 조각은 이름이 무엇이든 선언이다.
    let mut declare_section = false;
    // MySQL·Db2의 `DECLARE`와 Informix의 `DEFINE`은 `;`로 끝나는 문장 하나다(`declares_by_statement`).
    let mut declare_statement = false;
    for chunk in split_top_level(body) {
        if has_no_declaration_section(state) || std::mem::take(&mut declare_statement) {
            in_declare = false;
        }
        let mut rest = chunk;
        let mut unread = usize::MAX;
        loop {
            // 갈래마다 텍스트를 소비한다. 소비하지 못한 텍스트를 다시 읽으면 끝나지 않으므로 미추출로 세고 멈춘다.
            if rest.len() >= unread {
                unextracted += 1;
                break;
            }
            unread = rest.len();
            // 주석이 선두를 가리면 문장 머리 판별이 깨져 조각째 버려진다 —
            // 프로브 몸체는 `--` 주석을 그대로 담고 오므로 매 반복 건너뛴다.
            rest = skip_ws_comments(rest);
            if rest.is_empty() {
                break;
            }
            if rest.starts_with("<<") {
                // <<label>> 형태의 레이블은 소비하고 계속.
                match rest.find(">>") {
                    Some(end) => rest = &rest[end + 2..],
                    None => break,
                }
                continue;
            }
            // 별칭 이름은 `open`처럼 아래 문장 머리와 같은 단어일 수 있어 먼저 읽는다.
            if in_declare && state.dialect == constant_sql::TextDialect::Postgres {
                if let Some((name, target)) = alias_declaration(rest) {
                    state.declare_alias(name, target);
                    break;
                }
            }
            // 변수 이름도 `open`·`user`처럼 문장 머리와 같은 단어일 수 있다. 이름 바로 뒤가 대입이면 문장이 아니다.
            if !in_declare {
                if let Some((target, value)) = leading_assignment(rest, state) {
                    record_assignment(target, value, &mut stmts, &mut unextracted, state);
                    break;
                }
            }
            if state.dialect == constant_sql::TextDialect::Other {
                if let Some(block) = labeled_block(rest) {
                    in_declare = false;
                    rest = block;
                    continue;
                }
                if let Some(action) = handler_action(rest) {
                    // 핸들러의 동작은 선언이 아니라 실행하는 문장이다. 조건이 맞을 때만 돌므로 분기처럼 다룬다.
                    state.invalidate_control_flow();
                    in_declare = false;
                    let Some(action) = action else {
                        unextracted += 1;
                        break;
                    };
                    rest = action;
                    continue;
                }
            }
            let (word, wlen) = head_word(rest);
            // 선언한 이름(`print integer := f(1)`)은 아래 문장 머리와 같은 단어일 수 있어 먼저 읽는다.
            let declares = match state.dialect {
                constant_sql::TextDialect::Postgres => {
                    declare_section && !opens_section(word, &["BEGIN", "DECLARE"])
                }
                constant_sql::TextDialect::Oracle => {
                    in_declare && !opens_section(word, ORACLE_DECLARATION_HEADS)
                }
                _ => false,
            };
            if declares {
                extract_decl_default(rest, &mut stmts, &mut unextracted, state);
                break;
            }
            match word.to_ascii_uppercase().as_str() {
                "BEGIN" => {
                    state.observe_begin();
                    in_declare = false;
                    declare_section = false;
                    rest = &rest[wlen..];
                }
                "DECLARE" | "DEFINE" | "IS" | "AS" => {
                    in_declare =
                        word.eq_ignore_ascii_case("DECLARE") || !has_no_declaration_section(state);
                    declare_section |= word.eq_ignore_ascii_case("DECLARE");
                    declare_statement = declares_by_statement(word, state);
                    rest = &rest[wlen..];
                    // T-SQL `DECLARE`는 문장 하나다. 세미콜론 없는 조각에서는 뒤 문장이 기본값으로 읽히지
                    // 않게 다음 문장 머리에서 끝내고 계속 꺼낸다(`tsql_declaration_end`).
                    if let Some(end) = word
                        .eq_ignore_ascii_case("DECLARE")
                        .then(|| tsql_declaration_end(rest, state))
                        .flatten()
                    {
                        extract_decl_default(&rest[..end], &mut stmts, &mut unextracted, state);
                        rest = &rest[end..];
                        // 끊은 뒤는 다음 문장이다 — 선언으로 읽지 않는다(`has_no_declaration_section`).
                        in_declare = false;
                    }
                }
                "END" => {
                    rest = &rest[wlen..];
                    // END IF/LOOP/CASE 또는 END <label> — 꼬리 한 단어를 소비한다. T-SQL에서는
                    // 다음 문장의 머리를 꼬리로 먹지 않는다(`end_consumes_tail`).
                    let tail = skip_ws_comments(rest);
                    let (tail_word, tail_len) = head_word(tail);
                    if tail_len > 0 && end_consumes_tail(tail, state) {
                        rest = skip_block_label(&tail[tail_len..], tail_word, state);
                    }
                }
                // T-SQL의 TRY/CATCH·TRAN/TRANSACTION은 BEGIN/END의 꼬리로만
                // 오는 한정자라 소비한다 — 독립 문장 머리가 아니다.
                "LOOP" | "ELSE" | "EXCEPTION" | "REPEAT" | "TRY" | "CATCH" | "TRAN"
                | "TRANSACTION" => {
                    state.repeats |= word.eq_ignore_ascii_case("REPEAT");
                    state.invalidate_control_flow();
                    rest = &rest[wlen..];
                }
                // T-SQL은 조건 뒤가 THEN/LOOP가 아니라 BEGIN이라 둘 다 본다.
                "IF" | "ELSIF" | "ELSEIF" | "WHEN" => {
                    state.invalidate_control_flow();
                    rest = strip_condition(
                        rest,
                        wlen,
                        &["THEN", "BEGIN"],
                        &mut stmts,
                        &mut unextracted,
                    );
                }
                "WHILE" => {
                    state.invalidate_control_flow();
                    // `WHILE … DO`는 MySQL·Db2의 꼴이다. 다른 방언에서 `do`는 조건 안의 이름일 수 있다.
                    let terms: &[&str] = match state.dialect {
                        constant_sql::TextDialect::Other => &["LOOP", "BEGIN", "DO"],
                        _ => &["LOOP", "BEGIN"],
                    };
                    rest = strip_condition(
                        rest,
                        wlen,
                        terms,
                        &mut stmts,
                        &mut unextracted,
                    );
                }
                "UNTIL" => {
                    state.invalidate_control_flow();
                    rest = strip_condition(rest, wlen, &["END"], &mut stmts, &mut unextracted);
                    let tail = skip_ws_comments(rest);
                    if starts_with_keyword(tail, "REPEAT") {
                        rest = skip_block_label(&tail["REPEAT".len()..], "REPEAT", state);
                    }
                }
                "FOR" | "FOREACH" => {
                    state.invalidate_control_flow();
                    rest = strip_for(rest, wlen, &mut stmts, &mut unextracted, state)
                }
                "CASE" => {
                    state.invalidate_control_flow();
                    rest = strip_case_operand(rest, wlen, &mut stmts, &mut unextracted)
                }
                // Informix SPL의 대입문이다. 다른 방언에서 `let`은 routine 이름일 수 있어 대입 모양일 때만 읽는다.
                "LET"
                    if !in_declare
                        && state.dialect == constant_sql::TextDialect::Other
                        && find_top_level(&rest[wlen..], "=", false).is_some() =>
                {
                    strip_let(&rest[wlen..], &mut stmts, &mut unextracted, state);
                    break;
                }
                "RETURN" => rest = strip_return(rest, wlen, &mut stmts, &mut unextracted, state),
                "PERFORM" => {
                    // PERFORM은 결과를 버리는 SELECT — 몸체로는 SELECT와 같다.
                    let target = rest[wlen..].sql_trim();
                    if !target.is_empty() {
                        stmts.push(format!("SELECT {target}"));
                    }
                    break;
                }
                "OPEN" => {
                    // T-SQL `OPEN 커서`에는 FOR 절이 없어, 세미콜론 없는 조각에서는 커서 이름 뒤에
                    // 다음 문장이 붙는다(`OPEN c FETCH … UPDATE log …`). 그 앞에서 끝내고 계속 꺼낸다.
                    let Some(end) = tsql_open_end(&rest[wlen..], state).map(|at| wlen + at) else {
                        strip_open(rest, wlen, &mut stmts, &mut unextracted, state);
                        break;
                    };
                    rest = &rest[end..];
                }
                "EXECUTE" => {
                    // T-SQL에서는 `EXEC`처럼 인자 뒤에 다음 문장이 붙을 수 있다.
                    let end = tsql_statement_end(&rest[wlen..], state).map(|at| wlen + at);
                    let call = &rest[..end.unwrap_or(rest.len())];
                    strip_execute(call, wlen, &mut stmts, &mut unextracted, state);
                    let Some(end) = end else {
                        break;
                    };
                    rest = &rest[end..];
                }
                "EXEC" => {
                    // T-SQL `EXEC proc <args>`는 CALL의 별칭 — EXECUTE와
                    // 달리 동적 SQL이 아니라 routine 호출이 기본이다. 세미콜론 없는 조각에서는
                    // 인자 뒤에 다음 문장이 붙으므로 인자를 그 앞에서 끝내고 계속 꺼낸다.
                    let end = tsql_statement_end(&rest[wlen..], state).map(|at| wlen + at);
                    let call = &rest[..end.unwrap_or(rest.len())];
                    strip_exec_call(call, wlen, &mut stmts, &mut unextracted, state);
                    let Some(end) = end else {
                        break;
                    };
                    rest = &rest[end..];
                }
                "SET" => {
                    // T-SQL `SET @v = <expr>`은 변수 대입 — 우변에 질의가
                    // 있으면 살린다. `SET NOCOUNT ON` 같은 환경 설정은
                    // 문장째 파서에 넘겨 성공하면 간선 없음, 실패하면
                    // 미추출로 세게 둔다. 세미콜론 없는 T-SQL 조각에서는 우변·설정 뒤에
                    // 다음 문장이 붙으므로(`SET @n = 1 UPDATE audit …`) 그 앞에서 끝내고 계속 꺼낸다.
                    let end = tsql_statement_end(&rest[wlen..], state).map(|at| wlen + at);
                    let statement = &rest[..end.unwrap_or(rest.len())];
                    let tail = skip_ws_comments(&statement[wlen..]);
                    if tail.starts_with('@') {
                        if let Some(eq) = find_top_level(tail, "=", false) {
                            let rhs = tail[eq + 1..].sql_trim();
                            let name = variable_name(&tail[..eq]);
                            if let Some(name) = name {
                                assign_tsql_variable(name, &tail[..eq], rhs, state);
                            }
                            if may_depend(rhs) && !is_constant_text(rhs, state) {
                                stmts.push(format!("SELECT {rhs}"));
                            }
                        }
                    } else {
                        stmts.push(statement.sql_trim().to_owned());
                    }
                    let Some(end) = end else {
                        break;
                    };
                    rest = &rest[end..];
                }
                "EXIT" | "CONTINUE" | "ASSERT" => {
                    strip_tail_condition(rest, wlen, &mut stmts);
                    break;
                }
                "DO" => {
                    state.invalidate_control_flow();
                    rest = strip_do(rest, wlen, &mut stmts, &mut unextracted, state)
                }
                "PROCEDURE" | "FUNCTION" | "PACKAGE" => {
                    rest = strip_routine_header(rest, wlen, &mut unextracted, state);
                    in_declare = !has_no_declaration_section(state);
                }
                "CREATE" => {
                    if create_is_routine_header(rest) {
                        rest = strip_routine_header(rest, wlen, &mut unextracted, state);
                        in_declare = !has_no_declaration_section(state);
                    } else {
                        // `CREATE TABLE #t (…)` 뒤에 세미콜론 없이 붙은 문장도 이 텍스트에 묻힌다 — 문장 머리
                        // 갈래와 같이 평가를 끈다(`tsql_swallows_statement`).
                        if state.dialect == constant_sql::TextDialect::MsSql
                            && tsql_swallows_statement(rest, word)
                        {
                            state.invalidate_control_flow();
                        }
                        stmts.push(rest.sql_trim().to_owned());
                        break;
                    }
                }
                // T-SQL Service Broker `RECEIVE`는 변수에 값을 넣지만 추출기가 읽지 않는 문장이다. 그 텍스트의 `=`
                // 대입 변수를 버리고 미추출로 센다. 세미콜론 없이 붙은 다음 문장(`RECEIVE … FROM q EXEC(@s)`)은
                // 그 머리에서 끊어 계속 꺼낸다 — 다음 문장까지 한 덩어리로 버리면 그 문장의 간선을 잃는다.
                "RECEIVE"
                    if state.dialect == constant_sql::TextDialect::MsSql
                        && opens_tsql_receive(&rest[wlen..]) =>
                {
                    let end = tsql_statement_end(&rest[wlen..], state).map(|at| wlen + at);
                    invalidate_assigned_names(&rest[..end.unwrap_or(rest.len())], state);
                    unextracted += 1;
                    let Some(end) = end else {
                        break;
                    };
                    rest = &rest[end..];
                }
                head @ ("GOTO" | "GET" | "RAISE" | "SIGNAL" | "RESIGNAL" | "NULL" | "PRAGMA"
                | "CLOSE" | "FETCH" | "MOVE" | "LEAVE" | "ITERATE" | "PRINT" | "THROW"
                | "RAISERROR" | "WAITFOR" | "DEALLOCATE" | "BREAK")
                    // 뒤 단어들은 T-SQL 문장이다. 다른 방언에서는 `print(x)`처럼 사용자 routine의 이름이다.
                    if state.dialect == constant_sql::TextDialect::MsSql
                        || !matches!(
                            head,
                            "PRINT" | "THROW" | "RAISERROR" | "WAITFOR" | "DEALLOCATE" | "BREAK"
                        ) =>
                {
                    // 세미콜론 없는 T-SQL 조각에서는 이 문장 뒤에 다음 문장이 붙어 있다
                    // (`PRINT ERROR_MESSAGE() INSERT INTO log …`). 이 문장의 절은 다음 문장 머리
                    // 앞에서 끝내고, 그 뒤를 계속 꺼낸다.
                    // 커서·레이블 이름(`FETCH NEXT FROM throw INTO @s`)은 다음 문장 머리가 아니다.
                    let operand = wlen + tsql_named_operand_end(word, &rest[wlen..], state);
                    let clause_end =
                        tsql_statement_end(&rest[operand..], state).map(|at| operand + at);
                    let clause = &rest[wlen..clause_end.unwrap_or(rest.len())];
                    if word.eq_ignore_ascii_case("FETCH") {
                        if let Some(into) = find_top_level(clause, "INTO", true) {
                            invalidate_variable_list(&clause[into + "INTO".len()..], state);
                        }
                    }
                    invalidate_assigned_names(clause, state);
                    if state.dialect == constant_sql::TextDialect::Postgres {
                        match word.to_ascii_uppercase().as_str() {
                            "RAISE" => strip_raise(clause, &mut stmts, &mut unextracted),
                            "FETCH" | "MOVE" => {
                                strip_cursor_direction(clause, &mut stmts, &mut unextracted)
                            }
                            _ => {}
                        }
                    }
                    if state.dialect == constant_sql::TextDialect::Other
                        && opens_section(word, &["SIGNAL", "RESIGNAL"])
                    {
                        strip_signal(clause, &mut stmts, &mut unextracted);
                    }
                    // `PRINT`의 인자는 식 하나라 하위 질의(`(SELECT COUNT(*) FROM audit)`)와 함수 호출
                    // (`dbo.f(1)`)을 담는다. 절을 버리면 그 의존이 빠진 채 `complete`가 되므로 식으로 꺼낸다.
                    if word.eq_ignore_ascii_case("PRINT")
                        && (!find_all_keywords(clause, "SELECT").is_empty()
                            || calls_qualified_name(clause))
                    {
                        stmts.push(format!("SELECT {}", clause.sql_trim()));
                    }
                    let Some(end) = clause_end else {
                        break;
                    };
                    rest = &rest[end..];
                }
                _ => {
                    // 문장 머리가 오면 선언 섹션은 끝났다 — T-SQL은 DECLARE가
                    // BEGIN..END 안의 문장이라 뒤따르는 UPDATE 등이 선언으로
                    // 오인되지 않게 실제 SQL 문장을 우선 본다.
                    if is_statement_head(word) || opens_replace(word, &rest[wlen..], state) {
                        in_declare = false;
                        // T-SQL 문장 뒤에 세미콜론 없이 붙은 `EXEC`는 다음 문장이다(`tsql_exec_after_statement`).
                        let end = tsql_exec_after_statement(rest, word, state);
                        let statement = &rest[..end.unwrap_or(rest.len())];
                        record_variable_writes(statement, word, state);
                        if end.is_some() {
                            // 끊은 문장 텍스트에는 머리 문장 말고도 `SET @s = …`·`SELECT @s = …` 같은 문장이 묻혀
                            // 있을 수 있다. 그 대입을 따라가지 않으므로 뒤 `EXEC(@s)`를 옛 값으로 접지 않게 버린다
                            // (머리 문장 자신의 대입도 함께 버려 그 접기를 잃는다).
                            invalidate_assigned_names(statement, state);
                        } else if state.dialect == constant_sql::TextDialect::MsSql
                            && tsql_swallows_statement(statement, word)
                        {
                            // 끊지 않은 문장 텍스트에 다른 문장이 묻혀 있다(`tsql_swallows_statement`). 그 대입·분기를
                            // 따라가지 않으므로 뒤 조각의 `EXEC(@s)`를 옛 값으로 접지 않게 평가를 끈다.
                            state.invalidate_control_flow();
                        }
                        // SELECT .. INTO <변수>·RETURNING .. INTO <변수>는
                        // 변수 귀속 절 — 벗기지 않으면 변수가 테이블로 오인된다.
                        let plpgsql = state.dialect == constant_sql::TextDialect::Postgres
                            && takes_plpgsql_into(word);
                        let stripped = plpgsql.then(|| strip_plpgsql_into(statement)).flatten();
                        if plpgsql && stripped.is_none() {
                            // 어느 변수가 바뀌었는지, 뒤에 어떤 식이 남았는지 모른다.
                            unextracted += 1;
                            state.invalidate_all_variables();
                        }
                        let stmt =
                            stripped.unwrap_or_else(|| match word.to_ascii_uppercase().as_str() {
                                "SELECT" | "WITH" => strip_select_into(statement),
                                "INSERT" | "UPDATE" | "DELETE" => {
                                    match find_top_level(statement, "RETURNING", true) {
                                        Some(r) => strip_returning_into(statement, r),
                                        None => statement.sql_trim().to_owned(),
                                    }
                                }
                                _ => statement.sql_trim().to_owned(),
                            });
                        if !stmt.is_empty() {
                            stmts.push(stmt);
                        }
                        if let Some(end) = end {
                            rest = &rest[end..];
                            continue;
                        }
                    } else {
                        let tsql = state.dialect == constant_sql::TextDialect::MsSql;
                        // 추출기가 모르는 T-SQL 문장(`SAVE TRANSACTION`·`DBCC`·`BULK INSERT` 등)은 조각
                        // 끝까지를 한 덩어리로 읽는다. 그 뒤에 묻힌 문장은 따라가지 않으므로 평가를 끈다
                        // (`tsql_swallows_statement`). `DECLARE @a int` 뒤 남은 선언 텍스트에는 다음 문장 머리가 없다
                        // (`tsql_declaration_end`가 거기서 끊는다).
                        if tsql && tsql_swallows_statement(rest, word) {
                            state.invalidate_control_flow();
                        }
                        if in_declare {
                            extract_decl_default(rest, &mut stmts, &mut unextracted, state);
                        } else if let Some(p) = find_top_level(rest, ":=", false) {
                            record_assignment(
                                &rest[..p],
                                &rest[p + 2..],
                                &mut stmts,
                                &mut unextracted,
                                state,
                            );
                        } else {
                            // 버리는 텍스트의 `=` 대입도 따라가지 않으므로 그 이름의 값을 버린다(변수에 값을
                            // 넣는 T-SQL `RECEIVE`는 위 갈래가 따로 읽고, PL/pgSQL은 `v = …`도 대입이다).
                            invalidate_assigned_names(rest, state);
                            if !bare_call(rest, &mut stmts, state) {
                                unextracted += 1;
                            }
                        }
                    }
                    break;
                }
            }
        }
    }
    (stmts, unextracted)
}

/// Oracle 선언부에서 변수 선언이 아닌 조각의 머리. `PROCEDURE`·`FUNCTION`은 중첩 routine이다.
const ORACLE_DECLARATION_HEADS: &[&str] = &[
    "BEGIN",
    "DECLARE",
    "DEFINE",
    "IS",
    "AS",
    "END",
    "PROCEDURE",
    "FUNCTION",
    "PACKAGE",
    "CREATE",
    "PRAGMA",
];

/// 선언부의 조각이 변수 선언이 아니라 구역이나 routine을 여는 단어로 시작하는가.
fn opens_section(word: &str, heads: &[&str]) -> bool {
    heads.iter().any(|head| word.eq_ignore_ascii_case(head))
}

/// 문장 앞의 이름(`v`·`blk.v`·`v[1]`) 바로 뒤가 대입이면 대상과 우변이다.
///
/// PL/pgSQL은 `:=` 대신 `=`도 받는다. 다른 문장의 머리와 섞이지 않게 `=`는 선언한 이름에서만 대입으로 본다.
/// T-SQL의 대입은 `SET`·`SELECT` 안에만 있다.
fn leading_assignment<'a>(text: &'a str, state: &ExtractionState) -> Option<(&'a str, &'a str)> {
    if state.dialect == constant_sql::TextDialect::MsSql {
        return None;
    }
    let rest = name_chain_end(text, &['(', '['])?;
    let target = &text[..text.len() - rest.len()];
    let value = rest.strip_prefix(":=").or_else(|| {
        rest.strip_prefix('=').filter(|_| {
            state.dialect == constant_sql::TextDialect::Postgres && state.declares_any(target)
        })
    })?;
    Some((target, value))
}

/// 대입문 하나의 값을 추적하고, 우변과 대상 첨자의 서브쿼리·함수 호출만 SELECT로 살린다.
fn record_assignment(
    target: &str,
    value: &str,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) {
    let value = value.sql_trim();
    // 첨자도 실행할 때 평가하는 식이다(`v[s.f(1)] := 22`).
    let subscripts = subscript_expressions(target);
    // PL/pgSQL의 대상은 이름과 첨자뿐이다. 다른 모양이면 거기 적힌 식을 놓쳤을 수 있다.
    if subscripts.is_none()
        || state.dialect == constant_sql::TextDialect::Postgres
            && name_chain_end(skip_ws_comments(target), &['(', '[']) != Some("")
    {
        *unextracted += 1;
    }
    for expression in subscripts
        .into_iter()
        .flatten()
        .filter(|text| may_depend(text))
    {
        stmts.push(format!("SELECT {}", expression.sql_trim()));
    }
    match read_target(target).names.as_slice() {
        [name] => state.assign(name, value),
        // `blk.v := …`은 어느 변수의 대입인지 모른다(`read_target`). 이름을 끝까지 읽지
        // 못하면 어느 값이든 바뀌었을 수 있다.
        _ => {
            if state.invalidate_target(target) != TargetReading::Named {
                state.invalidate_all_variables();
            }
        }
    }
    if may_depend(value) && !is_constant_text(value, state) {
        stmts.push(format!("SELECT {value}"));
    }
}

/// Informix `LET v [, w …] = <식> [, <식> …]`의 대입을 추적하고 우변의 의존을 꺼낸다(`LET` 뒤 텍스트 기준).
///
/// 여러 값을 돌려주는 호출이나 질의 하나를 여러 변수에 넣을 수 있어(`LET a, b = f(1)`) 변수와 식의 짝을 맞추지 않는다.
fn strip_let(
    clause: &str,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) {
    let Some(sign) = find_top_level(clause, "=", false) else {
        *unextracted += 1;
        return;
    };
    let value = clause[sign + 1..].sql_trim();
    let targets = split_top_level_commas(&clause[..sign]);
    if value.is_empty() {
        *unextracted += 1;
    }
    if let [target] = targets.as_slice() {
        record_assignment(target, value, stmts, unextracted, state);
        return;
    }
    for target in targets {
        state.invalidate_target(target);
    }
    push_expression(value, stmts);
}

/// `SIGNAL|RESIGNAL … SET <항목> = <식> [, …]`와 Db2의 옛 꼴 `SIGNAL SQLSTATE '…' (<식>)`의 식을 꺼낸다.
///
/// Db2는 메시지 자리에 식을 받는다. MySQL은 리터럴과 변수만 받으므로 꺼낼 것이 없다.
fn strip_signal(clause: &str, stmts: &mut Vec<String>, unextracted: &mut usize) {
    let Some(set) = find_top_level_word(clause, |word, _| word == "SET") else {
        if let Some(open) = clause.find('(') {
            push_expression(&clause[open..], stmts);
        }
        return;
    };
    for item in split_top_level_commas(&clause[set + "SET".len()..]) {
        match find_top_level(item, "=", false) {
            Some(sign) => push_expression(&item[sign + 1..], stmts),
            None => *unextracted += 1,
        }
    }
}

/// T-SQL `SET @v = <식>`·`SET @v += <식>` 대입을 추적한다.
///
/// `+=`는 `@v = @v + <식>`이다 — 문자열이면 이어 붙인 값을 추적한다. 예전에는 `=` 앞의 연산자를 보지
/// 않아 `SET @s += N' WHERE 1 = 0'`이 `@s`를 덧붙인 조각으로 덮어썼다. 다른 복합 대입(`-=`·`*=` 등)은
/// 값을 따라가지 않고 버린다.
fn assign_tsql_variable(name: &str, lhs: &str, rhs: &str, state: &mut ExtractionState) {
    match lhs.sql_trim_end().chars().last() {
        Some('+') => state.assign(name, &format!("{name} + {rhs}")),
        Some('-' | '*' | '/' | '%' | '&' | '|' | '^') => state.invalidate_variable(name),
        _ => state.assign(name, rhs),
    }
}

/// T-SQL `DECLARE …`(`DECLARE` 뒤 텍스트 기준)가 끝나고 다음 문장 머리가 시작하는 위치다.
///
/// 끊지 않으면 선언이 조각 끝까지 이어져, `DECLARE @m int = 1 UPDATE orders …`의 `UPDATE`가 기본값으로 읽힌 채
/// 소리 없이 빠졌다(`DECLARE @t TABLE (…)` 뒤도 같다). 커서 선언(`DECLARE c CURSOR FOR SELECT …`)은 `FOR` 뒤
/// `SELECT`에서 끊겨, 그 질의를 문장 머리 갈래가 읽는다 — 끊지 않을 때 `extract_decl_default`가 `FOR` 뒤를 질의로
/// 꺼내던 것과 같고, 질의 뒤에 붙은 `EXEC(@s)`는 `tsql_exec_after_statement`로 다음 문장이 된다. 커서 이름이 끊기
/// 머리 단어여도(`DECLARE throw CURSOR FOR SELECT …`) 그 단어의 갈래가 `FOR` 뒤 `SELECT`에서 끊겨 결과가 같다.
/// T-SQL이 아니거나 뒤에 다음 문장이 없으면 `None`이다.
fn tsql_declaration_end(after_declare: &str, state: &ExtractionState) -> Option<usize> {
    tsql_statement_end(after_declare, state)
}

/// 이 방언에 선언 섹션이 없어, 선언 모드가 `DECLARE` 문장 자신의 텍스트에서만 참인가.
///
/// PL/pgSQL·PL/SQL의 `DECLARE`·`IS` 섹션과 routine 정의문 머리(`PROCEDURE p IS`) 뒤 선언부는 `;`로 끝나는 선언 여럿을
/// 담지만, T-SQL `DECLARE`는 문장 하나이고 선언 섹션이 없다. 정의문 머리(`CREATE PROCEDURE p AS`) 뒤에는 바로 문장이
/// 온다. 그런데 선언 모드가 머리 `AS` 뒤에서 켜지고 `;` 너머로 이어져, `DECLARE @m int; RECEIVE TOP (1) @s =
/// message_body FROM q; EXEC(@s);`처럼 추출기가 갈래로 읽지 않는 문장이 선언으로 읽혔다. 그러면 `RECEIVE`의 대입을
/// 버리지 않아 뒤 `EXEC(@s)`를 선언 때 값으로 접는 거짓 쓰기 간선이 생겼고, 그런 문장(`SAVE TRANSACTION`·`DBCC`·
/// `BULK INSERT`·레이블 뒤 문장)은 미추출로 세지 않은 채 사라졌다. T-SQL에서는 머리 `AS`·`IS` 뒤에서 선언 모드를 켜지
/// 않고, `;` 조각마다와 세미콜론 없는 `DECLARE`가 끊긴 뒤(`tsql_declaration_end`)에 끈다 — 그런 문장은 다른 문장
/// 뒤에서처럼 모르는 문장으로 읽혀 세어진다. T-SQL 몸체는 선언 모드로 시작하지도 않는다(`quoted_routine_body`가 T-SQL
/// 문자열 몸체를 찾지 않는다).
fn has_no_declaration_section(state: &ExtractionState) -> bool {
    state.dialect == constant_sql::TextDialect::MsSql
}

/// 한정한 이름의 호출(`dbo.f(…)`·`[dbo].[f](…)`)이 있는가.
///
/// T-SQL의 스칼라 사용자 함수는 두 부분 이상의 이름으로만 부른다. 한 부분 이름은 `ERROR_MESSAGE()`처럼 내장 함수다.
fn calls_qualified_name(text: &str) -> bool {
    let quotes = QuoteScanner::new(text);
    let mut at = 0;
    while at < text.len() {
        if let Some(end) = quotes.end(at) {
            at = end;
            continue;
        }
        at += 1;
        let member = text.as_bytes()[at - 1] == b'.'
            && identifiers::name_part(
                skip_ws_comments(&text[at..]),
                identifiers::Folding::Preserve,
            )
            .is_some_and(|(_, after)| skip_ws_comments(after).starts_with('('));
        if member {
            return true;
        }
    }
    false
}

/// 이 방언에서 `word`가 여는 선언이 `;`로 끝나는 문장 하나인가.
///
/// MySQL·MariaDB·Db2의 `DECLARE x INT;`와 Informix의 `DEFINE x INT;`는 블록 안의 문장이고 그 뒤는 선언부가 아니다.
/// 선언 모드를 `;` 너머로 이으면 `DECLARE x INT; LOAD DATA …;`처럼 추출기가 모르는 문장이 선언으로 읽혀, 미추출로
/// 세지 않은 채 사라진다. PL/SQL 호환 모드의 `IS` 뒤 선언부는 이 단어로 열지 않아 그대로 이어진다.
fn declares_by_statement(word: &str, state: &ExtractionState) -> bool {
    state.dialect == constant_sql::TextDialect::Other
        && (word.eq_ignore_ascii_case("DECLARE") || word.eq_ignore_ascii_case("DEFINE"))
}

/// 닫는 단어 뒤에 붙은 블록 레이블(`END LOOP lp`)을 건너뛴다.
///
/// MySQL·Db2에서만 읽는다. T-SQL은 세미콜론을 생략할 수 있어 그 자리가 다음 문장의 머리일 수 있다.
fn skip_block_label<'a>(rest: &'a str, closer: &str, state: &ExtractionState) -> &'a str {
    const CLOSERS: &[&str] = &["LOOP", "WHILE", "REPEAT", "FOR", "CASE", "IF"];
    if state.dialect != constant_sql::TextDialect::Other || !opens_section(closer, CLOSERS) {
        return rest;
    }
    identifiers::name_part(skip_ws_comments(rest), identifiers::Folding::Preserve)
        .map_or(rest, |(_, after)| after)
}

/// `레이블: LOOP|WHILE|REPEAT|FOR|BEGIN …`(MySQL·Db2)에서 레이블 뒤의 블록이다.
fn labeled_block(text: &str) -> Option<&str> {
    let (_, after) = identifiers::name_part(text, identifiers::Folding::Preserve)?;
    let block = skip_ws_comments(skip_ws_comments(after).strip_prefix(':')?);
    let (head, _) = head_word(block);
    opens_section(head, &["LOOP", "WHILE", "REPEAT", "FOR", "BEGIN"]).then_some(block)
}

/// `{EXIT|CONTINUE|UNDO} HANDLER FOR <조건>[, <조건>…] <문장>`(MySQL·Db2)에서 실행할 문장이다.
///
/// 핸들러가 아니면 `None`, 핸들러지만 조건이나 문장을 읽지 못하면 `Some(None)`이다. 루프 제어문 `EXIT WHEN`과 첫
/// 단어가 같아, 거기서 읽으면 핸들러의 첫 문장(보상 쓰기, 로그 호출)이 소리 없이 빠진다.
fn handler_action(text: &str) -> Option<Option<&str>> {
    let (kind, length) = head_word(text);
    let after = skip_ws_comments(&text[length..]);
    if !opens_section(kind, &["EXIT", "CONTINUE", "UNDO"]) || !starts_with_keyword(after, "HANDLER")
    {
        return None;
    }
    let after = skip_ws_comments(&after["HANDLER".len()..]);
    if !starts_with_keyword(after, "FOR") {
        return Some(None);
    }
    let mut rest = &after["FOR".len()..];
    loop {
        let Some(after) = skip_handler_condition(skip_ws_comments(rest)) else {
            return Some(None);
        };
        let after = skip_ws_comments(after);
        match after.strip_prefix(',') {
            Some(next) => rest = next,
            None => return Some((!after.is_empty()).then_some(after)),
        }
    }
}

/// 핸들러 조건 하나 — 오류 번호, `SQLSTATE [VALUE] '…'`, `NOT FOUND`, `SQLEXCEPTION` 같은 조건 이름 — 의 뒤다.
fn skip_handler_condition(text: &str) -> Option<&str> {
    let number = text.trim_start_matches(|c: char| c.is_ascii_digit());
    if number.len() < text.len() {
        return Some(number);
    }
    if starts_with_keyword(text, "SQLSTATE") {
        let mut state = skip_ws_comments(&text["SQLSTATE".len()..]);
        if starts_with_keyword(state, "VALUE") {
            state = skip_ws_comments(&state["VALUE".len()..]);
        }
        // SQLSTATE는 영숫자 다섯 글자라 이스케이프가 없다.
        let quote = state.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        return state[1..].split_once(quote).map(|(_, after)| after);
    }
    if starts_with_keyword(text, "NOT") {
        let found = skip_ws_comments(&text["NOT".len()..]);
        return starts_with_keyword(found, "FOUND").then(|| &found["FOUND".len()..]);
    }
    identifiers::name_part(text, identifiers::Folding::Preserve).map(|(_, after)| after)
}

/// MySQL·MariaDB의 `REPLACE [INTO] t …` 문장인가. `REPLACE(`는 함수다.
fn opens_replace(word: &str, after: &str, state: &ExtractionState) -> bool {
    state.dialect == constant_sql::TextDialect::Other
        && word.eq_ignore_ascii_case("REPLACE")
        && !skip_ws_comments(after).starts_with('(')
}

/// T-SQL `SELECT`·`UPDATE`·`DELETE`·`MERGE` 문장(`statement`, 머리 단어 `head`부터) 바로 뒤에 세미콜론 없이 붙은
/// `EXEC`·`EXECUTE`의 위치다.
///
/// 문장 머리 갈래는 조각 끝까지를 한 문장으로 넘긴다. sqlparser는 `SELECT @s = name FROM customers EXEC(@s)`의
/// `EXEC(@s)`를 컬럼 목록이 붙은 테이블 별칭으로 읽어, 동적 SQL이 소리 없이 빠진 채 `complete`였다. `EXEC`·`EXECUTE`는
/// T-SQL 예약어라 이 네 문장의 최상위(인용·괄호·`CASE … END` 밖)에는 다음 문장으로만 온다. 그 앞에 다른 문장
/// 경계(`END`, `FETCH`·`PRINT`·`IF` 같은 문장 머리 — 이 네 문장 안에 오는 `SELECT`·`INSERT`·`UPDATE`·`DELETE`·`SET`
/// 은 빼고)가 먼저 나오면 끊지 않는다: 그 사이 문장(`END FETCH … INTO @s`)은 최상위 `END` 뒤 다시 꺼내기가 따로
/// 읽어 이 추출 상태의 `@s`를 버리지 못하므로, 끊으면 뒤 `EXEC(@s)`를 옛 값으로 접는다. `SELECT … OFFSET … FETCH
/// NEXT …`의 `FETCH`도 그래서 끊지 않는 쪽이다. 이 네 문장 안에 올 수 있는 `SELECT`·`INSERT`·`UPDATE`·`DELETE`·
/// `SET`은 경계로 보지 않으므로, 끊은 문장 텍스트에 다른 문장(`DELETE FROM log SET @s = … EXEC(@s)`의 `SET @s = …`)이
/// 묻혀 있을 수 있다 — 호출자는 끊은 뒤 그 텍스트의 `=` 대입을 모두 버린다(`invalidate_assigned_names`; T-SQL에서
/// 스칼라 변수에 값을 넣는 다른 문장 `FETCH … INTO`·`EXEC … OUTPUT`은 경계라 이 텍스트에 오지 않는다). `INSERT … EXEC
/// proc`은 한 문장이고, `WITH`로 시작하는 문장은 뒤 DML이 `INSERT`일 수 있어 끊지 않는다. T-SQL이 아니면 `None`이다.
fn tsql_exec_after_statement(
    statement: &str,
    head: &str,
    state: &ExtractionState,
) -> Option<usize> {
    const INSIDE_DML: [&str; 5] = ["SELECT", "INSERT", "UPDATE", "DELETE", "SET"];
    let cuts = ["SELECT", "UPDATE", "DELETE", "MERGE"];
    if state.dialect != constant_sql::TextDialect::MsSql
        || !cuts.iter().any(|cut| head.eq_ignore_ascii_case(cut))
    {
        return None;
    }
    let body = &statement[head.len()..];
    let boundary = find_top_level_word(body, |upper, after| match upper {
        "END" => true,
        "WITH" => opens_cte(after),
        word => TSQL_STATEMENT_HEADS.contains(&word) && !INSIDE_DML.contains(&word),
    })?;
    let (word, _) = head_word(&body[boundary..]);
    (word.eq_ignore_ascii_case("EXEC") || word.eq_ignore_ascii_case("EXECUTE"))
        .then_some(head.len() + boundary)
}

/// 세미콜론 없는 T-SQL에서 끊지 않고 한 문장으로 보낸 텍스트(`statement`, 머리 단어 `head`부터)가 머리 문장 자신의
/// 절 뒤에 다른 문장을 품는가.
///
/// 문장 머리 갈래는 끊을 자리(`tsql_exec_after_statement`)가 없으면 조각 끝까지를 한 문장으로 보낸다. 그 안에 묻힌
/// `SET @s = …`·`SELECT @s = …`·`FETCH … INTO @s`·`IF`·`END` 같은 문장은 변수 추적이 보지 못한다. 그런데 다음
/// `;` 뒤 조각의 `EXEC(@s)`를 옛 값으로 접으면 실행되지 않는 문장이 쓰기 간선이 됐다
/// (`UPDATE log SET msg = 'x' SET @s = N'…' PRINT 'x'; EXEC(@s);`). 묻힌 문장이 있으면 호출자가 평가를 끈다.
///
/// 묻힌 문장의 머리는 다음 문장 머리(`TSQL_STATEMENT_HEADS`)와 CTE를 여는 `WITH`, 그리고 변수에 값을 넣는
/// `RECEIVE`(뒤가 `TOP`·`*`·`@`일 때 — `opens_tsql_receive`)다. `THROW`와 `CALL`은
/// 빼는데, T-SQL 예약어가 아니라 컬럼 이름으로 올 수 있고 `THROW` 문장은 앞 문장이 `;`로 끝나야 해서 묻힐 수 없으며
/// `CALL`은 T-SQL 문장이 아니기 때문이다. 최상위 `END` 뒤는 `parse_sql_prefix`가 평가를 끈 새 상태로 다시 꺼내 이 추출
/// 상태가 보지 못하지만, 그 뒤에서 변수에 값을 넣거나 흐름을 바꾸는 문장은 위 머리로 시작하므로 `END` 자체는 묻힌
/// 문장으로 보지 않는다(마지막 `END`마다 평가를 끄지 않는다). 머리 문장 문법 안의 문장 머리 단어는 묻힌 문장이
/// 아니다: 집합 연산 바로 뒤 `SELECT`(`UNION [ALL] SELECT`), `OFFSET … ROWS` 바로 뒤 `FETCH {FIRST|NEXT} <수>`,
/// 커서 질의의 `FOR UPDATE`, `INSERT`의 원본 `SELECT`·`EXEC`(원본이 하나도 나오기 전, `VALUES` 앞에서만),
/// `UPDATE`의 첫 `SET`, `ALTER`의 `SET`(뒤가 `@` 변수가 아닐 때), `BULK INSERT`, `GRANT`·`REVOKE`·`DENY`의 권한
/// 목록(첫 `ON`·`TO`·`FROM` 앞), `ALTER`의 `ON DELETE`·`ON UPDATE`와 그 바로 뒤 `SET`,
/// `CREATE … AS SELECT`, `DROP`·`ALTER`의 `IF EXISTS <이름>`. `WITH` 문장은 CTE 목록 뒤 첫 문장 머리(T-SQL에서는
/// DML·`MERGE`)를 머리로 본다. `MERGE`는 `;`로 끝나야 하는 문장이라(T-SQL 오류 10713) 그 뒤에 묻힌 문장이 없다 — 보지 않는다.
fn tsql_swallows_statement(statement: &str, head: &str) -> bool {
    let mut head = head.to_ascii_uppercase();
    let mut body = &statement[head.len()..];
    let is_head = |upper: &str, after: &str| match upper {
        "WITH" => opens_cte(after),
        "THROW" | "CALL" => false,
        "RECEIVE" => opens_tsql_receive(after),
        word => TSQL_STATEMENT_HEADS.contains(&word),
    };
    if head == "WITH" {
        let Some(at) = find_top_level_word(body, is_head) else {
            return false;
        };
        let (word, len) = head_word(&body[at..]);
        head = word.to_ascii_uppercase();
        body = &body[at + len..];
    }
    if head == "MERGE" {
        return false;
    }
    // 머리 문법이 바로 다음 단어로 허용한 문장 머리의 자리(그 단어부터 끝까지의 길이 — 자리마다 다르다).
    let adjacent = Cell::new(None::<usize>);
    // `UPDATE`의 `SET`, `INSERT`의 원본, `BULK`의 `INSERT`, `GRANT` 등의 `ON`·`TO`·`FROM`이 이미 나왔는가.
    let clause_seen = Cell::new(false);
    let swallowed = find_top_level_word(body, |upper, after| {
        let next = skip_ws_comments(after);
        let here = Some(after.len() + upper.len());
        let allowed_here = adjacent.get() == here;
        let allow_next = |words: &[&str], next: &str| {
            if words.iter().any(|word| starts_with_keyword(next, word)) {
                adjacent.set(Some(next.len()));
            }
        };
        match (head.as_str(), upper) {
            (_, "UNION" | "EXCEPT" | "INTERSECT") => {
                let next = if starts_with_keyword(next, "ALL") {
                    skip_ws_comments(&next["ALL".len()..])
                } else {
                    next
                };
                allow_next(&["SELECT"], next);
            }
            (_, "ROWS" | "ROW") if starts_with_keyword(next, "FETCH") => {
                // `OFFSET … ROWS FETCH {FIRST|NEXT} <수> ROWS ONLY`의 수는 숫자·변수·괄호 식이다. 커서를
                // 읽는 `FETCH NEXT FROM c`는 묻힌 문장이다
                // (`UPDATE STATISTICS t WITH SAMPLE 10 ROWS FETCH NEXT FROM c …`).
                let direction = skip_ws_comments(&next["FETCH".len()..]);
                let count = ["FIRST", "NEXT"]
                    .iter()
                    .find(|word| starts_with_keyword(direction, word))
                    .map(|word| skip_ws_comments(&direction[word.len()..]));
                if count.is_some_and(|count| {
                    count.starts_with(|c: char| c.is_ascii_digit() || c == '@' || c == '(')
                }) {
                    adjacent.set(Some(next.len()));
                }
            }
            (_, "FOR") => allow_next(&["UPDATE"], next),
            ("ALTER", "ON") => allow_next(&["DELETE", "UPDATE"], next),
            ("ALTER", "DELETE" | "UPDATE") => allow_next(&["SET"], next),
            ("CREATE", "AS") => allow_next(&["SELECT"], next),
            ("INSERT", "VALUES") | ("GRANT" | "REVOKE" | "DENY", "ON" | "TO" | "FROM") => {
                clause_seen.set(true)
            }
            _ => {}
        }
        if !is_head(upper, after) || allowed_here {
            return false;
        }
        let in_clause = match (head.as_str(), upper) {
            ("INSERT", "SELECT" | "EXEC" | "EXECUTE") | ("UPDATE", "SET") | ("BULK", "INSERT") => {
                !clause_seen.replace(true)
            }
            // `ALTER TABLE t SET (…)`·`ALTER DATABASE d SET 옵션` — 변수 대입 `SET @v = …`는 묻힌 문장이다
            // (`@`로 시작하지 않는 `SET` 문장은 옵션이라 변수에 값을 넣지 않는다).
            ("ALTER", "SET") => !next.starts_with('@'),
            ("GRANT" | "REVOKE" | "DENY", _) => !clause_seen.get(),
            ("DROP" | "ALTER", "IF") => {
                starts_with_keyword(next, "EXISTS")
                    && !skip_ws_comments(&next["EXISTS".len()..]).starts_with('(')
            }
            _ => false,
        };
        !in_clause
    });
    swallowed.is_some()
}

/// 절차형 추출기가 `END` 바로 뒤 단어(`tail`의 첫 단어)를 그 `END`의 꼬리로 소비하는가.
///
/// PL/pgSQL·PL/SQL·MySQL의 `END IF`·`END LOOP`·`END CASE`·`END <레이블>`은 꼬리 한 단어가 붙고, 그 방언들은
/// 문장마다 `;`가 있어 `END` 뒤 다른 문장은 같은 조각에 오지 않는다. T-SQL은 문장 사이 `;`를 생략할 수 있어
/// `… END UPDATE orders …`의 `UPDATE`를 꼬리로 먹으면 그 문장을 잃었다(미추출로 셈). 그래서 T-SQL에서는
/// 다른 T-SQL 끊기 자리와 같은 다음 문장 머리(`starts_with_tsql_statement_head`: DML·`EXEC`·`SET`·`IF`·`WHILE`·
/// `DECLARE`·`FETCH`·`PRINT` 등 `TSQL_STATEMENT_HEADS`, CTE를 여는 `WITH`, 변수에 값을 넣는 `RECEIVE`)를 먹지
/// 않는다. 블록 단어(`BEGIN`·`END`)와 그 밖의 단어(`TRY`·`CATCH`·`ELSE`·`COMMIT` 등)는 이전처럼 먹는다 —
/// `BEGIN`을 따로 보내면 `observe_begin`이 이어진 블록을 제어 흐름으로 보아 접히던 동적 SQL이 미추출이 되고,
/// `COMMIT` 같은 머리는 따로 보내면 조각 끝까지를 한 문장으로 읽어 뒤 문장을 잃는다.
fn end_consumes_tail(tail: &str, state: &ExtractionState) -> bool {
    if state.dialect != constant_sql::TextDialect::MsSql || !starts_with_tsql_statement_head(tail) {
        return true;
    }
    let (word, _) = head_word(tail);
    word.eq_ignore_ascii_case("BEGIN") || word.eq_ignore_ascii_case("END")
}

/// T-SQL `OPEN { [GLOBAL] 커서 | @커서_변수 }` 문장이 끝난 뒤 다음 텍스트가 시작하는 위치(`OPEN` 뒤 텍스트
/// 기준)다.
///
/// T-SQL `OPEN`은 커서 참조 하나만 받는다(`skip_tsql_cursor_reference`). 이름 뒤를 다음 문장 머리로 찾지 않고
/// 이름에서 끝내는 것은, 그 사이 문장 머리가 아닌 문장(`RETURN (SELECT …)`)도 제 갈래로 읽기 위해서다.
/// `OPEN SYMMETRIC KEY …`·`OPEN MASTER KEY …`는 커서가 아니라 키를 여는
/// 문장이라 무시하는 문장처럼 다음 문장 머리에서 끝낸다(`tsql_statement_end`). 뒤에 `KEY`가 없으면
/// `master`·`symmetric`도 커서 이름이다(`OPEN master FETCH …`). T-SQL이 아니거나, 이름 뒤에
/// 아무것도 없거나, 이름 뒤가 FOR 절이면(`OPEN c FOR SELECT …`, PL/pgSQL·PL/SQL 꼴) `None`이다 — 그때는
/// 이전처럼 `strip_open`이 읽는다.
fn tsql_open_end(after_open: &str, state: &ExtractionState) -> Option<usize> {
    if state.dialect != constant_sql::TextDialect::MsSql {
        return None;
    }
    let head = skip_ws_comments(after_open);
    let opens_key = ["SYMMETRIC", "MASTER"].iter().any(|word| {
        starts_with_keyword(head, word)
            && starts_with_keyword(skip_ws_comments(&head[word.len()..]), "KEY")
    });
    if opens_key {
        return tsql_statement_end(after_open, state);
    }
    let end = skip_tsql_cursor_reference(after_open)?;
    let tail = skip_ws_comments(&after_open[end..]);
    (!tail.is_empty() && !starts_with_keyword(tail, "FOR")).then(|| after_open.len() - tail.len())
}

/// 앞 공백·주석 뒤의 T-SQL 커서 참조 `{ [GLOBAL] 커서 | @커서_변수 }`가 끝나는 위치. 이름이 없으면 `None`이다.
///
/// `GLOBAL`은 뒤에 이름이 오면 범위 한정자다. 다만 그 이름이 문장 머리 단어면 둘을 가른다 — 그 단어 뒤가 끝이거나
/// `INTO`이거나 또 다른 문장 머리면 그 단어가 커서 이름이고(`OPEN GLOBAL print UPDATE …`), 아니면 그 단어는 다음
/// 문장이고 `global`이 커서 이름이다(`OPEN global PRINT 'x'`, `OPEN global FETCH NEXT FROM global …`). 뒤가 `FOR`·
/// `INTO`면 `global`이 이름이다.
fn skip_tsql_cursor_reference(text: &str) -> Option<usize> {
    let end = skip_tsql_name(text)?;
    if !starts_with_keyword(skip_ws_comments(text), "GLOBAL") {
        return Some(end);
    }
    let rest = &text[end..];
    let next = skip_ws_comments(rest);
    let Some(name_end) = skip_tsql_name(rest) else {
        return Some(end);
    };
    if starts_with_keyword(next, "FOR") || starts_with_keyword(next, "INTO") {
        return Some(end);
    }
    if starts_with_tsql_statement_head(next) {
        let after = skip_ws_comments(&rest[name_end..]);
        let ends_reference = after.is_empty()
            || starts_with_keyword(after, "INTO")
            || starts_with_tsql_statement_head(after);
        if !ends_reference {
            return Some(end);
        }
    }
    Some(end + name_end)
}

/// T-SQL 무시하는 문장 가운데 커서를 피연산자로 받는 문장에서 커서 참조가 끝나는 위치(`word` 뒤 텍스트 기준)다.
///
/// `FETCH [NEXT|PRIOR|FIRST|LAST|ABSOLUTE n|RELATIVE n] [FROM] 커서`·`CLOSE 커서`·`DEALLOCATE 커서`의 커서 참조는
/// 다음 문장 머리가 아니다 — `THROW`는 T-SQL 예약어가 아니어서 커서 이름이 될 수 있고, 그 이름에서 절을 끊으면
/// `FETCH NEXT FROM throw INTO @s`의 `INTO @s`를 보지 못해 뒤 `EXEC(@s)`를 옛 값으로 접었다. `CLOSE fetch UPDATE …`
/// 처럼 이름이 다른 끊기 단어일 때도 그 단어의 갈래가 뒤 문장을 삼키지 않는다. 레이블(`GOTO throw`)은 그 단어의
/// 갈래가 다음 문장 머리에서 끝나 결과가 같아 건너뛰지 않는다. T-SQL이 아니거나 그 밖의 문장이면 0이다.
fn tsql_named_operand_end(word: &str, after_word: &str, state: &ExtractionState) -> usize {
    if state.dialect != constant_sql::TextDialect::MsSql {
        return 0;
    }
    match word.to_ascii_uppercase().as_str() {
        "FETCH" => tsql_fetch_cursor_end(after_word),
        "CLOSE" | "DEALLOCATE" => skip_tsql_cursor_reference(after_word).unwrap_or(0),
        _ => 0,
    }
}

/// `FETCH` 뒤 텍스트에서 방향(`NEXT`·`PRIOR`·`FIRST`·`LAST`·`ABSOLUTE n`·`RELATIVE n`)과 `FROM`을 건너뛴 커서
/// 참조가 끝나는 위치다. 커서 참조를 찾지 못하면 그 앞까지다.
fn tsql_fetch_cursor_end(after_fetch: &str) -> usize {
    let mut at = 0;
    let offset_of = |text: &str| after_fetch.len() - skip_ws_comments(text).len();
    let head = skip_ws_comments(after_fetch);
    if let Some(word) = ["NEXT", "PRIOR", "FIRST", "LAST"]
        .into_iter()
        .find(|word| starts_with_keyword(head, word))
    {
        at = offset_of(after_fetch) + word.len();
    } else if let Some(word) = ["ABSOLUTE", "RELATIVE"]
        .into_iter()
        .find(|word| starts_with_keyword(head, word))
    {
        at = offset_of(after_fetch) + word.len();
        let amount = skip_ws_comments(&after_fetch[at..]);
        let sign = usize::from(amount.starts_with(['-', '+']));
        let amount_at = offset_of(&after_fetch[at..]) + sign;
        at = amount_at + skip_tsql_name(&after_fetch[amount_at..]).unwrap_or(0);
    }
    if starts_with_keyword(skip_ws_comments(&after_fetch[at..]), "FROM") {
        at = offset_of(&after_fetch[at..]) + "FROM".len();
    }
    at + skip_tsql_cursor_reference(&after_fetch[at..]).unwrap_or(0)
}

/// T-SQL `UPDATE … SET` 목록에서 값을 받는 변수(`@v = col`, `@v = col = expr`)의 추적 값을 버린다.
///
/// 이전에는 `UPDATE customers SET @s = name WHERE id = 1; EXEC(@s);`의 `@s`가 선언 때 값(`UPDATE audit …`)을
/// 유지해, 실행되지 않는 문장이 거짓 `writes audit`가 됐다(세미콜론 판 포함 main부터). `SET` 목록은 최상위
/// `FROM`·`WHERE`·`OUTPUT`·`OPTION`이나 다음 문장 경계(`END`, T-SQL 끊기 머리) 앞까지다. 끊기 머리 가운데 `THROW`·
/// `CALL`에서는 멈추지 않는다 — T-SQL 예약어가 아니라 컬럼 이름으로 오고(`SET throw = 1, @s = name`), 거기서 멈추면
/// 뒤 `@s`를 버리지 못했다. `THROW` 문장은 앞 문장이 `;`로 끝나야 해서 이 목록 뒤에 붙지 않고, `CALL`은 T-SQL 문장이
/// 아니다. 목록 안의 비교식(`CASE WHEN @x = 1 …`)도 대입처럼 보아 그 변수를
/// 버릴 수 있다 — 참인 접기를 잃을 뿐 거짓 간선은 만들지 않는다.
fn invalidate_update_set_variables(stmt: &str, state: &mut ExtractionState) {
    let Some(set) = find_top_level(stmt, "SET", true) else {
        return;
    };
    let list = &stmt[set + "SET".len()..];
    // 세미콜론 없는 조각에서 문장 텍스트는 조각 끝까지라, 목록 끝 단어를 하나씩 끝까지 찾으면 `UPDATE`마다
    // 조각 길이만큼 읽는다. 한 번 훑어 목록을 끝내는 절이나 다음 문장 경계에서 멈춘다.
    let end = find_top_level_word(list, |upper, after| match upper {
        "FROM" | "WHERE" | "OUTPUT" | "OPTION" | "END" => true,
        "WITH" => opens_cte(after),
        "THROW" | "CALL" => false,
        word => TSQL_STATEMENT_HEADS.contains(&word),
    })
    .unwrap_or(list.len());
    invalidate_assigned_names(&list[..end], state);
}

/// 앞 공백·주석 뒤의 T-SQL 이름 하나(`이름`·`@변수`·`[인용]`·`"인용"`)가 끝나는 위치. 이름이 없으면 `None`이다.
///
/// 인용 없는 이름에는 ASCII 밖 글자도 든다 — T-SQL 식별자는 유니코드 글자를 받는다.
fn skip_tsql_name(text: &str) -> Option<usize> {
    let start = text.len() - skip_ws_comments(text).len();
    let bytes = text.as_bytes();
    let end = match bytes.get(start) {
        Some(b'[' | b'"') => skip_quoted_ident(text, start),
        Some(_) => {
            let mut end = start + usize::from(bytes[start] == b'@');
            while bytes
                .get(end)
                .is_some_and(|&byte| is_ident_char(byte) || byte >= 0x80)
            {
                end += 1;
            }
            end
        }
        None => start,
    };
    (end > start && &text[start..end] != "@").then_some(end)
}

/// T-SQL 몸체에서 무시하는 절차형 문장(`PRINT`·`RAISERROR`·`THROW`·`WAITFOR`·`GOTO`·`BREAK` 등)의 절이나
/// `EXEC` 인자 뒤에서 다음 문장이 시작하는 위치다. T-SQL이 아니거나 다음 문장이 없으면 `None`이다.
///
/// 세미콜론을 생략할 수 있는 방언은 T-SQL뿐이다. 다른 방언에서는 그 문장의 절이 조각 끝까지이고,
/// 이 스캐너가 모르는 인용 규칙(MySQL `\'` 이스케이프·`#` 주석)이 있어 문자열 속 단어를 문장 머리로
/// 오인할 수 있으므로 끊지 않는다.
fn tsql_statement_end(text: &str, state: &ExtractionState) -> Option<usize> {
    (state.dialect == constant_sql::TextDialect::MsSql)
        .then(|| next_statement_start(text))
        .flatten()
}

/// T-SQL 문장 절 뒤에서 다음 문장이 시작하는 위치다. 없으면 `None`이다.
///
/// 인용·주석·괄호 안과 `CASE … END` 안은 보지 않고, 최상위 단어 가운데 간선을 낼 수 있는 문장 머리
/// (`SELECT`·`INSERT`·`UPDATE`·`DELETE`·`MERGE`·`TRUNCATE`·`EXEC`·`EXECUTE`·`CALL`·`SET`)와 블록·제어 머리
/// (`BEGIN`·`END`·`IF`·`WHILE`·`DECLARE`), CTE를 여는 `WITH 이름 [(컬럼…)] AS (`, 변수에 값을 넣는
/// `RECEIVE`(`opens_tsql_receive`)에서 끊는다(`is_tsql_statement_cut`).
/// `RAISERROR … WITH NOWAIT`의 `WITH`는 CTE 꼴이 아니라 끊지 않는다(T-SQL의 무시하는 문장 절에는
/// `SET` 단어가 없다 — `WITH SETERROR`는 한 단어다). `@`·`.`·`:`나 ASCII 밖 글자 바로 뒤의 단어는
/// 변수·한정 이름의 일부다.
fn next_statement_start(text: &str) -> Option<usize> {
    find_top_level_word(text, is_tsql_statement_cut)
}

/// 최상위 단어(`upper`, 대문자)와 그 뒤 텍스트(`after`)가 T-SQL 문장 절을 끊는 다음 문장 머리인가
/// (`next_statement_start`·`starts_with_tsql_statement_head`가 같은 규칙을 쓴다).
///
/// `RECEIVE`는 예약어가 아니어서 다른 끊기 머리(`TSQL_STATEMENT_HEADS`)에 없지만, `FETCH … INTO`처럼 변수에 값을
/// 넣는 문장이다. 끊지 않으면 세미콜론 없이 이어진 `DECLARE @m int RECEIVE TOP (1) @s = message_body FROM q
/// EXEC(@s)`·`SET @m = 1 RECEIVE …`·`EXEC p RECEIVE …`에서 그 대입이 앞 문장의 텍스트에 묻혀, 뒤 `EXEC(@s)`를
/// 선언 때 값으로 접는 거짓 쓰기 간선이 됐다. 끊으면 추출기의 `RECEIVE` 갈래가 대입한 변수를 버리고 미추출로 센다.
fn is_tsql_statement_cut(upper: &str, after: &str) -> bool {
    match upper {
        "END" => true,
        "WITH" => opens_cte(after),
        "RECEIVE" => opens_tsql_receive(after),
        head => TSQL_STATEMENT_HEADS.contains(&head),
    }
}

/// `RECEIVE` 뒤 텍스트(`after`)가 Service Broker `RECEIVE` 문장의 열 목록(`TOP (n)`·`*`·`@변수 = …`)으로 이어지는가.
///
/// `RECEIVE`는 T-SQL 예약어가 아니라 컬럼·커서·레이블 이름으로도 온다(`UPDATE customers SET receive = 1`,
/// `GOTO receive`). 그 이름 뒤에는 `TOP`·`@`가 오지 않는다. 곱셈 `receive * 2`는 문장으로 오인한다. 문장을 끊는
/// 자리(`SET`·`DECLARE`·`EXEC`·무시하는 문장의 절, 조각 머리)에는 유효한 T-SQL이 컬럼을 그렇게 쓸 수 없지만,
/// `tsql_swallows_statement`가 보는 문장 텍스트에는 올 수 있다 — `UPDATE orders SET amount = receive * 2; EXEC(@s);`는
/// 묻힌 문장으로 보아 평가를 꺼 참 접기를 잃는다(세어짐, main부터). 오인은 늘 대입 변수를 버리거나 평가를 끄고
/// 미추출로 세는 보수 쪽이다.
fn opens_tsql_receive(after: &str) -> bool {
    let next = skip_ws_comments(after);
    starts_with_keyword(next, "TOP") || next.starts_with(['*', '@'])
}

/// 인용·주석·괄호와 `CASE … END` 밖의 최상위 단어 가운데 `is_cut(대문자 단어, 그 뒤 텍스트)`가 참인 첫 단어의
/// 위치다. `@`·`.`·`:`나 ASCII 밖 글자 바로 뒤의 단어는 이름의 일부라 보지 않는다. `CASE` 안의 `END`는
/// `CASE`를 닫을 뿐 `is_cut`에 묻지 않는다.
fn find_top_level_word(text: &str, is_cut: impl Fn(&str, &str) -> bool) -> Option<usize> {
    let quotes = QuoteScanner::new(text);
    let bytes = text.as_bytes();
    let (mut i, mut parens, mut cases) = (0usize, 0usize, 0usize);
    while i < bytes.len() {
        if let Some(end) = quotes.end(i) {
            i = end;
            continue;
        }
        let byte = bytes[i];
        if !is_ident_char(byte) {
            match byte {
                b'(' => parens += 1,
                b')' => parens = parens.saturating_sub(1),
                _ => {}
            }
            i += 1;
            continue;
        }
        let (word, len) = head_word(&text[i..]);
        let part_of_name = i > 0 && matches!(bytes[i - 1], b'@' | b'.' | b':' | 0x80..=0xff);
        if parens == 0 && !part_of_name {
            let upper = word.to_ascii_uppercase();
            match upper.as_str() {
                "CASE" => cases += 1,
                "END" if cases > 0 => cases -= 1,
                word if cases == 0 && is_cut(word, &text[i + len..]) => return Some(i),
                _ => {}
            }
        }
        // 빈 단어를 읽어도 한 바이트는 나아간다.
        i += len.max(1);
    }
    None
}

/// T-SQL 문장 절을 끊는 다음 문장 머리(`next_statement_start`). 최상위 `END`와 CTE를 여는 `WITH`도 끊는다.
///
/// 간선을 낼 수 있는 문장과 블록·제어 머리에 더해, 추출기가 따로 읽는 T-SQL 문장(`FETCH`·`PRINT`·`RAISERROR`·
/// `THROW`·`CLOSE`·`DEALLOCATE`·`OPEN`·`WAITFOR`·`GOTO`)에서도 끊는다. 그러지 않으면 세미콜론 없이 이어진
/// `PRINT 'x' FETCH NEXT FROM c INTO @s EXEC(@s)`의 `FETCH`가 `PRINT` 절에 묻혀 `@s`의 옛 값을 버리지 못한다.
/// `THROW` 말고는 T-SQL 예약어라 다른 문장 절의 최상위에 이름으로 오지 않는다. 커서·레이블 이름 자리는
/// `tsql_named_operand_end`·`skip_tsql_cursor_reference`·`tsql_declaration_end`가 건너뛴다. `SELECT … OFFSET … FETCH NEXT …`의
/// `FETCH`는 `SELECT` 문장 안이라 이 끊기의 대상이 아니다(문장 머리 갈래는 조각 끝까지를 한 문장으로 읽는다).
const TSQL_STATEMENT_HEADS: [&str; 23] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "TRUNCATE",
    "EXEC",
    "EXECUTE",
    "CALL",
    "SET",
    "BEGIN",
    "IF",
    "WHILE",
    "DECLARE",
    "FETCH",
    "PRINT",
    "RAISERROR",
    "THROW",
    "CLOSE",
    "DEALLOCATE",
    "OPEN",
    "WAITFOR",
    "GOTO",
];

/// `text`의 첫 단어가 `next_statement_start`가 끊는 문장 머리인가(`next_statement_start(text) == Some(0)`).
///
/// 첫 단어만 본다 — 머리가 아니어도 뒤를 끝까지 훑지 않으므로, 세미콜론 없는 긴 조각에서 `END`마다 불러도
/// 조각 길이에 비례하는 일을 하지 않는다.
fn starts_with_tsql_statement_head(text: &str) -> bool {
    let (word, len) = head_word(text);
    is_tsql_statement_cut(&word.to_ascii_uppercase(), &text[len..])
}

/// `WITH` 뒤가 CTE 정의(`이름 [(컬럼…)] AS (`)로 이어지는가.
fn opens_cte(after_with: &str) -> bool {
    let rest = skip_ws_comments(after_with);
    let name_len = match rest.as_bytes().first() {
        Some(b'[' | b'"') => skip_quoted_ident(rest, 0),
        _ => head_word(rest).1,
    };
    if name_len == 0 {
        return false;
    }
    let mut rest = skip_ws_comments(&rest[name_len..]);
    if rest.starts_with('(') {
        let Some(close) = rest.find(')') else {
            return false;
        };
        rest = skip_ws_comments(&rest[close + 1..]);
    }
    starts_with_keyword(rest, "AS") && skip_ws_comments(&rest[2..]).starts_with('(')
}

/// 건너뛴 절에서 `=` 왼쪽에 오는 이름의 추적 값을 버린다 — 괄호 안도 본다.
///
/// `GET DIAGNOSTICS @n = ROW_COUNT`·`WAITFOR (RECEIVE TOP(1) @s = message_body FROM q)`처럼 무시하는
/// 문장도 변수에 값을 넣는다. 그 대입은 추적하지 않으므로, 버리지 않으면 뒤 `EXEC(@s)`를 옛 값으로
/// 접어 실행되지 않는 문장이 쓰기 간선이 된다. 왼쪽 이름은 공백·주석을 건너뛰고 찾는다
/// (`@s /*x*/ = …`). 비교 연산(`<=`·`>=`·`!=`·`==`)은 건너뛴다. 왼쪽이 이름이 아니면(리터럴·괄호 등)
/// 어느 변수인지 모르므로 추적 값을 모두 버린다. 비교식의 `=`(`CASE WHEN @s = N'' …`)도 대입으로
/// 보므로 참인 접기를 버릴 수 있다 — 그러면 동적 SQL이 미추출로 남아 몸체는 부분 분석이다.
fn invalidate_assigned_names(clause: &str, state: &mut ExtractionState) {
    let quotes = QuoteScanner::new(clause);
    let bytes = clause.as_bytes();
    // `=` 바로 앞(공백·주석 제외)의 이름, 그리고 이름이 아닌 바로 앞 바이트.
    let (mut name, mut operator): (Option<&str>, Option<u8>) = (None, None);
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(end) = quotes.end(i) {
            if !matches!(bytes[i], b'-' | b'/') {
                // 문자열·인용 식별자 — 그 뒤 `=`의 왼쪽은 변수 이름이 아니다.
                (name, operator) = (None, Some(bytes[i]));
            }
            i = end;
            continue;
        }
        let byte = bytes[i];
        // ASCII 밖 글자의 가운데 바이트에는 이름이 없다.
        let word = clause.get(i..).map_or(0, |rest| {
            let sigils = rest.len() - rest.trim_start_matches('@').len();
            sigils + identifiers::name_len(&rest[sigils..])
        });
        if byte.is_ascii_whitespace() {
            i += 1;
        } else if word > 0 {
            (name, operator) = (Some(&clause[i..i + word]), None);
            i += word;
        } else if byte == b'=' {
            let comparison = matches!(operator, Some(b'<' | b'>' | b'!' | b'='))
                || bytes.get(i + 1) == Some(&b'=');
            if !comparison {
                match name.filter(|name| !name.bytes().all(|b| b.is_ascii_digit())) {
                    Some(name) => state.invalidate_variable(name),
                    None => state.invalidate_all_variables(),
                }
            }
            (name, operator) = (None, Some(b'='));
            i += 1;
        } else {
            // PL/pgSQL `:=`의 `:`는 왼쪽 이름을 지우지 않는다.
            if byte != b':' {
                name = None;
            }
            operator = Some(byte);
            i += 1;
        }
    }
}

/// `;`로 끝나는 최상위 조각으로 나눈다 — 문자열·식별자 인용·주석·
/// dollar-quote·Oracle q-quote 안의 `;`는 문장 경계가 아니다.
fn split_top_level(s: &str) -> Vec<&str> {
    let quotes = QuoteScanner::new(s);
    let b = s.as_bytes();
    let n = b.len();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < n {
        if let Some(end) = quotes.end(i) {
            i = end;
            continue;
        }
        i = match b[i] {
            b';' => {
                parts.push(&s[start..i]);
                i += 1;
                start = i;
                i
            }
            _ => i + 1,
        };
    }
    if start < n {
        parts.push(&s[start..]);
    }
    parts
}

/// 인용·주석·괄호 안이 아닌 최상위에서 needle의 첫 위치를 찾는다.
/// word_boundary가 true면 식별자 문자와 붙은 위치는 건너뛴다.
fn find_top_level(s: &str, needle: &str, word_boundary: bool) -> Option<usize> {
    find_first_top_level(s, &[needle], word_boundary).map(|(position, _)| position)
}

/// `find_top_level`과 같되 needle 여럿 가운데 가장 먼저 나오는 것의 위치와 그 needle을 돌려준다(같은 자리면
/// 앞 needle).
///
/// needle마다 `find_top_level`을 부르면 없는 needle이 매번 텍스트 끝까지 훑는다. 세미콜론 없는 T-SQL 조각은
/// 끝까지 한 조각이라, `IF … BEGIN`마다 T-SQL에 없는 `THEN`을 조각 끝까지 찾으면 일이 조각 길이 × `IF` 수로
/// 커진다. 한 번 훑어 첫 일치에서 멈추면 그 `IF`의 조건 길이만큼만 읽는다.
fn find_first_top_level<'n>(
    s: &str,
    needles: &[&'n str],
    word_boundary: bool,
) -> Option<(usize, &'n str)> {
    let quotes = QuoteScanner::new(s);
    let b = s.as_bytes();
    let n = b.len();
    let mut depth = 0i32;
    let mut i = 0usize;
    let mut quoted = 0;
    while i < n {
        if let Some(end) = quotes.end(i) {
            (i, quoted) = (end, end);
            continue;
        }
        i = match b[i] {
            // 인용 이름이 아닌 `[`는 배열 첨자나 생성자를 연다.
            b'(' | b'[' => {
                depth += 1;
                i + 1
            }
            b')' | b']' => {
                depth = (depth - 1).max(0);
                i + 1
            }
            _ => {
                let hit = needles.iter().find(|needle| {
                    depth == 0
                        && i + needle.len() <= n
                        && b[i..i + needle.len()].eq_ignore_ascii_case(needle.as_bytes())
                        && (!word_boundary || self::word_boundary(s, i, needle.len(), quoted))
                });
                if let Some(needle) = hit {
                    return Some((i, needle));
                }
                i + 1
            }
        };
    }
    None
}

/// 한 문자열을 훑는 동안 인용·주석 경계를 찾는다.
///
/// 문장 분할과 키워드 탐색이 같은 인용 규칙을 써야 경계 해석이 어긋나지 않는다.
/// 닫히지 않은 `$tag$`·`q'x` 여는 표식은 닫는 표식을 문자열 끝까지 찾고, 없으면
/// 호출자가 1바이트만 전진한다. 서로 다른 닫히지 않은 표식이 n개면 스캔 한 번이
/// O(n × 길이)가 되므로, 처음 실패한 검색 뒤에 표식마다 마지막 등장 위치를 한 번 모아
/// 두고 그 위치가 찾을 범위보다 앞이면 찾지 않는다. 찾는 결과는 그대로다.
struct QuoteScanner<'a> {
    text: &'a str,
    /// `[이름]`이 인용인가.
    brackets: bool,
    /// 다음 `$`까지의 `$…$` 조각마다 마지막으로 시작한 위치. dollar-quote의 닫는
    /// 태그는 이 꼴로만 나타난다.
    dollar_tags: OnceCell<HashMap<&'a str, usize>>,
    /// 마지막으로 돌려준 인용의 끝. 바로 뒤의 `$`는 앞에 `$`가 있어도 새 인용을 연다(`$$a$$$$b$$`).
    last_end: Cell<usize>,
    /// 문자마다 `문자'`가 마지막으로 시작한 위치. q-quote의 닫는 표식이 이 꼴이다.
    q_closers: OnceCell<HashMap<char, usize>>,
}

impl<'a> QuoteScanner<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            brackets: identifiers::Spelling::current().brackets,
            dollar_tags: OnceCell::new(),
            last_end: Cell::new(0),
            q_closers: OnceCell::new(),
        }
    }

    /// i에서 시작하는 인용·주석의 끝 다음 위치. 인용·주석이 아니면 None이다.
    fn end(&self, i: usize) -> Option<usize> {
        let (s, bytes) = (self.text, self.text.as_bytes());
        let end = match bytes[i] {
            b'\'' => Some(skip_string(s, i)),
            b'"' | b'`' => Some(skip_quoted_ident(s, i)),
            b'[' if self.brackets => Some(skip_quoted_ident(s, i)),
            b'-' if bytes.get(i + 1) == Some(&b'-') => Some(skip_line_comment(s, i)),
            b'/' if bytes.get(i + 1) == Some(&b'*') => Some(skip_block_comment(s, i)),
            b'$' if i == self.last_end.get() || dollar_opens(s, i) => self.dollar_quote_end(i),
            b'e' | b'E' if quote_prefix_opens(s, i) => Some(skip_escape_string(s, i + 1)),
            b'q' | b'Q' if quote_prefix_opens(s, i) => self.q_quote_end(i),
            _ => None,
        };
        if let Some(end) = end {
            self.last_end.set(end);
        }
        end
    }

    /// i의 `$tag$`가 여는 인용이면 닫는 태그 다음 위치. 위치표가 i 뒤에 같은 태그가
    /// 없다고 하면 찾지 않는다.
    fn dollar_quote_end(&self, i: usize) -> Option<usize> {
        let tag = dollar_tag(self.text, i)?;
        let after = i + tag.len();
        if known_absent(&self.dollar_tags, &tag, after) {
            return None;
        }
        let end = closing_delimiter_end(self.text, after, tag);
        if end.is_none() {
            self.dollar_tags
                .get_or_init(|| dollar_tag_positions(self.text));
        }
        end
    }

    /// i의 `q'x`가 여는 인용이면 닫는 `x'` 다음 위치. 위치표가 몸체 시작 뒤에 닫는
    /// 표식이 없다고 하면 찾지 않는다.
    fn q_quote_end(&self, i: usize) -> Option<usize> {
        let (close, start) = q_quote_delimiter(self.text, i)?;
        if known_absent(&self.q_closers, &close, start) {
            return None;
        }
        let end = closing_delimiter_end(self.text, start, &format!("{close}'"));
        if end.is_none() {
            self.q_closers.get_or_init(|| q_closer_positions(self.text));
        }
        end
    }
}

/// 마지막 등장 위치를 모아 뒀고 그 위치가 `from`보다 앞이면(또는 한 번도 없으면)
/// `from` 뒤에는 그 표식이 없다.
fn known_absent<K: std::hash::Hash + Eq>(
    positions: &OnceCell<HashMap<K, usize>>,
    key: &K,
    from: usize,
) -> bool {
    positions
        .get()
        .is_some_and(|positions| positions.get(key).is_none_or(|&last| last < from))
}

/// `from` 뒤 첫 `delimiter`의 끝 다음 위치.
fn closing_delimiter_end(s: &str, from: usize, delimiter: &str) -> Option<usize> {
    let found = s[from..].find(delimiter);
    #[cfg(test)]
    work::searched_bytes(found.map_or(s.len() - from, |offset| offset + delimiter.len()));
    found.map(|offset| from + offset + delimiter.len())
}

/// 연속한 `$` 두 개 사이 조각(`$…$`)마다 마지막으로 시작한 위치.
fn dollar_tag_positions(text: &str) -> HashMap<&str, usize> {
    let dollars: Vec<usize> = text
        .bytes()
        .enumerate()
        .filter_map(|(index, byte)| (byte == b'$').then_some(index))
        .collect();
    dollars
        .windows(2)
        .map(|pair| (&text[pair[0]..=pair[1]], pair[0]))
        .collect()
}

/// 작은따옴표 앞 문자마다 `문자'`가 마지막으로 시작한 위치.
fn q_closer_positions(text: &str) -> HashMap<char, usize> {
    text.char_indices()
        .filter(|&(_, character)| character == '\'')
        .filter_map(|(quote, _)| {
            let before = text[..quote].chars().next_back()?;
            Some((before, quote - before.len_utf8()))
        })
        .collect()
}

/// E-string·q-quote 접두 문자 — 식별자 중간의 `e'`·`q'`는 여는 인용이 아니다.
fn quote_prefix_opens(s: &str, i: usize) -> bool {
    let bytes = s.as_bytes();
    bytes.get(i + 1) == Some(&b'\'') && (i == 0 || !continues_name(bytes[i - 1]))
}

/// i의 여는 ' 다음에 오는 닫는 ' 다음 위치 — ''는 이스케이프다.
fn skip_string(s: &str, i: usize) -> usize {
    let b = s.as_bytes();
    let mut j = i + 1;
    while j < b.len() {
        if b[j] == b'\'' {
            if b.get(j + 1) == Some(&b'\'') {
                j += 2;
            } else {
                return j + 1;
            }
        } else {
            j += 1;
        }
    }
    b.len()
}

/// PG E-string의 역슬래시는 다음 문자를 이스케이프하므로 닫는 따옴표와 구분한다.
fn skip_escape_string(s: &str, i: usize) -> usize {
    let bytes = s.as_bytes();
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j = (j + 2).min(bytes.len()),
            b'\'' if bytes.get(j + 1) == Some(&b'\'') => j += 2,
            b'\'' => return j + 1,
            _ => j += 1,
        }
    }
    bytes.len()
}

/// 인용 식별자의 끝 다음 위치 — ""·``·]]는 이스케이프다.
fn skip_quoted_ident(s: &str, i: usize) -> usize {
    let b = s.as_bytes();
    let q = if b[i] == b'[' { b']' } else { b[i] };
    let mut j = i + 1;
    while j < b.len() {
        if b[j] == q {
            if b.get(j + 1) == Some(&q) {
                j += 2;
            } else {
                return j + 1;
            }
        } else {
            j += 1;
        }
    }
    b.len()
}

/// `--` 줄 주석의 끝 위치. 홀로 선 CR이 끝내는 방언의 텍스트는 `comments::flatten`이 LF로 바꿔 둔다.
fn skip_line_comment(s: &str, i: usize) -> usize {
    s[i..].find('\n').map_or(s.len(), |at| i + at + 1)
}

/// `/* */` 블록 주석의 끝 위치 — pg는 중첩을 허용해 깊이로 추적한다.
fn skip_block_comment(s: &str, i: usize) -> usize {
    let b = s.as_bytes();
    let mut j = i + 2;
    let mut depth = 1;
    while j < b.len() && depth > 0 {
        if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
            depth += 1;
            j += 2;
        } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    j
}

/// i의 `$`가 `$tag$` 여는 인용이면 닫는 태그 다음 위치 — 태그는 식별자
/// 규칙이라 `$1` 같은 위치 매개변수와 구분된다(숫자로 시작 못 함).
fn dollar_quote_end(s: &str, i: usize) -> Option<usize> {
    let tag = dollar_tag(s, i)?;
    closing_delimiter_end(s, i + tag.len(), tag)
}

/// i의 `$`가 인용을 열 수 있는 자리인가. 이름의 글자 바로 뒤에 온 `$`는 그 이름의 일부다(`from$alt$`).
fn dollar_opens(s: &str, i: usize) -> bool {
    let previous = i.checked_sub(1).map(|before| s.as_bytes()[before]);
    previous.is_none_or(|byte| byte == b'#' || !continues_name(byte))
}

/// i에서 시작하는 `$tag$` 여는 태그. 태그 안에는 `$`가 없으므로 다음 `$`까지다.
fn dollar_tag(s: &str, i: usize) -> Option<&str> {
    let b = s.as_bytes();
    let mut j = i + 1;
    if j < b.len() && (b[j].is_ascii_alphabetic() || b[j] == b'_' || b[j] >= 0x80) {
        while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] >= 0x80) {
            j += 1;
        }
    }
    (j < b.len() && b[j] == b'$').then(|| &s[i..=j])
}

/// Oracle `q'구분자...구분자'`의 끝 다음 위치 — 괄호 구분자는 대칭,
/// 나머지는 같은 문자가 닫는다.
fn q_quote_end(s: &str, i: usize) -> Option<usize> {
    let (close, start) = q_quote_delimiter(s, i)?;
    closing_delimiter_end(s, start, &format!("{close}'"))
}

/// q-quote의 닫는 구분 문자와 몸체 시작 위치.
fn q_quote_delimiter(s: &str, i: usize) -> Option<(char, usize)> {
    let open = s.get(i + 2..)?.chars().next()?;
    let close = match open {
        '[' => ']',
        '(' => ')',
        '{' => '}',
        '<' => '>',
        c if !c.is_whitespace() && c != '\'' => c,
        _ => return None,
    };
    Some((close, i + 2 + open.len_utf8()))
}

/// 공백과 주석(`--…`, `/*…*/`)을 건너뛴다 — 조각 선두·중간의 주석이
/// 문장 머리 판별을 가리지 않게 추출 루프에서 매 반복 적용한다.
///
/// 중첩 주석은 `comments::flatten`이 미리 폈으므로 첫 `*/`가 끝이다.
fn skip_ws_comments(mut s: &str) -> &str {
    loop {
        s = s.sql_trim_start();
        if s.starts_with("--") {
            s = &s[skip_line_comment(s, 0)..];
        } else if let Some(rest) = s.strip_prefix("/*") {
            match rest.find("*/") {
                Some(p) => s = &rest[p + 2..],
                None => return "",
            }
        } else {
            return s;
        }
    }
}

/// 조각 선두의 식별자 단어 — (단어, 바이트 길이). 선두가 식별자 문자가
/// 아니면 ("", 0)이다. ASCII 밖 글자에서 끊으면 이름의 앞부분이 다른 이름이나 키워드로 읽힌다.
fn head_word(s: &str) -> (&str, usize) {
    let length = identifiers::name_len(s);
    (&s[..length], length)
}

/// ASCII 식별자 문자인가. `head_word`와 같은 방언 규칙(`Spelling::continues`)을 쓴다 — 두 판정이 어긋나면 단어로
/// 본 글자에서 길이 0인 단어를 읽는다(PostgreSQL의 `#`은 연산자다).
fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || b.is_ascii() && identifiers::Spelling::current().continues(char::from(b))
}

/// `식별자[.식별자]*`의 바이트 길이.
fn dotted_name_len(s: &str) -> usize {
    let mut end = identifiers::name_len(s);
    while let Some(next) = s[end..].strip_prefix('.') {
        match identifiers::name_len(next) {
            0 => break,
            length => end += 1 + length,
        }
    }
    end
}

/// `IF/ELSIF/WHEN <cond> THEN`·`WHILE <cond> LOOP`의 조건식을 추출한다.
/// 조건 안의 EXISTS/IN 서브쿼리가 테이블을 읽을 수 있어 `(`가 있으면
/// SELECT로 싼다 — 없으면 스칼라 조건이라 간선이 생기지 않는다.
/// 종결자는 가장 먼저 오는 것을 쓴다 — T-SQL은 THEN/LOOP 대신 BEGIN이
/// 몸체를 여는 언어라 호출부에서 후보를 둘 다 넘긴다.
fn strip_condition<'a>(
    rest: &'a str,
    kwlen: usize,
    terms: &[&str],
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
) -> &'a str {
    let tail = &rest[kwlen..];
    // 조건 안 `CASE WHEN … THEN … END`의 THEN은 종결자가 아니다.
    match find_top_level_word(tail, |word, _| terms.contains(&word)) {
        Some(p) => {
            push_expression(&tail[..p], stmts);
            &tail[p + head_word(&tail[p..]).1..]
        }
        None => {
            *unextracted += 1;
            ""
        }
    }
}

/// T-SQL `EXEC <routine> <args>` — EXECUTE와 달리 기본이 routine 호출이다.
/// 문자열·변수·상수 연결식으로 확정되는 괄호 실행은 동적 SQL로 복구한다.
fn strip_exec_call(
    rest: &str,
    kwlen: usize,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) {
    let tail = skip_ws_comments(&rest[kwlen..]);
    if tail.starts_with('(')
        || tail.starts_with('\'')
        || tail.starts_with("N'")
        || tail.starts_with("n'")
        || tail.starts_with('@')
        || sql_string_literal(tail).is_some()
    {
        push_dynamic_sql(tail, false, stmts, unextracted, state);
        return;
    }
    let len = dotted_name_len(tail);
    if len > 0 && !tail[..len].starts_with('(') {
        invalidate_call_arguments(&tail[len..], state);
        stmts.push(format!("CALL {}()", &tail[..len]));
    } else {
        *unextracted += 1;
    }
}

/// `FOR <var> IN <질의|범위|커서|EXECUTE> LOOP`와 `FOREACH <var> IN ARRAY <식> LOOP`의 IN 뒤를 꺼낸다.
///
/// 질의는 `DELETE … RETURNING`까지 문장으로 살리고, EXECUTE는 문자열이 확정되면 복구한다. 범위의 양 끝과 `BY`,
/// 커서 인자는 식이라 함수 호출과 하위 질의를 담을 수 있다. 어느 모양도 아니면 미추출로 센다.
fn strip_for<'a>(
    rest: &'a str,
    kwlen: usize,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) -> &'a str {
    let tail = &rest[kwlen..];
    let Some(in_pos) = find_top_level(tail, "IN", true) else {
        *unextracted += 1;
        return "";
    };
    let after_in = &tail[in_pos + "IN".len()..];
    let Some(loop_pos) = find_top_level(after_in, "LOOP", true) else {
        *unextracted += 1;
        return "";
    };
    // 주석이 선두를 가리면 질의·`EXECUTE`·`ARRAY`를 커서 이름으로 잘못 읽는다.
    let inner = skip_ws_comments(&after_in[..loop_pos]).sql_trim_end();
    if starts_with_keyword(inner, "EXECUTE") {
        strip_execute(inner, "EXECUTE".len(), stmts, unextracted, state);
    } else if let Some(array) = starts_with_keyword(inner, "ARRAY")
        .then(|| &inner["ARRAY".len()..])
        .filter(|_| starts_with_keyword(rest, "FOREACH"))
    {
        push_expression(array, stmts);
    } else if is_cursor_query(inner) && !inner.starts_with('(') {
        stmts.push(inner.to_owned());
    } else if find_top_level(inner, "..", false).is_some() {
        strip_range(inner, stmts, unextracted);
    } else if inner.starts_with('(') {
        stmts.push(inner.to_owned());
    } else {
        strip_cursor_arguments(inner, stmts, unextracted);
    }
    &after_in[loop_pos + "LOOP".len()..]
}

/// 정수 범위 `[REVERSE] lo .. hi [BY step]`의 식을 꺼낸다. 비어 있는 자리는 읽지 못한 것이다.
fn strip_range(range: &str, stmts: &mut Vec<String>, unextracted: &mut usize) {
    let mut rest = range;
    if starts_with_keyword(rest, "REVERSE") {
        rest = &rest["REVERSE".len()..];
    }
    let step = find_top_level_word(rest, |word, _| word == "BY");
    let (mut bounds, step) = match step {
        Some(at) => (&rest[..at], Some(&rest[at + "BY".len()..])),
        None => (rest, None),
    };
    let mut expressions = Vec::new();
    while let Some(at) = find_top_level(bounds, "..", false) {
        expressions.push(&bounds[..at]);
        bounds = &bounds[at + "..".len()..];
    }
    expressions.push(bounds);
    expressions.extend(step);
    for expression in expressions {
        if skip_ws_comments(expression).is_empty() {
            *unextracted += 1;
        }
        push_expression(expression, stmts);
    }
}

/// 커서 이름 뒤 인자 목록(`c(1, p => f(2))`)의 식을 꺼낸다. 이름과 인자 말고 다른 것이 있으면 미추출로 센다.
fn strip_cursor_arguments(cursor: &str, stmts: &mut Vec<String>, unextracted: &mut usize) {
    let after = skip_ws_comments(cursor).trim_start_matches([':', '@']);
    let Some((_, after)) = identifiers::split_name(after, identifiers::Folding::Preserve) else {
        *unextracted += 1;
        return;
    };
    let after = skip_ws_comments(after);
    if after.is_empty() {
        return;
    }
    let end = after
        .starts_with('(')
        .then(|| find_parameter_list_end(after))
        .flatten()
        .filter(|end| skip_ws_comments(&after[*end..]).is_empty());
    let Some(end) = end else {
        *unextracted += 1;
        return;
    };
    for argument in split_top_level_commas(&after[1..end - 1]) {
        push_expression(actual_argument(argument), stmts);
    }
}

/// 식 하나에 의존이 있을 수 있으면 `SELECT`로 싸서 꺼낸다.
fn push_expression(expression: &str, stmts: &mut Vec<String>) {
    let expression = expression.sql_trim();
    if may_depend(expression) {
        stmts.push(format!("SELECT {expression}"));
    }
}

/// PL/pgSQL `RAISE [수준] '형식' [, 식 …] [USING 항목 = 식 …]`의 식을 꺼낸다.
///
/// 형식 인자와 `USING`의 값은 메시지를 만들 때 실행된다. `RAISE SQLSTATE '…'`·`RAISE 조건이름`에는 인자가 없다.
fn strip_raise(clause: &str, stmts: &mut Vec<String>, unextracted: &mut usize) {
    let using = find_top_level_word(clause, |word, _| word == "USING");
    for argument in split_top_level_commas(&clause[..using.unwrap_or(clause.len())])
        .into_iter()
        .skip(1)
    {
        push_expression(argument, stmts);
    }
    let Some(using) = using else {
        return;
    };
    for option in split_top_level_commas(&clause[using + "USING".len()..]) {
        let option = skip_ws_comments(option);
        let (_, length) = head_word(option);
        let sign = skip_ws_comments(&option[length..]);
        match sign.strip_prefix(":=").or_else(|| sign.strip_prefix('=')) {
            Some(value) if length > 0 => push_expression(value, stmts),
            _ => *unextracted += 1,
        }
    }
}

/// PL/pgSQL `FETCH|MOVE [ABSOLUTE|RELATIVE|FORWARD|BACKWARD] <식> FROM|IN c`의 행 수 식을 꺼낸다.
///
/// 방향 단어 없이 식만 적어도 행 수다(`MOVE (f(1)) FROM c`). `FROM`·`IN`이 없으면 커서 이름뿐이어야 하므로,
/// 의존이 있을 수 있는 텍스트가 남으면 미추출로 센다.
fn strip_cursor_direction(clause: &str, stmts: &mut Vec<String>, unextracted: &mut usize) {
    let Some(end) = find_top_level_word(clause, |word, _| matches!(word, "FROM" | "IN")) else {
        let cursor = find_top_level(clause, "INTO", true).map_or(clause, |into| &clause[..into]);
        *unextracted += usize::from(may_depend(cursor));
        return;
    };
    let direction = skip_ws_comments(&clause[..end]);
    let (word, length) = head_word(direction);
    let counted = ["ABSOLUTE", "RELATIVE", "FORWARD", "BACKWARD"];
    let count = if counted.iter().any(|known| word.eq_ignore_ascii_case(known)) {
        &direction[length..]
    } else {
        direction
    };
    push_expression(count, stmts);
}

/// `CASE <피연산자> WHEN` — 피연산자의 식을 꺼내고 첫 WHEN부터 다시 처리한다.
fn strip_case_operand<'a>(
    rest: &'a str,
    kwlen: usize,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
) -> &'a str {
    let tail = &rest[kwlen..];
    // 피연산자가 `CASE` 식이면 그 안의 WHEN은 이 문장의 갈래가 아니다.
    match find_top_level_word(tail, |word, _| word == "WHEN") {
        Some(p) => {
            push_expression(&tail[..p], stmts);
            &tail[p..]
        }
        None => {
            *unextracted += 1;
            ""
        }
    }
}

/// `RETURN QUERY <q>`·`RETURN NEXT <e>`·`RETURN <e>` — QUERY 뒤 질의는
/// 그대로 살리고, 스칼라 식은 호출·서브쿼리(`(`)가 있을 때만 SELECT로 싼다.
fn strip_return<'a>(
    rest: &'a str,
    kwlen: usize,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) -> &'a str {
    let mut tail = skip_ws_comments(&rest[kwlen..]);
    if starts_with_keyword(tail, "QUERY") {
        tail = skip_ws_comments(&tail["QUERY".len()..]);
        if starts_with_keyword(tail, "EXECUTE") {
            strip_execute(tail, "EXECUTE".len(), stmts, unextracted, state);
        } else if !tail.is_empty() {
            stmts.push(tail.to_owned());
        }
        return "";
    }
    if starts_with_keyword(tail, "NEXT") {
        tail = skip_ws_comments(&tail["NEXT".len()..]);
    }
    if may_depend(tail) {
        stmts.push(format!("SELECT {tail}"));
    }
    ""
}

/// `OPEN <cursor> FOR <질의>` — FOR 뒤의 질의를 살린다. 선언한 커서를 여는 `OPEN c(식, …)`은 인자를 꺼낸다.
fn strip_open<'a>(
    rest: &'a str,
    kwlen: usize,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) -> &'a str {
    let tail = &rest[kwlen..];
    if let Some(p) = find_top_level(tail, "FOR", true) {
        let inner = skip_ws_comments(&tail[p + "FOR".len()..]).sql_trim_end();
        if starts_with_keyword(inner, "EXECUTE") {
            strip_execute(inner, "EXECUTE".len(), stmts, unextracted, state);
        } else if is_cursor_query(inner) {
            stmts.push(inner.to_owned());
        } else {
            // Oracle OPEN .. FOR는 EXECUTE 없이 문자열을 직접 받는다.
            push_dynamic_sql(inner, true, stmts, unextracted, state);
        }
    } else if may_depend(tail) {
        strip_cursor_arguments(tail, stmts, unextracted);
    }
    ""
}

/// `EXECUTE` 뒤의 제한된 상수 텍스트 식만 SQL로 복구한다. PostgreSQL
/// `format()`도 evaluator가 지원하는 형식과 알려진 인자일 때만 통과한다.
/// `EXECUTE FUNCTION/PROCEDURE f()`는 CALL로 재작성한다 — 인자는 이름
/// 해석에 필요 없어 버린다.
fn strip_execute(
    rest: &str,
    kwlen: usize,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) {
    let mut tail = skip_ws_comments(&rest[kwlen..]);
    if starts_with_keyword(tail, "IMMEDIATE") {
        tail = skip_ws_comments(&tail["IMMEDIATE".len()..]);
    }
    for kw in ["FUNCTION", "PROCEDURE"] {
        if starts_with_keyword(tail, kw) {
            let name = skip_ws_comments(&tail[kw.len()..]);
            let len = dotted_name_len(name);
            if len > 0 {
                invalidate_call_arguments(&name[len..], state);
                stmts.push(format!("CALL {}()", &name[..len]));
                return;
            }
        }
    }
    push_dynamic_sql(tail, true, stmts, unextracted, state);
}

/// 리터럴 한 개와 소비하지 않은 꼬리를 함께 돌려 연결식을 놓치지 않는다.
fn sql_string_literal(rest: &str) -> Option<(std::borrow::Cow<'_, str>, &str)> {
    if rest.starts_with('\'') {
        return Some((unquote_sql_string(rest)?, &rest[skip_string(rest, 0)..]));
    }
    if rest.starts_with("N'") || rest.starts_with("n'") {
        return Some((
            unquote_sql_string(&rest[1..])?,
            &rest[skip_string(rest, 1)..],
        ));
    }
    if rest.starts_with('$') {
        return Some((undollar_quote(rest)?, &rest[dollar_quote_end(rest, 0)?..]));
    }
    if rest.starts_with("q'") || rest.starts_with("Q'") {
        let end = q_quote_end(rest, 0)?;
        let delimiter_len = rest.get(2..)?.chars().next()?.len_utf8();
        let inner = rest.get(2 + delimiter_len..end - delimiter_len - 1)?;
        return Some((std::borrow::Cow::Borrowed(inner), &rest[end..]));
    }
    None
}

/// SQL 본문이 끝났는지 확인한 뒤에만 간선 후보로 넘긴다. AT 같은 원격 실행
/// 꼬리는 로컬 객체로 오귀속하지 않고 미추출로 남긴다.
fn push_dynamic_sql(
    tail: &str,
    allow_bindings: bool,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) {
    let tail = skip_ws_comments(tail);
    let Some((expression, remaining)) = split_dynamic_expression(tail) else {
        *unextracted += 1;
        return;
    };
    // 실행할 SQL은 출력 바인딩이 변수를 덮기 전 값으로 정해진다. 그 SQL을 접지 못해도 출력 대상의
    // 옛 값은 더 이상 맞지 않으므로 바인딩은 어느 경로에서나 읽는다.
    let evaluated = state.evaluate(expression);
    let bound = allow_bindings && dynamic_binding_head(remaining).is_some();
    match evaluated {
        Some(sql) if remaining.is_empty() || bound => stmts.push(sql),
        Some(_) => *unextracted += 1,
        None => {
            state.record_unfolded_dynamic_sql();
            *unextracted += 1;
        }
    }
    if bound {
        collect_dynamic_bindings(remaining, stmts, unextracted, state);
    }
}

/// 동적 SQL 식과 `INTO`·`USING` 바인딩 꼬리를 나눈다. 인용·괄호 안의
/// 키워드는 식의 데이터이므로 최상위 위치에서만 경계를 찾는다.
fn split_dynamic_expression(rest: &str) -> Option<(&str, &str)> {
    let boundary = ["RETURNING", "INTO", "USING", "BULK"]
        .iter()
        .filter_map(|keyword| find_top_level(rest, keyword, true))
        .min();
    let (expression, remaining) = match boundary {
        Some(position) => (&rest[..position], &rest[position..]),
        None => (rest, ""),
    };
    let expression = expression.sql_trim();
    (!expression.is_empty()).then_some((expression, remaining.sql_trim_start()))
}

/// INTO 대상·USING 인자는 SQL 문자열 밖의 식이다. 함수 호출이 있으면
/// 의존성이 생기므로 버리지 않고 별도 SELECT로 파싱한다.
fn dynamic_binding_head(mut rest: &str) -> Option<DynamicBinding<'_>> {
    if starts_with_keyword(rest, "RETURNING") {
        rest = skip_ws_comments(&rest["RETURNING".len()..]);
    }
    if starts_with_keyword(rest, "BULK") {
        rest = skip_ws_comments(&rest["BULK".len()..]);
        if !starts_with_keyword(rest, "COLLECT") {
            return None;
        }
        rest = skip_ws_comments(&rest["COLLECT".len()..]);
    }
    for keyword in ["INTO", "USING"] {
        if starts_with_keyword(rest, keyword) {
            let mut tail = skip_ws_comments(&rest[keyword.len()..]);
            if keyword == "INTO" && starts_with_keyword(tail, "STRICT") {
                tail = skip_ws_comments(&tail["STRICT".len()..]);
            }
            return Some(DynamicBinding {
                into: keyword == "INTO",
                expressions: tail,
            });
        }
    }
    None
}

/// 동적 SQL의 바인딩 절 하나.
struct DynamicBinding<'a> {
    /// 결과를 받는 `INTO`인가. 아니면 인자를 넘기는 `USING`이다.
    into: bool,
    /// 절 키워드 뒤의 텍스트. 다음 절까지 이어진다.
    expressions: &'a str,
}

/// 바인딩 절의 식을 SQL 파서로 넘기고, 실행이 덮어쓰는 변수의 추적 값을 버린다.
///
/// `EXECUTE … INTO v`와 `USING OUT v`는 `v`에 데이터베이스에서 온 값을 넣는다. 옛 리터럴을 남기면
/// 뒤 `EXECUTE v`가 실행되지 않는 문장의 쓰기 간선이 된다. 이름을 알 수 없는 대상(`rec.f`는 `rec`로
/// 읽는다)은 어느 변수인지 모르므로 추적 값을 모두 버린다.
fn collect_dynamic_bindings(
    mut rest: &str,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) {
    while !rest.is_empty() {
        let Some(DynamicBinding { into, expressions }) = dynamic_binding_head(rest) else {
            *unextracted += 1;
            state.invalidate_all_variables();
            return;
        };
        // 출력 대상은 절 머리와 같은 단어일 수 있어 이름부터 소비하고 그 뒤에서 다음 절을 찾는다.
        let names = match output_targets(expressions, state.dialect) {
            (_, Ok(rest)) if into => expressions.len() - rest.len(),
            _ => 0,
        };
        let end = ["INTO", "USING", "RETURNING", "BULK"]
            .iter()
            .filter_map(|keyword| find_top_level(&expressions[names..], keyword, true))
            .min()
            .map_or(expressions.len(), |at| names + at);
        let mut arguments = Vec::new();
        for argument in split_top_level_commas(&expressions[..end]) {
            let (mode, value) = split_call_mode(argument.sql_trim());
            if (into || mode.is_some_and(CallMode::writes))
                && state.invalidate_target(value) != TargetReading::Named
            {
                state.invalidate_all_variables();
            }
            arguments.push(value.sql_trim());
        }
        // 인자 끝의 줄 주석이 다음 인자를 삼키지 않게 줄을 바꿔 잇는다.
        stmts.push(format!("SELECT {}", arguments.join("\n, ")));
        rest = skip_ws_comments(&expressions[end..]);
    }
}

/// `EXIT/CONTINUE WHEN <cond>`·`ASSERT <cond>`의 꼬리 조건 — `(`가
/// 있으면 서브쿼리·호출이 있을 수 있어 SELECT로 싼다.
fn strip_tail_condition(rest: &str, kwlen: usize, stmts: &mut Vec<String>) {
    let tail = &rest[kwlen..];
    let cond = match find_top_level_word(tail, |word, _| word == "WHEN") {
        Some(p) => &tail[p + "WHEN".len()..],
        None => tail,
    };
    push_expression(cond, stmts);
}

/// 몸체를 꺼내 따라 내려갈 중첩 DO 블록의 최대 깊이.
///
/// 실제 몸체의 DO 중첩은 한두 단계다. 상한이 없으면 태그를 바꿔 가며 중첩한 몸체
/// 하나로 추출 재귀가 스택을 넘고, 단계마다 남은 몸체를 복사해 메모리가 GB 단위가 됐다.
const MAX_DO_NESTING: usize = 32;

/// `DO $$..$$`·`DO '..'` 중첩 익명 블록 — 몸체를 꺼내 재귀 추출한다.
/// 깊이 상한을 넘거나 몸체를 꺼내지 못한 블록은 미추출로 센다.
fn strip_do<'a>(
    rest: &'a str,
    kwlen: usize,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) -> &'a str {
    let inner = (state.do_depth < MAX_DO_NESTING)
        .then(|| do_block_body(&rest[kwlen..]))
        .flatten();
    let Some(body) = inner else {
        *unextracted += 1;
        return "";
    };
    let (body, unclosed) = comments::flatten(&body, comments::Lexis::POSTGRES);
    state.do_depth += 1;
    let (mut nested, nested_unextracted) = extract_procedural_statements(&body, state, false);
    state.do_depth -= 1;
    stmts.append(&mut nested);
    *unextracted += nested_unextracted + usize::from(unclosed);
    ""
}

/// DO 뒤 인용 몸체. dollar-quote는 원문을 빌려 단계마다 남은 몸체를 복사하지 않는다.
fn do_block_body(tail: &str) -> Option<std::borrow::Cow<'_, str>> {
    let tail = skip_ws_comments(tail);
    if tail.starts_with('$') {
        undollar_quote(tail)
    } else if tail.starts_with('\'') {
        unquote_sql_string(tail)
    } else {
        None
    }
}

/// `PROCEDURE p(a int)`·`FUNCTION f RETURN t IS`·`PACKAGE BODY x IS` 같은
/// 정의 헤더를 IS/AS까지 건너뛴다 — 인자 목록은 괄호 안이라 최상위
/// 키워드 검색이 건너뛴다. 헤더 뒤는 선언부다(T-SQL은 문장 목록 — `has_no_declaration_section`).
fn strip_routine_header<'a>(
    rest: &'a str,
    kwlen: usize,
    unextracted: &mut usize,
    state: &ExtractionState,
) -> &'a str {
    let tail = &rest[kwlen..];
    let body_as = if state.dialect == constant_sql::TextDialect::MsSql {
        tsql_routine_body_as(tail)
    } else {
        find_top_level(tail, "AS", true)
    };
    let pos = find_top_level(tail, "IS", true)
        .into_iter()
        .chain(body_as)
        .min();
    match pos {
        Some(p) => &tail[p + 2..],
        None => {
            *unextracted += 1;
            ""
        }
    }
}

/// T-SQL 정의문 머리 뒤 몸체를 여는 `AS`의 위치(`PROCEDURE` 등 뒤 텍스트 기준)다.
///
/// 머리의 `WITH` 옵션에는 `EXECUTE AS { CALLER | SELF | OWNER | '사용자' }`가 올 수 있다(다른 옵션 `ENCRYPTION`·
/// `RECOMPILE`·`SCHEMABINDING`·`NATIVE_COMPILATION`·`RETURNS NULL ON NULL INPUT`에는 `AS`가 없다). 그 `AS`에서 머리를
/// 끝내면 `CREATE PROCEDURE p WITH EXECUTE AS OWNER AS BEGIN UPDATE orders …; …`의 `OWNER AS BEGIN UPDATE orders …`를
/// 몸체 첫 조각으로 읽어, 그 `UPDATE`가 선언으로 삼켜진 채 소리 없이 빠졌다. `EXECUTE`·`EXEC` 바로 뒤의 최상위 `AS`는
/// 건너뛴다. 괄호 안(`CAST(x AS int)`, 괄호 친 매개변수 목록)은 보지 않는다.
fn tsql_routine_body_as(tail: &str) -> Option<usize> {
    // 바로 앞 최상위 단어가 `EXECUTE`·`EXEC`였는가.
    let after_execute = Cell::new(false);
    find_top_level_word(tail, |upper, _| {
        let follows_execute = after_execute.replace(matches!(upper, "EXECUTE" | "EXEC"));
        upper == "AS" && !follows_execute
    })
}

/// `CREATE [OR REPLACE] PROCEDURE/FUNCTION/PACKAGE` 꼴이면 routine 헤더다 —
/// CREATE TABLE 같은 진짜 DDL과 구분해 헤더만 건너뛰게 한다.
fn create_is_routine_header(rest: &str) -> bool {
    let mut tail = skip_ws_comments(&rest["CREATE".len()..]);
    for _ in 0..6 {
        if let Some(t) = tail.strip_prefix('=') {
            // DEFINER=user 같은 절의 값 부분을 건너뛴다.
            let t = skip_ws_comments(t);
            let (_, l) = head_word(t);
            tail = skip_ws_comments(&t[l..]);
        }
        let (w, l) = head_word(tail);
        match w.to_ascii_uppercase().as_str() {
            "OR" | "REPLACE" | "NONEDITIONABLE" | "EDITIONABLE" | "GLOBAL" | "TEMPORARY"
            | "DEFINER" | "ALGORITHM" | "SQL" | "SECURITY" | "INVOKER" => {
                tail = skip_ws_comments(&tail[l..]);
            }
            "PROCEDURE" | "FUNCTION" | "PACKAGE" => return true,
            _ => return false,
        }
    }
    false
}

/// SQL 문장이 변수에 결과를 쓰면 그 값을 상수로 유지하지 않는다. 한 행인지
/// 여러 행인지, 실행 시 오류가 나는지까지 절차형 추출기에서 판정할 수 없기
/// 때문에 이후 동적 SQL은 unknown으로 남겨야 한다.
fn record_variable_writes(stmt: &str, head: &str, state: &mut ExtractionState) {
    let upper = head.to_ascii_uppercase();
    if upper == "CALL" {
        invalidate_call_arguments(&stmt[head.len()..], state);
        return;
    }
    if state.dialect == constant_sql::TextDialect::Postgres && takes_plpgsql_into(&upper) {
        if upper == "WITH" {
            state.invalidate_all_variables();
        }
        if let Some((_, targets)) = plpgsql_into(stmt) {
            invalidate_variable_list(targets, state);
        }
        return;
    }
    if upper == "SELECT" || upper == "WITH" {
        if upper == "WITH" {
            // CTE 내부의 T-SQL 변수 대입 범위를 문장 추출기만으로
            // 구분하지 못하므로, 기존 값을 보존하지 않는다.
            state.invalidate_all_variables();
        }
        if let Some(position) =
            find_top_level(stmt, "INTO", true).or_else(|| find_top_level(stmt, "BULK", true))
        {
            let after = &stmt[position..];
            let target_start = if starts_with_keyword(after, "BULK") {
                let after_bulk = skip_ws_comments(&after["BULK".len()..]);
                if starts_with_keyword(after_bulk, "COLLECT") {
                    skip_ws_comments(&after_bulk["COLLECT".len()..])
                } else {
                    after_bulk
                }
            } else {
                skip_ws_comments(&after["INTO".len()..])
            };
            let target_start = if starts_with_keyword(target_start, "STRICT") {
                skip_ws_comments(&target_start["STRICT".len()..])
            } else {
                target_start
            };
            invalidate_variable_list(target_start, state);
        }
        // 다른 방언에서 `SELECT v = 'x'`는 대입이 아니라 비교다.
        if state.dialect == constant_sql::TextDialect::MsSql {
            record_select_assignments(stmt, head, state);
        }
        return;
    }
    if upper == "UPDATE" && state.dialect == constant_sql::TextDialect::MsSql {
        // T-SQL `UPDATE t SET @v = col`·`SET @v = col = expr`은 변수에도 값을 넣는다.
        invalidate_update_set_variables(stmt, state);
    }
    if matches!(upper.as_str(), "INSERT" | "UPDATE" | "DELETE") {
        let Some(returning) = find_top_level(stmt, "RETURNING", true) else {
            return;
        };
        let after = &stmt[returning + "RETURNING".len()..];
        if let Some(into) = find_top_level(after, "INTO", true) {
            let targets = skip_ws_comments(&after[into + "INTO".len()..]);
            let targets = if starts_with_keyword(targets, "STRICT") {
                &targets["STRICT".len()..]
            } else {
                targets
            };
            invalidate_variable_list(targets, state);
        }
    }
}

/// T-SQL `SELECT @a = ..., @b = ...`의 모든 대입을 처리한다. 일부 조각을
/// 해석하지 못하면 전체 환경을 비워 stale 변수로 SQL을 추측하지 않는다.
fn record_select_assignments(stmt: &str, head: &str, state: &mut ExtractionState) {
    let after_head = skip_ws_comments(&stmt[head.len()..]);
    let end = ["FROM", "INTO"]
        .iter()
        .filter_map(|keyword| find_top_level(after_head, keyword, true))
        .min()
        .unwrap_or(after_head.len());
    let mut assignments = Vec::new();
    let mut saw_assignment = false;
    let mut unmodeled = false;
    for item in split_top_level_commas(&after_head[..end]) {
        let item = item.sql_trim();
        let Some(eq) = find_top_level(item, "=", false) else {
            if saw_assignment && !item.is_empty() {
                unmodeled = true;
            }
            continue;
        };
        let lhs = item[..eq].sql_trim();
        let Some(name) = variable_name(lhs).filter(|name| lhs[name.len()..].sql_trim().is_empty())
        else {
            if saw_assignment {
                unmodeled = true;
            }
            continue;
        };
        saw_assignment = true;
        assignments.push((name.to_owned(), item[eq + 1..].sql_trim().to_owned()));
    }
    if unmodeled {
        state.invalidate_all_variables();
        return;
    }
    if assignments.is_empty() {
        return;
    }
    let targets: BTreeSet<String> = assignments
        .iter()
        .map(|(name, _)| normalize_variable_name(name))
        .collect();
    // 오른쪽 식을 모두 대입 전 환경으로 먼저 평가한 뒤 적용한다 — 동시 대입이라 앞선
    // 대입 결과를 보지 않는다. 같은 문장의 대상을 참조하는 식이나 타입·용량 제약으로
    // 불명확해진 값은 이전 값을 되살리지 않고 지운다.
    let values: Vec<(String, Option<String>)> = assignments
        .iter()
        .map(|(name, expression)| {
            let key = normalize_variable_name(name);
            let value = (!constant_sql::references_variables(expression, state.dialect, &targets))
                .then(|| state.assigned_value(&key, expression))
                .flatten();
            (key, value)
        })
        .collect();
    for (key, value) in values.into_iter().filter(|(key, _)| !key.is_empty()) {
        state.set_variable(key, value);
    }
}

/// `INTO` 뒤 출력 대상들의 값을 버린다.
fn invalidate_variable_list(list: &str, state: &mut ExtractionState) {
    let (targets, rest) = output_targets(list, state.dialect);
    for target in targets {
        state.invalidate_possible_output(target);
    }
    // 이름으로 읽지 못한 대상(`:new.id`)부터는 다음 절까지를 쉼표로 나눠 본다.
    if let Err(unread) = rest {
        let end = ["FROM", "RETURNING", "USING"]
            .iter()
            .filter_map(|keyword| find_top_level(unread, keyword, true))
            .min()
            .unwrap_or(unread.len());
        for target in split_top_level_commas(&unread[..end]) {
            state.invalidate_possible_output(target);
        }
    }
}

/// `INTO` 뒤에서 쉼표로 이어진 대상 이름들과 그 뒤 나머지. 대상 하나를 이름으로 읽지 못하면 거기부터를 Err로 준다.
///
/// 대상은 `returning`처럼 절 머리와 같은 단어일 수 있으므로, 다음 절을 찾기 전에 이름부터 소비한다.
///
/// PL/pgSQL의 대상 뒤 괄호는 첨자가 아니라 SELECT 목록의 식이다(`SELECT INTO v (s.f(1)) + 1`).
fn output_targets(
    list: &str,
    dialect: constant_sql::TextDialect,
) -> (Vec<&str>, Result<&str, &str>) {
    let subscripts: &[char] = match dialect {
        constant_sql::TextDialect::Postgres => &[],
        _ => &['(', '['],
    };
    let mut targets = Vec::new();
    let mut rest = skip_ws_comments(list);
    loop {
        let after = if rest.starts_with('@') {
            variable_name(rest).map(|name| &rest[name.len()..])
        } else {
            name_chain_end(rest, subscripts)
        };
        let Some(after) = after else {
            return (targets, Err(rest));
        };
        targets.push(&rest[..rest.len() - after.len()]);
        let after = skip_ws_comments(after);
        match after.strip_prefix(',') {
            Some(next) => rest = skip_ws_comments(next),
            None => return (targets, Ok(after)),
        }
    }
}

/// 점과 첨자로 이은 이름(`v`·`blk.v`·`v[1]`) 뒤의 나머지. 이름으로 시작하지 않으면 None이다. `subscripts`는 첨자를
/// 여는 글자다.
fn name_chain_end<'a>(text: &'a str, subscripts: &[char]) -> Option<&'a str> {
    let mut rest = text;
    loop {
        rest = skip_ws_comments(identifiers::raw_name(rest)?.1);
        while rest.starts_with(subscripts) {
            let end = if rest.starts_with('(') {
                find_parameter_list_end(rest)
            } else {
                subscript_end(rest)
            };
            rest = skip_ws_comments(&rest[end?..]);
        }
        match rest.strip_prefix('.') {
            Some(next) => rest = skip_ws_comments(next),
            None => return Some(rest),
        }
    }
}

/// `[`로 시작하는 첨자의 닫는 `]` 다음 위치. 첨자 식 안의 배열과 문자열을 건너뛴다.
fn subscript_end(text: &str) -> Option<usize> {
    let quotes = QuoteScanner::new(text);
    let bytes = text.as_bytes();
    let (mut depth, mut index) = (1usize, 1usize);
    while index < bytes.len() {
        if let Some(end) = quotes.end(index) {
            index = end;
            continue;
        }
        match bytes[index] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        index += 1;
        if depth == 0 {
            return Some(index);
        }
    }
    None
}

/// 대입 대상의 첨자에 적힌 식들. `v[a][b:c]`는 `a`·`b`·`c`다. 괄호로 적는 PL/SQL 컬렉션의 첨자도 같다.
/// 괄호의 짝이 맞지 않아 식을 나누지 못하면 None이다.
fn subscript_expressions(target: &str) -> Option<Vec<&str>> {
    let quotes = QuoteScanner::new(target);
    let bytes = target.as_bytes();
    let mut expressions = Vec::new();
    let (mut depth, mut start, mut index) = (0usize, 0usize, 0usize);
    while index < bytes.len() {
        if let Some(end) = quotes.end(index) {
            index = end;
            continue;
        }
        match bytes[index] {
            b'(' | b'[' => {
                depth += 1;
                if depth == 1 {
                    start = index + 1;
                }
            }
            b')' | b']' => {
                if depth == 1 {
                    expressions.push(&target[start..index]);
                }
                depth = depth.saturating_sub(1);
            }
            // `::`는 형 변환이고 `:=`는 이름으로 넘긴 인자다. 홀로 선 `:`만 배열 조각의 경계다.
            b':' if matches!(bytes.get(index + 1), Some(b':' | b'=')) => index += 1,
            b',' | b':' if depth == 1 => {
                expressions.push(&target[start..index]);
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    (depth == 0).then_some(expressions)
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let quotes = QuoteScanner::new(s);
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    let mut position = 0;
    while position < bytes.len() {
        if let Some(end) = quotes.end(position) {
            position = end;
            continue;
        }
        match bytes[position] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = (depth - 1).max(0),
            b',' if depth == 0 => {
                parts.push(&s[start..position]);
                start = position + 1;
            }
            _ => {}
        }
        position += 1;
    }
    parts.push(&s[start..]);
    parts
}

/// 호출 인자 중 변수는 routine의 OUT/INOUT 또는 드라이버별 output 표기일
/// 수 있으므로 호출 뒤의 확정값으로 재사용하지 않는다.
fn invalidate_call_arguments(rest: &str, state: &mut ExtractionState) {
    let arguments = parenthesized_arguments(rest).unwrap_or(rest);
    for argument in split_top_level_commas(arguments) {
        let (_, value) = split_call_mode(actual_argument(argument.sql_trim()));
        state.invalidate_possible_output(value);
    }
}

/// 이름으로 넘긴 인자(`output_arg => v`, 옛 PostgreSQL `output_arg := v`, T-SQL `@p = @v`)에서 실제 인자를
/// 돌려준다. 왼쪽은 부르는 routine의 매개변수 이름이라, 그것만 보면 값이 바뀐 변수를 놓친다.
fn actual_argument(argument: &str) -> &str {
    let value_after = |sign: &str| {
        find_top_level(argument, sign, false)
            .map(|at| (&argument[..at], &argument[at + sign.len()..]))
    };
    if let Some((_, value)) = value_after("=>").or_else(|| value_after(":=")) {
        return value;
    }
    // 다른 방언의 `a = b`는 비교식인 위치 인자다.
    let named = |name: &str| {
        name.starts_with('@') && variable_name(name).is_some_and(|read| read == name.sql_trim_end())
    };
    match value_after("=") {
        Some((name, value)) if named(name) => value,
        _ => argument,
    }
}

fn parenthesized_arguments(rest: &str) -> Option<&str> {
    let quotes = QuoteScanner::new(rest);
    let bytes = rest.as_bytes();
    let mut position = 0;
    let mut open = None;
    let mut depth = 0i32;
    while position < bytes.len() {
        if let Some(end) = quotes.end(position) {
            position = end;
            continue;
        }
        match bytes[position] {
            b'(' if open.is_none() => {
                open = Some(position + 1);
                depth = 1;
            }
            b'(' if open.is_some() => depth += 1,
            b')' if open.is_some() => {
                depth -= 1;
                if depth == 0 {
                    let start = open?;
                    return Some(&rest[start..position]);
                }
            }
            _ => {}
        }
        position += 1;
    }
    None
}

/// 호출·바인딩 인자 앞의 전달 방향.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallMode {
    In,
    Out,
    InOut,
}

impl CallMode {
    /// 호출이 끝나면 인자 변수의 값이 바뀔 수 있는가.
    fn writes(self) -> bool {
        self != Self::In
    }
}

/// `IN`·`OUT`·`IN OUT`·`INOUT`·`OUTPUT` 접두를 식에서 떼어 낸다.
///
/// 방향 단어 뒤에 식이 없으면(`p(out)`) 이름이 그 단어인 변수이므로 떼지 않는다.
///
/// 방향 앞의 주석은 건너뛴다. 주석을 식의 일부로 보면 `/* 결과 */ OUT v`의 대입을 놓친다.
fn split_call_mode(argument: &str) -> (Option<CallMode>, &str) {
    let argument = skip_ws_comments(argument);
    let (word, length) = head_word(argument);
    let rest = skip_ws_comments(&argument[length..]);
    let mode = match word.to_ascii_uppercase().as_str() {
        "OUT" | "OUTPUT" => CallMode::Out,
        "INOUT" => CallMode::InOut,
        "IN" if starts_with_keyword(rest, "OUT") => {
            let value = skip_ws_comments(&rest["OUT".len()..]);
            if value.is_empty() {
                return (Some(CallMode::In), rest);
            }
            return (Some(CallMode::InOut), value);
        }
        "IN" => CallMode::In,
        _ => return (None, argument),
    };
    // `OUT.x`·`OUT(1)`처럼 단어가 식의 일부이거나 뒤에 식이 없으면 방향이 아니다.
    let continues = argument[length..]
        .starts_with(|next: char| matches!(next, '.' | '(') || next.is_alphanumeric());
    if rest.is_empty() || continues {
        (None, argument)
    } else {
        (Some(mode), rest)
    }
}

/// PL/pgSQL이 `INTO 변수`를 받는 SQL 문장의 머리인가.
fn takes_plpgsql_into(head: &str) -> bool {
    [
        "SELECT", "WITH", "VALUES", "TABLE", "INSERT", "UPDATE", "DELETE", "MERGE",
    ]
    .iter()
    .any(|word| head.eq_ignore_ascii_case(word))
}

/// PL/pgSQL 문장에서 변수에 넣는 `INTO`의 위치와 그 대상 목록부터의 텍스트. `INSERT INTO`·`MERGE INTO`는 아니다.
fn plpgsql_into(stmt: &str) -> Option<(usize, &str)> {
    let mut from = 0;
    loop {
        let (position, word) =
            find_first_top_level(&stmt[from..], &["INSERT", "MERGE", "INTO"], true)?;
        let after = &stmt[from + position + word.len()..];
        if word == "INTO" {
            let list = skip_ws_comments(after);
            let list = match starts_with_keyword(list, "STRICT") {
                true => &list["STRICT".len()..],
                false => list,
            };
            return Some((from + position, list));
        }
        let next = skip_ws_comments(after);
        from = stmt.len() - next.len();
        if starts_with_keyword(next, "INTO") {
            from += "INTO".len();
        }
    }
}

/// PL/pgSQL 문장에서 `INTO [STRICT] 대상`만 공백으로 지운 SQL. 대상을 읽지 못하면 None이다.
///
/// PL/pgSQL은 `INTO v`를 식의 가운데에도 받으므로(`SELECT INTO v f(x)`, `RETURNING 1 INTO v + s.f(1)`) 뒤의 식을
/// 남긴다. 앞뒤 줄바꿈은 줄 주석을 끝내므로 지우지 않는다.
fn strip_plpgsql_into(stmt: &str) -> Option<String> {
    let Some((into, list)) = plpgsql_into(stmt) else {
        return Some(stmt.sql_trim().to_owned());
    };
    let (_, Ok(rest)) = output_targets(list, constant_sql::TextDialect::Postgres) else {
        return None;
    };
    let clause = &stmt[into..stmt.len() - rest.len()];
    let blank: String = clause
        .chars()
        .map(|c| if matches!(c, '\r' | '\n') { c } else { ' ' })
        .collect();
    let stripped = format!("{}{blank}{rest}", &stmt[..into]);
    Some(stripped.sql_trim_end().to_owned())
}

/// `SELECT .. [BULK COLLECT] INTO <변수> [FROM ..]` — plsql의 변수
/// 귀속 절을 벗긴다. 벗기지 않으면 변수명이 FROM 없는 테이블로 오인된다.
fn strip_select_into(stmt: &str) -> String {
    let cut = find_top_level(stmt, "BULK", true).or_else(|| find_top_level(stmt, "INTO", true));
    let Some(cut) = cut else {
        return stmt.sql_trim().to_owned();
    };
    match find_top_level(&stmt[cut..], "FROM", true).map(|p| cut + p) {
        // 앞의 줄바꿈은 줄 주석을 끝내므로 남긴다.
        Some(f) => format!("{} {}", &stmt[..cut], &stmt[f..]),
        None => stmt[..cut].sql_trim_end().to_owned(),
    }
}

/// `INSERT/UPDATE/DELETE .. RETURNING <cols> INTO <변수>` — RETURNING의
/// INTO 뒤는 변수 귀속이라 잘라낸다(변수는 항상 절의 마지막이다).
fn strip_returning_into(stmt: &str, returning_pos: usize) -> String {
    let after = &stmt[returning_pos + "RETURNING".len()..];
    match find_top_level(after, "INTO", true) {
        Some(p) => stmt[..returning_pos + "RETURNING".len() + p]
            .sql_trim_end()
            .to_owned(),
        None => stmt.sql_trim().to_owned(),
    }
}

/// 방언 표기(`@name`)와 관계없이 변수 환경에서 사용할 키를 만든다.
fn normalize_variable_name(name: &str) -> String {
    name.sql_trim().trim_start_matches('@').to_ascii_lowercase()
}

/// routine header의 parameter 이름을 비교 키로 모은다.
fn routine_parameter_symbols(body: &str, mssql: bool) -> BTreeSet<String> {
    routine_parameter_names(body, mssql)
        .into_iter()
        .map(normalize_variable_name)
        .collect()
}

/// routine header의 parameter 이름만 적힌 철자대로 수집한다. 몸체에 우연히 등장한 identifier는
/// symbol로 승격하지 않아 SQL 컬럼 오타를 숨기지 않는다.
fn routine_parameter_names(body: &str, mssql: bool) -> Vec<&str> {
    // T-SQL은 `CREATE PROC`도 받는다.
    let keywords = ["PROCEDURE", "FUNCTION", "PROC"];
    let routine = keywords[..if mssql { 3 } else { 2 }]
        .iter()
        .flat_map(|keyword| {
            find_all_keywords(body, keyword)
                .into_iter()
                .map(move |position| (position, *keyword))
        })
        .min_by_key(|(position, _)| *position);
    let Some((position, keyword)) = routine else {
        return Vec::new();
    };
    let after = skip_ws_comments(&body[position + keyword.len()..]);
    // 인용한 이름(`[dbo].[p x]`)에서 멈추면 매개변수를 통째로 놓친다.
    let Some((_, tail)) = identifiers::split_name(after, identifiers::Folding::Preserve) else {
        return Vec::new();
    };
    let tail = skip_ws_comments(tail);
    if tail.starts_with('(') {
        let Some(end) = find_parameter_list_end(tail) else {
            return Vec::new();
        };
        return split_top_level_commas(&tail[1..end - 1])
            .into_iter()
            .filter_map(declared_name)
            .collect();
    }
    declared_at_names(&tail[..parameter_header_end(tail)])
}

/// 괄호 없는 매개변수 목록이 끝나는 `AS`·`IS`의 위치. T-SQL `@p AS int`의 `AS`는 타입 앞의 것이다.
fn parameter_header_end(tail: &str) -> usize {
    let mut from = 0;
    while let Some((position, keyword)) = find_first_top_level(&tail[from..], &["AS", "IS"], true) {
        let position = from + position;
        let before = tail[..position].sql_trim_end();
        let name = before
            .rfind(|c| !identifiers::Spelling::current().continues(c))
            .filter(|&at| at + 1 < before.len());
        if !name.is_some_and(|at| before[at..].starts_with('@')) {
            return position;
        }
        from = position + keyword.len();
    }
    tail.len()
}

/// 인용과 주석 밖의 `@이름`을 적힌 철자대로 모은다. `@@ROWCOUNT` 같은 시스템 값은 뺀다.
fn declared_at_names(text: &str) -> Vec<&str> {
    let quotes = QuoteScanner::new(text);
    let mut names = Vec::new();
    let mut index = 0usize;
    while index < text.len() {
        if let Some(end) = quotes.end(index) {
            index = end;
            continue;
        }
        if text.as_bytes()[index] == b'@'
            && text.as_bytes().get(index + 1) != Some(&b'@')
            && (index == 0 || text.as_bytes()[index - 1] != b'@')
        {
            if let Some(name) = variable_name(&text[index..]) {
                names.push(name);
                index += name.len();
                continue;
            }
        }
        index += 1;
    }
    names
}

/// 대입 왼쪽 또는 선언 시작에서 단순 변수 이름을 꺼낸다. 선언의 나머지
/// 타입 정보는 호출자가 따로 해석하지 않으므로 첫 이름 뒤는 무시한다. ASCII 밖 글자에서 끊으면
/// `@aé`가 다른 변수 `@a`로 읽히므로 이름 전체를 돌려준다.
fn variable_name(fragment: &str) -> Option<&str> {
    let fragment = skip_ws_comments(fragment);
    let sigil = usize::from(fragment.starts_with('@'));
    let name = &fragment[sigil..];
    let length = identifiers::name_len(name);
    (length > 0).then(|| &fragment[..sigil + length])
}

/// 선언 시작의 변수 이름을 원문 그대로 꺼낸다. 인용한 이름은 따옴표까지 돌려준다.
fn declared_name(fragment: &str) -> Option<&str> {
    let start = skip_ws_comments(fragment);
    if !start.starts_with(['"', '`', '[']) && identifiers::unicode_body(start).is_none() {
        return variable_name(fragment);
    }
    identifiers::raw_name(start).map(|(name, _)| name)
}

/// PL/pgSQL `이름 ALIAS FOR 대상` 선언의 이름과 대상. 이름을 읽지 못한 별칭이면 이름이 None이다.
fn alias_declaration(text: &str) -> Option<(Option<&str>, &str)> {
    let target_after = |text| {
        let after = skip_ws_comments(text);
        let after = starts_with_keyword(after, "ALIAS").then(|| &after["ALIAS".len()..])?;
        let after = skip_ws_comments(after);
        starts_with_keyword(after, "FOR").then(|| &after["FOR".len()..])
    };
    match identifiers::raw_name(text) {
        Some((name, after)) => target_after(after).map(|target| (Some(name), target)),
        None => {
            target_after(&text[find_top_level(text, "ALIAS", true)?..]).map(|target| (None, target))
        }
    }
}

/// 출력 대상을 어디까지 읽었는가.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetReading {
    /// 대상 전체가 이름이다.
    Named,
    /// 리터럴이나 이 몸체의 변수가 아닌 값이라 바뀌는 변수가 없다.
    Constant,
    /// 이름이 아니거나 일부만 읽었다.
    Unknown,
}

/// 출력 대상이 될 수 있는 식 하나.
struct OutputTarget<'a> {
    /// 점으로 이은 이름 부분의 원문. 인용한 `"SQL_CMD"`는 `sql_cmd`와 다른 변수일 수 있어 따옴표를 떼지 않는다.
    names: Vec<&'a str>,
    reading: TargetReading,
    /// 이름 뒤에 괄호가 있는가. `lower(v)` 같은 호출이거나 컬렉션 원소다.
    call: bool,
}

/// 출력 대상의 이름을 읽는다. 감싼 괄호는 벗긴다 — PL/pgSQL은 `CALL p((v))`의 `v`에도 INOUT 값을 넣는다.
///
/// `blk.sql_cmd`의 `blk`는 블록 레이블이나 routine 이름일 수도, 레코드 변수일 수도 있다. 선언 범위를
/// 따라가지 않으므로 가르지 않고, 값이 바뀔 수 있는 이름을 전부 돌려줘 호출자가 모두 버리게 한다.
fn read_target(fragment: &str) -> OutputTarget<'_> {
    let fragment = without_wrapping_parentheses(fragment);
    let mut call = false;
    let read = |names, reading, call| OutputTarget {
        names,
        reading,
        call,
    };
    if fragment.starts_with('@') {
        let names: Vec<_> = variable_name(fragment).into_iter().collect();
        let reading = if names.is_empty() {
            TargetReading::Unknown
        } else {
            TargetReading::Named
        };
        return read(names, reading, call);
    }
    // 리터럴과 Oracle `:new.c`는 이 몸체의 변수가 아니다.
    if fragment.is_empty()
        || fragment.starts_with(['\'', '+', '-', ':'])
        || fragment.starts_with(|first: char| first.is_ascii_digit())
    {
        return read(Vec::new(), TargetReading::Constant, call);
    }
    // 값을 받을 수 없는 키워드지만, PL/pgSQL은 `"user"`로 선언한 변수를 대상 자리의 `user`로도 가리킨다. 이름을
    // 함께 돌려줘 그 변수의 값을 버리게 한다.
    if let Some(word) = variable_name(fragment)
        .filter(|word| fragment.len() == word.len() && is_value_keyword(word))
    {
        return read(vec![word], TargetReading::Constant, call);
    }
    let mut names = Vec::new();
    let mut rest = fragment;
    loop {
        let Some((name, after)) = identifiers::raw_name(rest) else {
            return read(names, TargetReading::Unknown, call);
        };
        names.push(name);
        rest = skip_ws_comments(after);
        // 배열 첨자와 컬렉션 원소(`v[1]`, `v(1)`)는 그 변수를 바꾼다.
        while rest.starts_with(['(', '[']) {
            let end = if rest.starts_with('(') {
                call = true;
                find_parameter_list_end(rest)
            } else {
                subscript_end(rest)
            };
            let Some(end) = end else {
                return read(names, TargetReading::Unknown, call);
            };
            rest = skip_ws_comments(&rest[end..]);
        }
        match rest.strip_prefix('.') {
            Some(next) => rest = skip_ws_comments(next),
            None => break,
        }
    }
    let reading = match rest.chars().next() {
        // 이름 뒤의 단어는 `OUTPUT`이나 다음 절이고, `%`는 `c%ROWCOUNT` 같은 속성이다.
        None | Some('%') => TargetReading::Named,
        Some(next) if next == ';' || identifiers::Spelling::current().continues(next) => {
            TargetReading::Named
        }
        // `E'…'`·`date '…'`
        Some('\'') => TargetReading::Constant,
        Some('&') if rest[1..].starts_with('\'') => TargetReading::Constant,
        Some(_) => TargetReading::Unknown,
    };
    read(names, reading, call)
}

/// 이름처럼 보이지만 변수가 아닌 상수 키워드인가.
fn is_value_keyword(word: &str) -> bool {
    [
        "NULL",
        "TRUE",
        "FALSE",
        "DEFAULT",
        "CURRENT_DATE",
        "CURRENT_TIME",
        "CURRENT_TIMESTAMP",
        "LOCALTIME",
        "LOCALTIMESTAMP",
        "CURRENT_USER",
        "SESSION_USER",
        "CURRENT_ROLE",
        "CURRENT_CATALOG",
        "CURRENT_SCHEMA",
        "SYSTEM_USER",
        "USER",
    ]
    .iter()
    .any(|keyword| word.eq_ignore_ascii_case(keyword))
}

/// 텍스트 전체를 감싼 괄호를 모두 벗긴다. 짝은 한 번만 훑어 찾는다 — 겹마다 다시 훑으면 이차 시간이 된다.
fn without_wrapping_parentheses(fragment: &str) -> &str {
    let mut fragment = skip_ws_comments(fragment);
    // 앞머리에 이어진 여는 괄호의 위치.
    let mut opens = Vec::new();
    let mut from = 0;
    while fragment[from..].starts_with('(') {
        opens.push(from);
        from = fragment.len() - skip_ws_comments(&fragment[from + 1..]).len();
    }
    if opens.is_empty() {
        return fragment;
    }
    // closes[i]는 opens[i]의 짝. 깊이가 앞머리 아래로 내려갈 때마다 가장 안쪽부터 정해진다.
    let mut closes = vec![None; opens.len()];
    let quotes = QuoteScanner::new(fragment);
    let bytes = fragment.as_bytes();
    let mut depth = opens.len();
    let mut index = from;
    while index < bytes.len() && depth > 0 {
        if let Some(end) = quotes.end(index) {
            index = end;
            continue;
        }
        match bytes[index] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if let Some(close @ None) = closes.get_mut(depth) {
                    *close = Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    let mut end = fragment.len();
    let mut start = 0;
    for (open, close) in opens.into_iter().zip(closes) {
        // 이 겹의 닫는 괄호 뒤에 다른 글자가 있으면 전체를 감싼 괄호가 아니다.
        let Some(close) = close.filter(|&at| skip_ws_comments(&fragment[at + 1..end]).is_empty())
        else {
            break;
        };
        (start, end) = (open + 1, close);
    }
    fragment = skip_ws_comments(&fragment[start..end]);
    fragment
}

/// 스칼라 식이 호출·하위 질의·시퀀스를 담을 수 있는가. 아니면 의존이 생기지 않아 꺼내지 않는다.
fn may_depend(expression: &str) -> bool {
    expression.contains('(') || sequences::mentions_sequence(expression)
}

fn is_constant_text(expression: &str, state: &ExtractionState) -> bool {
    state.evaluate(expression).is_some()
}

fn declaration_type<'a>(chunk: &'a str, name: &str) -> &'a str {
    let start = skip_ws_comments(chunk);
    let after_name = &start[name.len()..];
    let end = find_top_level(after_name, ":=", false)
        .or_else(|| find_top_level(after_name, "DEFAULT", true))
        .or_else(|| find_top_level(after_name, "=", false))
        .unwrap_or(after_name.len());
    after_name[..end].sql_trim()
}

/// 선언 조각에서 의존이 될 수 있는 질의만 꺼낸다 — `:=`·`DEFAULT`의
/// 서브쿼리와 `CURSOR FOR <질의>`(plpgsql·T-SQL 공통). 선언 그 자체는
/// 미추출로 세지 않는다 — 의존이 아니라 변수 선언일 뿐이다.
fn extract_decl_default(
    chunk: &str,
    stmts: &mut Vec<String>,
    unextracted: &mut usize,
    state: &mut ExtractionState,
) {
    if let Some(cursor) = cursor_declaration(chunk) {
        state.declared_symbols.extend(cursor.parameters);
        match cursor.query {
            CursorQuery::Text(query) => stmts.push(query.to_owned()),
            CursorQuery::Unreadable => *unextracted += 1,
            CursorQuery::Absent => {}
        }
        return;
    }
    // T-SQL `DECLARE @a int, @S nvarchar(99) = N'…'`은 변수 여럿을 선언한다. 첫 이름만 읽으면 뒤 변수의
    // 철자와 초기값을 놓쳐, 대소문자만 다른 변수의 값이 그 자리에 들어간다.
    let declarators = match state.dialect {
        constant_sql::TextDialect::MsSql => split_top_level_commas(chunk),
        _ => vec![chunk],
    };
    for declarator in declarators {
        extract_variable_default(declarator, stmts, state);
    }
}

/// 변수 선언 하나를 변수 환경에 등록하고 기본값의 의존을 꺼낸다.
fn extract_variable_default(chunk: &str, stmts: &mut Vec<String>, state: &mut ExtractionState) {
    let rhs = find_top_level(chunk, ":=", false)
        .map(|p| &chunk[p + 2..])
        .or_else(|| find_top_level(chunk, "DEFAULT", true).map(|p| &chunk[p + "DEFAULT".len()..]))
        .or_else(|| find_top_level(chunk, "=", false).map(|p| &chunk[p + 1..]));
    if let Some(name) = declared_name(chunk) {
        let type_text = declaration_type(chunk, name);
        if let Some(rhs) = rhs.map(SqlTrim::sql_trim).filter(|rhs| !rhs.is_empty()) {
            state.declare(name, type_text, Some(rhs));
            if may_depend(rhs) && !is_constant_text(rhs, state) {
                stmts.push(format!("SELECT {rhs}"));
                return;
            }
        } else {
            state.declare(name, type_text, None);
        }
    }
    if let Some(rhs) = rhs.map(SqlTrim::sql_trim).filter(|r| may_depend(r)) {
        if !is_constant_text(rhs, state) {
            stmts.push(format!("SELECT {rhs}"));
        }
        return;
    }
    if let Some(p) = find_top_level(chunk, "FOR", true) {
        let tail = chunk[p + "FOR".len()..].sql_trim();
        if is_query_text(tail) {
            stmts.push(tail.to_owned());
        }
    }
}

/// 명시적 커서 선언 하나.
struct CursorDeclaration<'a> {
    /// 커서 매개변수 이름. 질의 안에서 컬럼이 아니라 스칼라다.
    parameters: Vec<String>,
    query: CursorQuery<'a>,
}

/// 커서 선언이 여는 질의.
enum CursorQuery<'a> {
    Text(&'a str),
    /// 선언은 질의를 요구하지만 정적 질의로 읽을 수 없다(준비된 문장 이름, 잘린 텍스트).
    Unreadable,
    /// 질의가 없는 선언이다 — 패키지 스펙의 `CURSOR c RETURN t%ROWTYPE`, `FOR`에서 끊은 T-SQL 조각.
    Absent,
}

/// `CURSOR c [(p)] [RETURN t] IS <질의>`(PL/SQL)와 `c [NO SCROLL] CURSOR [(p)] FOR|IS <질의>`
/// (PL/pgSQL·T-SQL·MySQL·Db2)를 읽는다. 커서 선언이 아니면 `None`이다.
///
/// 커서 질의가 읽는 테이블은 `FOR r IN c LOOP`에 다시 나오지 않는다. 선언에서 꺼내지 않으면 그 읽기가
/// 소리 없이 빠진 채 완전 분석이 된다. 질의의 `=`가 기본값으로 오인되지 않게 기본값보다 먼저 본다.
fn cursor_declaration(chunk: &str) -> Option<CursorDeclaration<'_>> {
    let text = skip_ws_comments(chunk);
    // 커서 이름은 인용하거나 ASCII 밖 글자로 지을 수 있다. ASCII 단어만 읽으면 그 선언의 질의를 놓친다.
    let (first, after) = identifiers::name_part(text, identifiers::Folding::Preserve)?;
    let after_first = skip_ws_comments(after);
    let plsql = first.eq_ignore_ascii_case("CURSOR") && !text.starts_with(['"', '`', '[']);
    let tail = if plsql {
        // 이름 뒤로 옮긴다. `cursor CURSOR FOR …`처럼 이름이 cursor인 선언은 아래 갈래와 같다.
        match identifiers::name_part(after_first, identifiers::Folding::Preserve) {
            Some((name, _)) if name.eq_ignore_ascii_case("CURSOR") => after_first,
            Some((_, after_name)) => after_name,
            // `cursor := …`은 이름이 cursor인 변수의 대입이다.
            None if after_first.is_empty() || after_first.starts_with([':', '=']) => return None,
            None => {
                return Some(CursorDeclaration {
                    parameters: Vec::new(),
                    query: CursorQuery::Unreadable,
                })
            }
        }
    } else {
        let mut words = after_first;
        for option in ["INSENSITIVE", "ASENSITIVE", "NO", "SCROLL"] {
            if starts_with_keyword(words, option) {
                words = skip_ws_comments(&words[option.len()..]);
            }
        }
        if !starts_with_keyword(words, "CURSOR") {
            return None;
        }
        &words["CURSOR".len()..]
    };
    let mut tail = skip_ws_comments(tail);
    let mut parameters = Vec::new();
    if tail.starts_with('(') {
        if let Some(end) = find_parameter_list_end(tail) {
            parameters = split_top_level_commas(&tail[1..end - 1])
                .into_iter()
                .filter_map(variable_name)
                .map(normalize_variable_name)
                .collect();
            tail = &tail[end..];
        }
    }
    let query = match find_first_top_level(tail, &["IS", "FOR"], true) {
        Some((position, keyword)) => {
            let query = skip_ws_comments(&tail[position + keyword.len()..]).sql_trim_end();
            if is_cursor_query(query) {
                CursorQuery::Text(query)
            } else if query.is_empty() && keyword == "FOR" {
                CursorQuery::Absent
            } else {
                CursorQuery::Unreadable
            }
        }
        None if plsql => {
            let rest = skip_ws_comments(tail);
            if rest.sql_trim_end().is_empty() || starts_with_keyword(rest, "RETURN") {
                CursorQuery::Absent
            } else if find_first_top_level(rest, &[":=", "="], false).is_some()
                || find_top_level(rest, "DEFAULT", true).is_some()
            {
                // `cursor text := …`은 이름이 cursor인 변수 선언이다(PL/pgSQL).
                return None;
            } else {
                CursorQuery::Unreadable
            }
        }
        None => CursorQuery::Unreadable,
    };
    Some(CursorDeclaration { parameters, query })
}

/// `f(a)`·`pkg.f(a)` 꼴의 bare 호출을 `CALL f(a)`로 재작성한다 —
/// PL/SQL은 CALL 없이 프로시저를 부른다. 대상이 routine이 아니면
/// resolve 단계에서 내장 함수·미수집으로 걸러진다.
fn bare_call(rest: &str, stmts: &mut Vec<String>, state: &mut ExtractionState) -> bool {
    let n = dotted_name_len(rest);
    if n > 0 && skip_ws_comments(&rest[n..]).starts_with('(') {
        invalidate_call_arguments(&rest[n..], state);
        stmts.push(format!("CALL {}", rest.sql_trim()));
        true
    } else {
        false
    }
}

/// 조각 선두가 이 단어면 그대로 SQL 문장으로 넘긴다 — CREATE·EXECUTE·DO는
/// 별도 처리가 필요해 여기 두지 않는다.
fn is_statement_head(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "WITH"
            | "VALUES"
            | "TABLE"
            | "CALL"
            | "SET"
            | "SHOW"
            | "EXPLAIN"
            | "TRUNCATE"
            | "COMMENT"
            | "ANALYZE"
            | "VACUUM"
            | "GRANT"
            | "REVOKE"
            | "DENY"
            | "RENAME"
            | "LOCK"
            | "UNLOCK"
            | "COMMIT"
            | "ROLLBACK"
            | "SAVEPOINT"
            | "RELEASE"
            | "START"
            | "DESCRIBE"
            | "DESC"
            | "USE"
            | "DISCARD"
            | "LISTEN"
            | "NOTIFY"
            | "COPY"
            | "ALTER"
            | "DROP"
            | "REINDEX"
            | "CHECKPOINT"
            | "CLUSTER"
            | "IMPORT"
    )
}

/// 커서로 열 수 있는 문장인가. 행을 돌려주는 `DELETE … RETURNING`도 `FOR r IN … LOOP`로 돈다.
fn is_cursor_query(s: &str) -> bool {
    let (head, _) = head_word(skip_ws_comments(s));
    is_query_text(s)
        || ["INSERT", "UPDATE", "DELETE", "MERGE"]
            .iter()
            .any(|word| head.eq_ignore_ascii_case(word))
}

/// 텍스트가 질의문인지 — 선언의 FOR 뒤를 걸러내는 데 쓴다.
fn is_query_text(s: &str) -> bool {
    let s = skip_ws_comments(s);
    let (w, _) = head_word(s);
    w.eq_ignore_ascii_case("select")
        || w.eq_ignore_ascii_case("with")
        || w.eq_ignore_ascii_case("values")
        || w.eq_ignore_ascii_case("table")
        || s.starts_with('(')
}

/// 몸체 문장을 모을 때 방언과 몸체 종류에 따라 달라지는 판정이다.
///
/// 문장 수집은 재귀로 내려가며 같은 판정을 넘긴다. 위치 인자 bool을 늘리면 호출부에서
/// 어느 값이 어느 판정인지 읽히지 않아 이름 붙은 필드로 묶는다.
#[derive(Clone, Copy, Default)]
struct CollectRules {
    /// SQL Server trigger — `inserted`·`deleted`는 물리 관계가 아니라 전이 관계다.
    sqlserver_trigger: bool,
    /// SQLite trigger — `RAISE(...)`는 함수 호출이 아니라 trigger 전용 구문이다.
    sqlite_trigger: bool,
    /// SQLite 몸체(trigger·DML 쿼리 파일) — CTE 이름을 SQLite처럼 ASCII 대소문자만 접어
    /// 비교한다. 컬럼 단위 Binder(`scope::name`)와 같은 규칙이다.
    sqlite: bool,
    /// MySQL·MariaDB 몸체 — 다중 테이블 DELETE의 `DELETE FROM c USING audit c …`에서 FROM 목록은
    /// 삭제할 관계가 아니라 USING 관계(의 별칭)를 가리키는 참조다. PostgreSQL의
    /// `DELETE FROM t USING …`도 같은 AST지만 FROM의 `t`가 삭제 대상 테이블 자체라 방언으로 가른다.
    mysql: bool,
    /// 문서가 증명하는 별칭의 대소문자 규칙 — 다중 테이블 DELETE의 대상이 별칭과 대소문자만 다를 때
    /// 그 별칭으로 풀어도 되는가(`delete_target_names`).
    alias_case: cte_target::NameCase,
    /// SQL Server 몸체 — `FROM t (NOLOCK)`은 함수 호출이 아니라 테이블 힌트다.
    mssql: bool,
    /// 인용하지 않은 이름의 접기. PostgreSQL 전용 구문(`search_path` 변경)도 이 규칙으로 가른다.
    folding: identifiers::Folding,
}

impl CollectRules {
    /// 방언만으로 정해지는 판정이다. trigger 전용 판정은 호출자가 켠다.
    fn new(dialect: &dyn Dialect, names: NameRules) -> Self {
        Self {
            sqlserver_trigger: false,
            sqlite_trigger: false,
            sqlite: dialect.is::<SQLiteDialect>(),
            mysql: dialect.is::<MySqlDialect>(),
            alias_case: names.alias_case,
            mssql: dialect.is::<MsSqlDialect>(),
            folding: names.folding,
        }
    }
}

/// 앞에 WITH가 붙은 DML에서 그 WITH의 CTE와 이름이 같은 한정자 없는 쓰기 대상이다.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CteWrite {
    /// 쓰기 대상 — `ParsedTrigger::writes`와 같은 모양이다.
    target: (Option<String>, String),
    /// 가장 가까운 CTE 이름과 일치 정도. 철자가 다르면 문서의 비교 규칙으로 판정한다.
    candidate: cte_target::Candidate,
}

/// 문장과 안쪽 문장의 쓰기 대상을 모으되, 앞에 WITH가 붙은 DML이 그 WITH의 CTE 이름으로 쓰는
/// 대상은 따로 돌려준다.
///
/// 그 대상이 CTE인지는 방언과 대소문자 규칙에 달려 적용 단계(`settle_cte_writes`)가 판정한다.
/// 절차형 블록(`IF 1 = 1 WITH c AS (…) UPDATE c …`) 안의 문장도 부모 문장이 안쪽 대상을 모으므로
/// 여기서 함께 가른다. visitor는 부모를 자식보다 먼저 방문하므로, WITH로 감싼 문장을 만나면 안쪽
/// DML의 주소와 CTE 이름을 기억해 두었다가 그 DML을 방문할 때 쓴다.
fn split_write_targets(
    stmt: &Statement,
    rules: CollectRules,
) -> (Vec<(Option<String>, String)>, Vec<CteWrite>) {
    let mut writes = Vec::new();
    let mut cte_writes = Vec::new();
    let mut wrapped: Vec<(*const Statement, Vec<String>)> = Vec::new();
    let _ = visit_statements(stmt, |statement| {
        if let Some(found) = cte_wrapped_dml(statement) {
            wrapped.push(found);
        }
        let names = wrapped
            .iter()
            .find(|(dml, _)| std::ptr::eq(*dml, statement))
            .map(|(_, names)| names.as_slice());
        for target in write_targets_shallow(statement, rules) {
            match names.and_then(|names| cte_write(&target, names)) {
                Some(write) => cte_writes.push(write),
                None => writes.push(target),
            }
        }
        ControlFlow::<()>::Continue(())
    });
    (writes, cte_writes)
}

/// 앞에 WITH가 붙은 DML이면 안쪽 DML 문장의 주소와 그 WITH의 CTE 이름을 돌려준다.
fn cte_wrapped_dml(statement: &Statement) -> Option<(*const Statement, Vec<String>)> {
    let Statement::Query(query) = statement else {
        return None;
    };
    let with = query.with.as_ref()?;
    let dml = query_dml_statement(query)?;
    let names = with
        .cte_tables
        .iter()
        .map(|cte| cte.alias.name.value.clone())
        .collect();
    Some((dml as *const Statement, names))
}

/// 한정자 없는 대상이 어떤 CTE 이름의 후보(`cte_target::name_match`)이면 그 일치를 돌려준다.
fn cte_write(target: &(Option<String>, String), names: &[String]) -> Option<CteWrite> {
    if target.0.is_some() {
        return None;
    }
    cte_target::name_match(&target.1, names).map(|candidate| CteWrite {
        target: target.clone(),
        candidate,
    })
}

/// 파싱 단계에서 가른 CTE 이름 쓰기 대상을 방언과 대소문자 규칙으로 판정한다(`cte_target`).
///
/// 대상이 CTE로 증명되면 간선 대신 진단을 남기고, 증명되지 않으면 쓰기 간선은 이전처럼 남기되
/// 진단으로 부분 분석을 표시하며, 실제 테이블이면 평범한 쓰기로 `writes`에 옮긴다.
fn settle_cte_writes(parsed: &mut ParsedTrigger, context: cte_target::Context<'_>) {
    for write in std::mem::take(&mut parsed.cte_writes) {
        let outcome = cte_target::outcome(context.rule, context.case, write.candidate.matched);
        if let Some(message) = context.message(&write.target.1, &write.candidate, outcome) {
            cte_target::push_diagnostic(&mut parsed.diagnostics, &message);
            parsed.partial = true;
        }
        if outcome != cte_target::Outcome::Cte && !parsed.writes.contains(&write.target) {
            parsed.writes.push(write.target);
        }
    }
}

/// 소유한 문장 하나의 쓰기/읽기/발사-컬럼 참조를 모은다.
///
/// 컬럼 DML은 복제하지 않고 옮겨 보관하고, 절차형 블록(IF/WHILE/CASE)은 안쪽 문장을
/// 꺼내 같은 규칙으로 모은다. 컬럼 DML에는 안쪽 문장이 없으므로 처음 나온 순서가
/// 참조로 훑던 때와 같다.
fn collect_trigger_stmt(stmt: Statement, parsed: &mut ParsedTrigger, rules: CollectRules) {
    // 이 문장 앞에서 search_path가 바뀌었으면 한 부분 이름의 컬럼도 확정하지 않는다.
    let settled = !parsed.path_changed || !names_unqualified_relation(&stmt);
    collect_trigger_facts(&stmt, parsed, rules);
    if retains_for_column_analysis(&stmt, rules.mssql) {
        if settled {
            parsed.retain_dml_statement(stmt);
        }
        return;
    }
    for nested in into_nested_statements(stmt) {
        collect_trigger_stmt(nested, parsed, rules);
    }
}

/// 문장 하나의 관계·식·호출 참조를 모은다. 안쪽 문장은 호출자가 따로 넘긴다.
fn collect_trigger_facts(stmt: &Statement, parsed: &mut ParsedTrigger, rules: CollectRules) {
    // 임시 relation은 만든 문장 뒤에서만 같은 이름의 실제 테이블을 가린다. 만드는 문장의 원천
    // (`CREATE TEMP TABLE t AS SELECT … FROM t`)은 아직 실제 테이블이므로 끝에서 등록한다.
    let own_target = local_declaration(stmt, rules.mssql).and_then(relation_name_parts);
    if matches!(
        stmt,
        Statement::If(_) | Statement::While(_) | Statement::Case(_)
    ) {
        // 블록의 참조는 부모 문장에서 한꺼번에 모이므로 안쪽 선언을 먼저 등록하고, 순서와 실행 여부를
        // 모른다고 표시한다.
        let _ = visit_statements(stmt, |nested| {
            if let Some(target) =
                local_declaration(nested, rules.mssql).and_then(relation_name_parts)
            {
                parsed.local_relations.insert(target);
                parsed.conditional_locals = true;
            }
            ControlFlow::<()>::Continue(())
        });
    }
    if let Some(kind) = ddl::unmodeled(stmt) {
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic::new(
            "SG_DDL_UNMODELED",
            format!("{kind} changes the schema but its target is not recorded as a dependency"),
            None,
        ));
    }
    if matches!(
        stmt,
        Statement::If(_) | Statement::While(_) | Statement::Case(_)
    ) && nested_statements(stmt)
        .iter()
        .any(|nested| is_column_dml_statement(nested))
    {
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic {
            code: "SG_DML_CONTROL_FLOW".into(),
            message: "DML inside conditional or loop control flow is analyzed conservatively"
                .into(),
            location: None,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
    }
    // COPY FROM의 테이블 쓰기 간선은 write_targets가, 컬럼 쓰기는 DML 분석이 남긴다.
    // 적재 값은 외부 파일·STDIN이라 값의 출처(DerivesFrom)를 만들 근거가 없다 —
    // complete로 주장하지 않도록 부분 분석을 표시한다.
    if copy_from_table(stmt).is_some() {
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic {
            code: "SG_DML_COPY".into(),
            message: "COPY FROM loads rows from external data; table and column writes are recorded but the loaded values have no traced source".into(),
            location: None,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
    }
    let unresolved_view = visit_statements(stmt, |nested| {
        if inline_view_target(nested, rules).is_some_and(|view| view.base.is_none()) {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    if unresolved_view.is_break() {
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic::new(
            "SG_DML_TARGET_SHAPE",
            "DML target is an inline view that does not name a single updatable relation; the relation it writes is not recorded",
            None,
        ));
    }
    // 쓰기 대상은 절차형 블록까지 재귀로 본다 — 블록 안의 UPDATE 대상이
    // 부모 문장의 visit_relations에서 reads로 오인되지 않게 미리 다 알아야 한다.
    let (write_targets, cte_writes) = split_write_targets(stmt, rules);
    for message in alias_case_messages(stmt, rules) {
        cte_target::push_diagnostic(&mut parsed.diagnostics, &message);
        parsed.partial = true;
    }
    for write in cte_writes {
        if !parsed.unsettles(&write.target, || NameUse::Object)
            && !parsed.cte_writes.contains(&write)
        {
            parsed.cte_writes.push(write);
        }
    }
    let qualified_writes = qualified_write_targets(stmt, rules);
    for target in &qualified_writes {
        if !parsed.qualified_writes.contains(target) {
            parsed.qualified_writes.push(target.clone());
        }
    }
    for target in write_targets {
        if own_target.as_ref() != Some(&target) {
            parsed.record_relation(EdgeKind::Writes, target);
        }
    }
    body_relations::collect_reads(stmt, parsed, rules);
    let mut changes_path = sets_search_path(stmt, rules);
    let _ = visit_expressions(stmt, |e| {
        let certain = sequences::sequence_use(rules.folding, e, parsed.path_changed);
        if certain.is_none() {
            if let Some(sequences::SequenceUse::Named(schema, name)) =
                sequences::sequence_use(rules.folding, e, true)
            {
                let target = (schema, name);
                if !parsed.shadowed_sequences.contains(&target) {
                    parsed.shadowed_sequences.push(target);
                }
            }
        }
        if let Some(used) = certain {
            match sequences::aliased_sequence(stmt, rules.folding, e, &used) {
                Some(aliased) => {
                    if !parsed.aliased_sequences.contains(&aliased) {
                        parsed.aliased_sequences.push(aliased);
                    }
                }
                None => parsed.record_sequence(used),
            }
            // 같은 인자 수를 받는 사용자 `nextval`이 있으면 어느 쪽인지 모른다. 그 후보를 함께 남긴다.
            if let Expr::Function(function) = e {
                if !sequences::is_rewritten(e) {
                    parsed.record_function(&function.name, call_arguments(function), rules);
                }
            }
            return ControlFlow::<()>::Continue(());
        }
        changes_path |= sets_search_path_by_function(e, rules);
        match e {
            Expr::CompoundIdentifier(parts) => {
                if parts.len() == 2 {
                    let q = parts[0].value.to_ascii_lowercase();
                    let col = rules.folding.ident(&parts[1]);
                    if (q == "new" || q == "old") && !parsed.fired_columns.contains(&col) {
                        parsed.fired_columns.push(col);
                    }
                }
            }
            Expr::CompoundFieldAccess { root, access_chain } => {
                if let (
                    Expr::Value(value),
                    [sqlparser::ast::AccessExpr::Dot(Expr::Identifier(column))],
                ) = (root.as_ref(), access_chain.as_slice())
                {
                    if let sqlparser::ast::Value::Placeholder(pseudo) = &value.value {
                        let pseudo = pseudo.trim_start_matches(':');
                        let column = rules.folding.ident(column);
                        if (pseudo.eq_ignore_ascii_case("new")
                            || pseudo.eq_ignore_ascii_case("old"))
                            && !parsed.fired_columns.contains(&column)
                        {
                            parsed.fired_columns.push(column);
                        }
                    }
                }
            }
            // 몸체 안의 함수 호출 — 내장 함수는 routine이 아니라 걸러야
            // count() 같은 호출이 "카탈로그에 없음" 노이즈를 만들지 않는다.
            Expr::Function(f) => {
                // SQLite RAISE는 trigger 전용 구문이다. visitor는 계속 내려가므로
                // 오류 메시지의 서브쿼리·사용자 함수·NEW/OLD 읽기는 그대로 남는다.
                if rules.sqlite_trigger && sqlite::raise_action(f).is_some() {
                    return ControlFlow::<()>::Continue(());
                }
                parsed.record_function(&f.name, call_arguments(f), rules);
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    // CALL proc(...) 문장 — sqlparser가 파싱하는 방언이면 여기 잡힌다.
    if let Statement::Call(call) = stmt {
        let postgres = rules.folding == identifiers::Folding::AsciiLower;
        let arguments = postgres.then(|| call_arguments(call));
        if !parsed.record_qualified_call(&call.name, rules) {
            parsed.record_call(object_name_parts(&call.name), arguments);
        }
    }
    parsed.local_relations.extend(own_target);
    parsed.path_changed |= changes_path;
}

/// 문장이 새로 만드는 relation의 이름 노드 — `CREATE TABLE`·`SELECT … INTO`.
///
/// 이름을 적는 자리일 뿐 읽기가 아니다. 같은 철자를 문장 전체에서 빼면 `CREATE TEMP TABLE t AS SELECT *
/// FROM t`가 아직 가려지지 않은 실제 `t`를 읽는다는 사실까지 사라지므로 노드로 가린다.
fn created_relation(stmt: &Statement) -> Option<&ObjectName> {
    match stmt {
        Statement::CreateTable(create) => Some(&create.name),
        _ => select_into(stmt).map(|into| &into.name),
    }
}

/// 문장이 만드는 임시 relation의 이름 — `CREATE TEMP TABLE`·`CREATE TABLE #t`·`SELECT … INTO #t`.
fn local_declaration(stmt: &Statement, mssql: bool) -> Option<&ObjectName> {
    let (name, temporary) = match stmt {
        Statement::CreateTable(create) => (&create.name, create.temporary),
        _ => {
            let into = select_into(stmt)?;
            (&into.name, into.temporary)
        }
    };
    (temporary || (mssql && ddl::is_hash_name(name))).then_some(name)
}

/// 호출에 적은 인자들이다.
fn call_arguments(function: &sqlparser::ast::Function) -> builtins::CallArguments {
    builtins::CallArguments::of(&function.name, &function.args)
}

/// 내장 함수가 아닌 함수 이름이면 호출 대상이다. 인용 이름과, 시스템 스키마가 아닌 스키마로 한정한
/// 이름은 내장 함수 목록으로 거르지 않는다 — `app.generate_series(1)`은 `app`의 사용자 함수다.
fn user_routine_call(name: &ObjectName, rules: CollectRules) -> Option<(Option<String>, String)> {
    let target = object_name_parts(name);
    // PostgreSQL의 `"generate_series"`는 인용하지 않은 이름과 같은 이름이다.
    let quoted = name
        .0
        .last()
        .and_then(|part| part.as_ident())
        .is_some_and(|ident| {
            ident.quote_style.is_some()
                && (rules.folding != identifiers::Folding::AsciiLower
                    || rules.folding.fold(&ident.value) != ident.value)
        });
    let user_schema = target
        .0
        .as_deref()
        .is_some_and(|schema| !builtins::is_builtin_schema(rules.folding, rules.mssql, schema));
    let user = quoted || user_schema || !builtins::is_builtin_name(rules.folding, &target.1);
    (!target.1.is_empty() && user).then_some(target)
}

/// FROM 절의 테이블 함수 호출이면 그 이름과 인자들이다.
///
/// `FROM f(1)`·`LATERAL f(x)`·`CROSS APPLY dbo.fn(x)`는 관계가 아니라 routine을 부른다. T-SQL의 옛
/// 테이블 힌트 `FROM t (NOLOCK)`도 같은 AST라 인자가 모두 힌트 이름이면 테이블로 본다.
fn table_function(
    factor: &TableFactor,
    mssql: bool,
) -> Option<(&ObjectName, builtins::CallArguments)> {
    let read = builtins::CallArguments::listed;
    match factor {
        TableFactor::Table {
            name,
            args: Some(arguments),
            ..
        } if !(mssql && is_table_hint_list(&arguments.args)) => {
            Some((name, read(name, &arguments.args)))
        }
        TableFactor::Function { name, args, .. } => Some((name, read(name, args))),
        _ => None,
    }
}

/// T-SQL 테이블 힌트만 담은 인자 목록인가.
fn is_table_hint_list(arguments: &[sqlparser::ast::FunctionArg]) -> bool {
    use sqlparser::ast::{FunctionArg, FunctionArgExpr};
    !arguments.is_empty()
        && arguments.iter().all(|argument| {
            matches!(argument, FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(hint)))
            if matches!(
                hint.value.to_ascii_uppercase().as_str(),
                "NOLOCK" | "READUNCOMMITTED" | "READCOMMITTED" | "READCOMMITTEDLOCK"
                    | "REPEATABLEREAD" | "SERIALIZABLE" | "HOLDLOCK" | "ROWLOCK" | "PAGLOCK"
                    | "TABLOCK" | "TABLOCKX" | "UPDLOCK" | "XLOCK" | "READPAST" | "NOWAIT"
                    | "NOEXPAND" | "SNAPSHOT"
            ))
        })
}

/// 한 부분 이름의 관계를 하나라도 가리키는 문장인가.
fn names_unqualified_relation(stmt: &Statement) -> bool {
    let copied = [copy_from_table(stmt), copy_to_table(stmt)];
    copied.into_iter().flatten().any(|name| name.0.len() == 1)
        || sqlparser::ast::visit_relations(stmt, |name| {
            if name.0.len() == 1 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
}

/// PostgreSQL `SET [LOCAL|SESSION] search_path …` 문장인가.
fn sets_search_path(stmt: &Statement, rules: CollectRules) -> bool {
    use sqlparser::ast::Set;
    let is_path = |variable: &ObjectName| {
        single_ident(variable).is_some_and(|name| name.eq_ignore_ascii_case("search_path"))
    };
    rules.folding == identifiers::Folding::AsciiLower
        && match stmt {
            Statement::Set(Set::SingleAssignment { variable, .. }) => is_path(variable),
            Statement::Set(Set::MultipleAssignments { assignments }) => assignments
                .iter()
                .any(|assignment| is_path(&assignment.name)),
            _ => false,
        }
}

/// `set_config('search_path', …)` 호출인가. 설정 이름이 리터럴이 아니면 경로일 수 있다고 본다.
fn sets_search_path_by_function(expr: &Expr, rules: CollectRules) -> bool {
    let Expr::Function(function) = expr else {
        return false;
    };
    rules.folding == identifiers::Folding::AsciiLower
        && object_name_parts(&function.name).1 == "set_config"
        && sequences::literal_argument(&function.args)
            .is_none_or(|setting| setting.sql_trim().eq_ignore_ascii_case("search_path"))
}

/// 절차형 블록(IF/WHILE/CASE) 안의 문장을 nested_statements와 같은 순서로 옮겨 꺼낸다.
///
/// 도매 파싱이 성공해도 DML·CALL이 블록 안에 중첩돼 있어, 내려가지 않으면 writes가
/// reads로 오분류되고 CALL이 조용히 빠진다. 관계·식 수확은 visitor가 이미 트리 전체를
/// 보지만, 쓰기 대상과 DML 효과는 문장마다 모아야 한다.
fn into_nested_statements(stmt: Statement) -> Vec<Statement> {
    use sqlparser::ast::ConditionalStatements;
    let blocks: Vec<sqlparser::ast::ConditionalStatementBlock> = match stmt {
        Statement::If(s) => std::iter::once(s.if_block)
            .chain(s.elseif_blocks)
            .chain(s.else_block)
            .collect(),
        Statement::While(s) => vec![s.while_block],
        Statement::Case(s) => s.when_blocks.into_iter().chain(s.else_block).collect(),
        _ => return Vec::new(),
    };
    blocks
        .into_iter()
        .flat_map(|block| match block.conditional_statements {
            ConditionalStatements::Sequence { statements } => statements,
            ConditionalStatements::BeginEnd(block) => block.statements,
        })
        .collect()
}

fn is_column_dml_statement(stmt: &Statement) -> bool {
    if let Statement::Query(query) = stmt {
        if let Some(dml) = query_dml_statement(query) {
            return is_column_dml_statement(dml);
        }
    }
    matches!(
        stmt,
        Statement::Insert(_)
            | Statement::Update { .. }
            | Statement::Merge { .. }
            | Statement::CreateTable(sqlparser::ast::CreateTable { query: Some(_), .. })
            | Statement::Copy {
                source: CopySource::Table { .. },
                ..
            }
    ) || select_into(stmt).is_some()
}

/// 컬럼 분석기(`DmlAnalyzer`)로 보낼 문장인가.
///
/// 컬럼 DML에 더해, 앞에 WITH가 붙은 DELETE도 보낸다 — CTE 몸체가 읽는 컬럼은 사실이고, 읽기
/// 경로로 보내던 때에도 남았다. DELETE 자체는 컬럼 DML이 아니므로 절차형 블록 판정
/// (`SG_DML_CONTROL_FLOW`)에는 WITH 없는 DELETE처럼 세지 않는다.
fn retains_for_column_analysis(stmt: &Statement, mssql: bool) -> bool {
    is_column_dml_statement(stmt)
        || matches!(stmt, Statement::Query(query)
            if query.with.is_some() && query_dml_statement(query).is_some())
        // 질의 없는 임시 테이블도 같은 이름의 실제 테이블을 가리므로 컬럼 분석이 순서를 알아야 한다.
        || matches!(stmt, Statement::CreateTable(create) if create.query.is_none())
            && local_declaration(stmt, mssql).is_some()
}

/// `WITH … INSERT|UPDATE|DELETE …`의 DML 문장이다.
///
/// sqlparser는 앞에 WITH가 붙은 DML을 `Statement::Query`로 감싸고 DML을 그 몸체
/// (`SetExpr::Insert`·`Update`·`Delete`)에 둔다. 이 모양을 SELECT로 보면 쓰기 대상이
/// 읽기 전용 경로로 가서 `writes` 간선이 빠진다.
fn query_dml_statement(query: &sqlparser::ast::Query) -> Option<&Statement> {
    use sqlparser::ast::SetExpr;
    match query.body.as_ref() {
        SetExpr::Insert(dml) | SetExpr::Update(dml) | SetExpr::Delete(dml) => Some(dml),
        _ => None,
    }
}

fn select_into(stmt: &Statement) -> Option<&sqlparser::ast::SelectInto> {
    let Statement::Query(query) = stmt else {
        return None;
    };
    query_select_into(query)
}

/// 집합 질의의 목적지는 첫 SELECT에 선언되며 값의 원천은 전체 질의에서 구한다.
fn query_select_into(query: &sqlparser::ast::Query) -> Option<&sqlparser::ast::SelectInto> {
    let mut body = query.body.as_ref();
    loop {
        match body {
            sqlparser::ast::SetExpr::Select(select) => return select.into.as_ref(),
            sqlparser::ast::SetExpr::SetOperation { left, .. } => body = left.as_ref(),
            sqlparser::ast::SetExpr::Query(query) => body = query.body.as_ref(),
            _ => return None,
        }
    }
}

fn is_sqlserver_transition_relation(relation: &(Option<String>, String)) -> bool {
    relation.0.is_none()
        && (relation.1.eq_ignore_ascii_case("inserted")
            || relation.1.eq_ignore_ascii_case("deleted"))
}

/// 절차형 블록(IF/ELSEIF/ELSE, WHILE, CASE) 안에 중첩된 문장들.
/// T-SQL 몸체는 도매 파싱이 성공해도 DML이 블록 안에 들어간다.
fn nested_statements(stmt: &Statement) -> Vec<&Statement> {
    match stmt {
        Statement::If(s) => std::iter::once(&s.if_block)
            .chain(s.elseif_blocks.iter())
            .chain(s.else_block.iter())
            .flat_map(|b| b.statements().iter())
            .collect(),
        Statement::While(s) => s.while_block.statements().iter().collect(),
        Statement::Case(s) => s
            .when_blocks
            .iter()
            .chain(s.else_block.iter())
            .flat_map(|b| b.statements().iter())
            .collect(),
        _ => vec![],
    }
}

/// 한 문장의 표면 쓰기 대상 — 중첩 블록은 write_targets가 본다.
///
/// 두 부분 이하의 이름만 돌려준다. 데이터베이스까지 한정한 세 부분 대상은
/// `qualified_write_targets`가 따로 모은다.
fn write_targets_shallow(stmt: &Statement, rules: CollectRules) -> Vec<(Option<String>, String)> {
    if let Some(view) = inline_view_target(stmt, rules) {
        return view
            .base
            .and_then(relation_name_parts)
            .into_iter()
            .collect();
    }
    match stmt {
        Statement::Truncate { table_names, .. } => table_names
            .iter()
            .filter_map(|target| relation_name_parts(&target.name))
            .collect(),
        Statement::Update { table, from, .. } => {
            let tables: &[TableWithJoins] = from
                .as_ref()
                .map(|from| match from {
                    UpdateTableFromKind::BeforeSet(tables)
                    | UpdateTableFromKind::AfterSet(tables) => tables.as_slice(),
                })
                .unwrap_or(&[]);
            // 별칭이 가리키는 FROM 관계가 세 부분 이름이면 여기서는 대상이 없다 — 별칭 철자로
            // 되돌아가면 없는 관계 `s.c`를 쓰는 거짓 간선·한계가 된다.
            table_factor_name(
                promoted_update_factor(&table.relation, tables).unwrap_or(&table.relation),
            )
            .into_iter()
            .collect()
        }
        Statement::Merge { table, .. } => table_factor_name(table).into_iter().collect(),
        Statement::Insert(insert) => match &insert.table {
            TableObject::TableName(name) => relation_name_parts(name).into_iter().collect(),
            _ => vec![],
        },
        Statement::Copy { .. } => copy_from_table(stmt)
            .and_then(relation_name_parts)
            .into_iter()
            .collect(),
        Statement::CreateTable(create) if create.query.is_some() => {
            relation_name_parts(&create.name).into_iter().collect()
        }
        Statement::Query(_) => select_into(stmt)
            .and_then(|into| relation_name_parts(&into.name))
            .into_iter()
            .collect(),
        Statement::Delete(delete) => delete_target_names(delete, rules)
            .into_iter()
            .filter_map(relation_name_parts)
            .collect(),
        _ => ddl::written_relations(stmt, rules.mssql)
            .into_iter()
            .filter_map(relation_name_parts)
            .collect(),
    }
}

/// 인라인 뷰를 대상으로 하는 DML(`UPDATE (SELECT … FROM t) SET …`)의 대상이다.
struct InlineViewTarget<'a> {
    /// 뷰의 관계가 하나뿐이면 그 이름 — 실제로 바뀌는 관계다. 여럿이면 어느 쪽인지 문서로 알 수 없다.
    base: Option<&'a ObjectName>,
}

/// UPDATE·DELETE·MERGE의 대상 자리가 인라인 뷰면 그 대상이다.
///
/// MySQL의 `UPDATE (SELECT …) d JOIN t … SET t.a = d.a`처럼 조인이 붙으면 파생 테이블이 아니라 옆의 관계를 바꿀 수
/// 있고, MySQL의 파생 테이블은 바꿀 수 없으므로 기저 관계로 올리지 않는다.
fn inline_view_target(stmt: &Statement, rules: CollectRules) -> Option<InlineViewTarget<'_>> {
    let (factor, joined) = match stmt {
        Statement::Update { table, .. } => (&table.relation, !table.joins.is_empty()),
        Statement::Merge { table, .. } => (table, false),
        Statement::Delete(delete) if delete.tables.is_empty() => {
            let (sqlparser::ast::FromTable::WithFromKeyword(tables)
            | sqlparser::ast::FromTable::WithoutKeyword(tables)) = &delete.from;
            let table = tables.first()?;
            (&table.relation, !table.joins.is_empty())
        }
        _ => return None,
    };
    matches!(factor, TableFactor::Derived { .. }).then(|| InlineViewTarget {
        base: inline_view_base(factor).filter(|_| !joined && !rules.mysql),
    })
}

/// 인라인 뷰가 읽는 관계가 테이블 하나뿐이면 그 이름이다. 중첩한 인라인 뷰는 따라 내려간다.
fn inline_view_base(factor: &TableFactor) -> Option<&ObjectName> {
    let query = match factor {
        TableFactor::Table {
            name, args: None, ..
        } => return Some(name),
        TableFactor::Derived { subquery, .. } => subquery,
        _ => return None,
    };
    let sqlparser::ast::SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    match select.from.as_slice() {
        [table] if query.with.is_none() && table.joins.is_empty() => {
            inline_view_base(&table.relation)
        }
        _ => None,
    }
}

/// DELETE가 행을 지우는 관계의 이름이다.
///
/// `DELETE FROM t`는 FROM 절이 대상이다. FROM 앞에 대상 목록이 있는 다중 테이블 DELETE
/// (`DELETE c FROM audit c JOIN orders o …`, MySQL·SQL Server)에서 목록의 이름은 FROM 절 관계를
/// 가리키는 참조다 — SQL Server 문서의 *table_alias*는 "The alias specified in the FROM
/// table_source clause representing the table or view from which the rows are to be deleted"이고,
/// mysql-server 8.0 `Query_block::add_table_to_list`는 그 목록(`TL_OPTION_ALIAS`)을 CTE로 찾지
/// 않는다("those are only references into the FROM list, and any CTEs referenced by the aliases will
/// be resolved when we later resolve the FROM list"). 그래서 `UPDATE` 승격(`promoted_update_factor`)
/// 처럼 FROM 절의 별칭이 가리키는 관계로 먼저 바꾸고, 그 관계 이름으로 CTE 이름 판정을 한다.
///
/// MySQL·MariaDB의 `DELETE FROM c USING audit c …`도 같은 다중 테이블 DELETE다(mysql-server 8.0
/// `sql_yacc.yy`의 `FROM table_alias_ref_list USING table_reference_list`). FROM 목록은 USING
/// 관계를 가리키므로 같은 규칙으로 USING의 별칭을 푼다. PostgreSQL의 FROM은 삭제할 테이블 자체이고
/// USING에 같은 이름의 별칭을 두면 "table name … specified more than once" 오류라 풀지 않는다.
///
/// 이름은 부분으로 나누지 않고 돌려준다. 데이터베이스까지 한정한 대상(`DELETE FROM app.dbo.audit`,
/// `DELETE c FROM app.dbo.audit c …`)도 대상으로 남아 `qualified_write_targets`가 쓰기로 모은다.
fn delete_target_names(delete: &sqlparser::ast::Delete, rules: CollectRules) -> Vec<&ObjectName> {
    let resolutions = delete_target_resolutions(delete, rules);
    // 대상 하나라도 MySQL이 거절하면(`ER_UNKNOWN_TABLE`) 문장 전체가 실행되지 않는다 — 다른 대상에도
    // 쓰지 않는다.
    if resolutions
        .iter()
        .any(|(_, resolution)| resolution.relation.is_none())
    {
        return Vec::new();
    }
    resolutions
        .into_iter()
        .filter_map(|(_, resolution)| resolution.relation)
        .collect()
}

/// MySQL이 거절해 실행되지 않는 DELETE인가 — 대상 하나라도 대소문자를 구분하는 규칙에서 별칭과
/// 대소문자만 다르다(`resolve_delete_target`). 그 문장의 읽기도 일어나지 않는다(`body_relations`).
fn is_rejected_delete(stmt: &Statement, rules: CollectRules) -> bool {
    matches!(stmt, Statement::Delete(delete)
        if delete_target_resolutions(delete, rules)
            .iter()
            .any(|(_, resolution)| resolution.relation.is_none()))
}

/// DELETE 대상 하나를 별칭으로 푼 결과다.
#[derive(Clone, Copy)]
struct TargetResolution<'a> {
    /// 행을 지우는 관계. MySQL이 그 대상을 거절해(`ER_UNKNOWN_TABLE`) 쓰기가 없으면 `None`이다.
    relation: Option<&'a ObjectName>,
    /// 대소문자만 다른 별칭으로 맞았으면 그 별칭 철자다.
    case_only_alias: Option<&'a str>,
}

impl<'a> TargetResolution<'a> {
    /// 별칭으로 풀지 않은 대상 — 적힌 이름 그대로의 관계다.
    fn named(target: &'a ObjectName) -> Self {
        Self {
            relation: Some(target),
            case_only_alias: None,
        }
    }
}

/// DELETE 대상마다 적힌 이름과 그 풀이다(`delete_target_names`의 근거).
fn delete_target_resolutions<'a>(
    delete: &'a sqlparser::ast::Delete,
    rules: CollectRules,
) -> Vec<(&'a ObjectName, TargetResolution<'a>)> {
    let from: &[TableWithJoins] = match &delete.from {
        sqlparser::ast::FromTable::WithFromKeyword(tables)
        | sqlparser::ast::FromTable::WithoutKeyword(tables) => tables,
    };
    if !delete.tables.is_empty() {
        return delete
            .tables
            .iter()
            .map(|target| (target, resolve_delete_target(target, from, rules)))
            .collect();
    }
    let using = delete.using.as_deref().filter(|_| rules.mysql);
    from.iter()
        .filter_map(|twj| match (&twj.relation, using) {
            (
                TableFactor::Table {
                    name, alias: None, ..
                },
                Some(using),
            ) => Some((name, resolve_delete_target(name, using, rules))),
            (TableFactor::Table { name, .. }, _) => Some((name, TargetResolution::named(name))),
            _ => None,
        })
        .collect()
}

/// 다중 테이블 DELETE의 대상 이름 하나를 `tables`(조인한 관계 포함)의 별칭으로 푼다.
///
/// 정확한 철자의 별칭이면 그 관계다. 대소문자만 다른 별칭과만 맞으면 문서의 규칙을 따른다 — MySQL은
/// 대상과 FROM/USING 항목을 `table_alias_charset`으로 비교하고(mysql-server 8.0 `parse_tree_nodes.cc`
/// `multi_delete_table_match`, 별칭이 있는 항목은 별칭으로만, 없는 항목은 테이블 이름으로), 그 charset은
/// `lower_case_table_names`=0이면 `my_charset_bin`, 아니면 `my_charset_utf8mb3_tolower_ci`다(`mysqld.cc`).
/// 그래서 대소문자를 구분하는 규칙에서는 정확히 같은 이름의 별칭 없는 항목만 대상이 되고, 그런 항목이
/// 없으면 문장이 `ER_UNKNOWN_TABLE`로 실패해 쓰기가 없다 — 카탈로그에 그 철자의 테이블(`C`)이 있어도
/// 그 테이블에 쓰지 않는다. 대소문자를 무시하거나 규칙을 모르면 별칭의 관계로 푼다(모르면 호출자가
/// 진단을 단다, `alias_case_messages`).
fn resolve_delete_target<'a>(
    target: &'a ObjectName,
    tables: &'a [TableWithJoins],
    rules: CollectRules,
) -> TargetResolution<'a> {
    let (Some(spelling), Some(hit)) = (single_ident(target), alias_target(target, tables)) else {
        return TargetResolution::named(target);
    };
    if hit.alias == spelling {
        return TargetResolution {
            relation: Some(hit.relation),
            case_only_alias: None,
        };
    }
    if rules.alias_case != cte_target::NameCase::Sensitive {
        return TargetResolution {
            relation: Some(hit.relation),
            case_only_alias: Some(hit.alias),
        };
    }
    if names_unaliased_table(tables, spelling) {
        return TargetResolution::named(target);
    }
    TargetResolution {
        relation: None,
        case_only_alias: Some(hit.alias),
    }
}

/// `tables`(조인한 관계 포함)에 별칭 없이 철자가 정확히 `name`인 한 부분짜리 관계가 있는가.
fn names_unaliased_table(tables: &[TableWithJoins], name: &str) -> bool {
    tables
        .iter()
        .flat_map(|twj| std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)))
        .any(|factor| {
            matches!(factor, TableFactor::Table { name: table, alias: None, .. }
                if single_ident(table) == Some(name))
        })
}

/// 대상 이름을 별칭으로 푼 결과다.
#[derive(Clone, Copy)]
struct AliasHit<'a> {
    /// 별칭이 가리키는 관계 이름.
    relation: &'a ObjectName,
    /// 선언된 별칭 철자. 대상 철자와 다르면 대소문자만 다르다.
    alias: &'a str,
}

/// 한 부분짜리 대상 이름이 `tables`(조인한 관계 포함)에서 별칭으로 선언된 물리 관계를 가리키면
/// 그 관계다(정확한 철자 우선, 없으면 ASCII 대소문자 무시).
fn alias_target<'a>(target: &ObjectName, tables: &'a [TableWithJoins]) -> Option<AliasHit<'a>> {
    let factors = tables.iter().flat_map(|twj| {
        std::iter::once(&twj.relation).chain(twj.joins.iter().map(|join| &join.relation))
    });
    aliased_relation(single_ident(target)?, factors)
}

/// DELETE 대상이 대소문자만 다른 별칭과 맞을 때, 문서가 대소문자 무시를 증명하지 않으면 남기는 진단
/// 문구다.
///
/// 규칙을 모르면 쓰기 간선은 이전처럼 남기되 `complete`를 주장하지 않는다. MySQL
/// `lower_case_table_names`=0이면 그 문장은 실패하므로 쓰기 간선이 없고, 그 사실을 진단에 적는다.
fn alias_case_messages(stmt: &Statement, rules: CollectRules) -> Vec<String> {
    if rules.alias_case == cte_target::NameCase::Insensitive {
        return Vec::new();
    }
    let mut messages = Vec::new();
    let _ = visit_statements(stmt, |statement| {
        let Statement::Delete(delete) = statement else {
            return ControlFlow::<()>::Continue(());
        };
        for (target, resolution) in delete_target_resolutions(delete, rules) {
            let (Some(alias), Some(spelling)) = (resolution.case_only_alias, single_ident(target))
            else {
                continue;
            };
            let (target, alias) = (
                cte_target::printable(spelling),
                cte_target::printable(alias),
            );
            messages.push(match resolution.relation {
                Some(_) => format!(
                    "DML target '{target}' names the alias '{alias}' only if letter case is ignored, and the document does not prove the alias case rule; the write edge to the aliased relation is kept"
                ),
                None => format!(
                    "DML target '{target}' matches the alias '{alias}' only by letter case; MySQL compares them byte for byte when lower_case_table_names is 0 and rejects the whole statement (ER_UNKNOWN_TABLE), so none of its writes or reads are recorded"
                ),
            });
        }
        ControlFlow::<()>::Continue(())
    });
    messages
}

/// 한 부분짜리 이름의 식별자 철자다.
fn single_ident(name: &ObjectName) -> Option<&str> {
    let [part] = name.0.as_slice() else {
        return None;
    };
    Some(part.as_ident()?.value.as_str())
}

/// `alias`로 선언된 물리 관계가 `factors` 가운데 하나뿐이면 그 관계와 선언된 별칭 철자다.
///
/// 철자가 정확히 같은 별칭을 먼저 찾는다. 별칭의 대소문자를 구분하는 설정에서는 `c`와 `C`가 다른
/// 별칭이고, 무시하는 설정에서는 둘을 함께 선언할 수 없다(오류). 그래서 정확한 철자가 하나면 그
/// 관계가 어느 설정에서나 맞다. 정확한 철자가 없으면 ASCII 대소문자만 다른 별칭을 돌려주고, 그
/// 풀이를 쓸지는 호출자가 문서의 규칙으로 정한다(`resolve_delete_target`). 이름을 부분으로 나누지
/// 않는다 — 별칭이 세 부분 이름의 관계를 가리켜도 후보에서 빠지지 않아야 별칭 철자를 관계 이름으로
/// 오인하지 않는다.
fn aliased_relation<'a>(
    alias: &str,
    factors: impl Iterator<Item = &'a TableFactor>,
) -> Option<AliasHit<'a>> {
    let declared: Vec<AliasHit<'a>> = factors
        .filter_map(|factor| match factor {
            TableFactor::Table {
                name,
                alias: Some(declared),
                args: None,
                ..
            } if declared.name.value.eq_ignore_ascii_case(alias) => Some(AliasHit {
                relation: name,
                alias: declared.name.value.as_str(),
            }),
            _ => None,
        })
        .collect();
    let exact: Vec<AliasHit<'a>> = declared
        .iter()
        .copied()
        .filter(|hit| hit.alias == alias)
        .collect();
    let candidates = if exact.is_empty() { declared } else { exact };
    match candidates.as_slice() {
        [hit] => Some(*hit),
        _ => None,
    }
}

/// 한 문장에서 읽기로 세지 않을 관계 이름이다 — 쓰기 대상과, `UPDATE c … FROM audit c`의 `c`.
fn read_exclusions(
    stmt: &Statement,
    write_targets: &[(Option<String>, String)],
    rules: CollectRules,
) -> Vec<(Option<String>, String)> {
    // 만드는 관계는 이름 노드로 가린다(`created_relation`). 원천의 같은 이름은 실제 읽기다. 인라인 뷰 대상도
    // 뷰의 질의가 그 관계를 읽는다.
    if created_relation(stmt).is_some() || inline_view_target(stmt, rules).is_some() {
        return Vec::new();
    }
    let mut exclusions = write_targets.to_vec();
    if let Statement::Update { table, .. } = stmt {
        if let Some(target) = table_factor_name(&table.relation) {
            if !exclusions.contains(&target) {
                exclusions.push(target);
            }
        }
    }
    exclusions
}

/// MySQL `DELETE FROM c USING audit c …`의 FROM 목록 이름 자리다.
///
/// visitor가 그 자리를 관계로 방문하지만 실제로는 USING 관계를 가리키는 참조라, 읽기로 세면 없는
/// 관계 `s.c`가 된다. 같은 철자를 문장 전체에서 빼면 하위 질의가 실제 테이블 `c`를 읽는 것까지
/// 지워지므로, 그 이름 노드의 주소만 돌려준다.
fn using_alias_references(stmt: &Statement, rules: CollectRules) -> Vec<*const ObjectName> {
    let Statement::Delete(delete) = stmt else {
        return Vec::new();
    };
    if !rules.mysql || delete.using.is_none() {
        return Vec::new();
    }
    match &delete.from {
        sqlparser::ast::FromTable::WithFromKeyword(tables)
        | sqlparser::ast::FromTable::WithoutKeyword(tables) => tables
            .iter()
            .filter_map(|twj| match &twj.relation {
                TableFactor::Table { name, .. } => Some(name as *const ObjectName),
                _ => None,
            })
            .collect(),
    }
}

/// 데이터베이스까지 한정한 세 부분 쓰기 대상이다(`app.dbo.audit`).
///
/// 관계 정점은 두 부분까지라, 수집한 데이터베이스를 가리키는지는 적용 단계
/// (`local_qualified_relation`)가 판정한다. 여기서 빠진 문장의 대상은 visitor가 관계로 방문해
/// 세 부분 읽기(`qualified_reads`)가 되므로, 쓰는 문장은 모두 여기 있어야 한다.
fn qualified_write_targets(stmt: &Statement, rules: CollectRules) -> Vec<ObjectName> {
    let mut names = Vec::new();
    match stmt {
        _ if inline_view_target(stmt, rules).is_some() => {
            names.extend(inline_view_target(stmt, rules).and_then(|view| view.base.cloned()))
        }
        Statement::Update { table, from, .. } => {
            let tables: &[TableWithJoins] = from
                .as_ref()
                .map(|from| match from {
                    UpdateTableFromKind::BeforeSet(tables)
                    | UpdateTableFromKind::AfterSet(tables) => tables.as_slice(),
                })
                .unwrap_or(&[]);
            if let Some(target) = promoted_update_factor(&table.relation, tables) {
                if let TableFactor::Table { name, .. } = target {
                    names.push(name.clone());
                }
            } else if let TableFactor::Table { name, .. } = &table.relation {
                names.push(name.clone());
            }
        }
        Statement::Merge {
            table: TableFactor::Table { name, .. },
            ..
        } => names.push(name.clone()),
        Statement::Insert(insert) => {
            if let TableObject::TableName(name) = &insert.table {
                names.push(name.clone());
            }
        }
        Statement::CreateTable(create) if create.query.is_some() => names.push(create.name.clone()),
        Statement::Query(query) => {
            // 앞에 WITH가 붙은 DML의 대상은 감싼 문장 안에 있다.
            if let Some(dml) = query_dml_statement(query) {
                return qualified_write_targets(dml, rules);
            }
            if let Some(into) = select_into(stmt) {
                names.push(into.name.clone());
            }
        }
        Statement::Copy { .. } => names.extend(copy_from_table(stmt).cloned()),
        Statement::Delete(delete) => {
            names.extend(delete_target_names(delete, rules).into_iter().cloned())
        }
        Statement::Truncate { table_names, .. } => {
            names.extend(table_names.iter().map(|target| target.name.clone()))
        }
        _ => names.extend(
            ddl::written_relations(stmt, rules.mssql)
                .into_iter()
                .cloned(),
        ),
    }
    names
        .into_iter()
        .filter(|name| name.0.iter().filter_map(|part| part.as_ident()).count() == 3)
        .collect()
}

/// `COPY t [(cols)] FROM …`의 적재 대상 테이블이다.
///
/// sqlparser의 visitor는 `CopySource::Table` 이름을 관계로 방문하지 않는다. 그래서
/// 쓰기 대상과 읽기 원본을 문장 모양에서 직접 꺼낸다. `COPY (query) TO`의 질의는
/// visitor가 그대로 내려가므로 여기서 다루지 않는다.
fn copy_from_table(stmt: &Statement) -> Option<&ObjectName> {
    match stmt {
        Statement::Copy {
            source: CopySource::Table { table_name, .. },
            to: false,
            ..
        } => Some(table_name),
        _ => None,
    }
}

/// `COPY t TO …`의 내보내기 원본 테이블이다. 테이블 원본만 읽기 대상이다.
fn copy_to_table(stmt: &Statement) -> Option<&ObjectName> {
    match stmt {
        Statement::Copy {
            source: CopySource::Table { table_name, .. },
            to: true,
            ..
        } => Some(table_name),
        _ => None,
    }
}

fn promoted_update_factor<'a>(
    target: &TableFactor,
    from: &'a [TableWithJoins],
) -> Option<&'a TableFactor> {
    let TableFactor::Table {
        name,
        alias: None,
        args: None,
        ..
    } = target
    else {
        return None;
    };
    let [target_name] = name.0.as_slice() else {
        return None;
    };
    let target_name = target_name.as_ident()?.value.as_str();
    let matches: Vec<_> = from
        .iter()
        .filter_map(|table| match &table.relation {
            factor @ TableFactor::Table {
                alias: Some(alias),
                args: None,
                ..
            } if alias.name.value.eq_ignore_ascii_case(target_name) => Some(factor),
            _ => None,
        })
        .collect();
    match matches.as_slice() {
        [target] => Some(*target),
        _ => None,
    }
}

/// TableFactor::Table이면 (스키마?, 테이블)을 돌린다.
fn table_factor_name(factor: &TableFactor) -> Option<(Option<String>, String)> {
    if let TableFactor::Table { name, .. } = factor {
        relation_name_parts(name)
    } else {
        None
    }
}

/// routine 이름 해석 결과 — 오버로드는 호출 정확도상 구분 못 하므로
/// 모호함을 숨기지 않고 별도로 보고한다. 모호하면 실제 후보 정점을 함께 돌려
/// 진단이 "어느 것 중 하나"를 잃지 않게 한다.
enum RoutineHit {
    One(VertexId),
    None,
    Ambiguous(Vec<VertexId>),
}

#[cfg(test)]
thread_local! {
    /// 이름 해석이 그래프 정점 전체를 훑은 횟수. 테스트 스레드마다 따로 센다.
    static VERTEX_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 이름 해석의 정점 전체 순회를 한 번 센다.
#[cfg(test)]
fn count_vertex_scan() {
    VERTEX_SCANS.with(|scans| scans.set(scans.get() + 1));
}

/// 현재 테스트 스레드의 정점 순회 횟수를 돌려주고 0으로 되돌린다.
#[cfg(test)]
fn take_vertex_scans() -> usize {
    VERTEX_SCANS.with(std::cell::Cell::take)
}

/// 테스트가 몸체 분석 작업량을 시간 대신 횟수로 확인하게 한다.
///
/// 이차 시간 회귀는 작은 입력에서 시간으로 잡히지 않고, 큰 입력의 시간 단언은 공유
/// 기계에서 불안정하다. 테스트마다 스레드가 따로라 thread_local이면 서로 섞이지 않는다.
#[cfg(test)]
mod work {
    use std::cell::Cell;

    thread_local! {
        static COMPARED_STATEMENTS: Cell<usize> = const { Cell::new(0) };
        static SEARCHED_BYTES: Cell<usize> = const { Cell::new(0) };
    }

    /// DML 문장 중복 확인에서 문장 전체를 비교한 횟수를 하나 더한다.
    pub(crate) fn compared_statement() {
        COMPARED_STATEMENTS.with(|count| count.set(count.get() + 1));
    }

    /// 현재 테스트 스레드의 문장 비교 횟수를 돌려주고 0으로 되돌린다.
    pub(crate) fn take_compared_statements() -> usize {
        COMPARED_STATEMENTS.with(Cell::take)
    }

    /// 닫는 인용 표식을 찾으며 훑은 바이트 수를 더한다.
    pub(crate) fn searched_bytes(bytes: usize) {
        SEARCHED_BYTES.with(|count| count.set(count.get() + bytes));
    }

    /// 현재 테스트 스레드에서 닫는 표식을 찾으며 훑은 바이트 수를 돌려주고 0으로 되돌린다.
    pub(crate) fn take_searched_bytes() -> usize {
        SEARCHED_BYTES.with(Cell::take)
    }
}

/// enrich 동안 고정된 정점 집합에서 이름 해석 후보를 찾는 색인.
///
/// parser는 정점을 추가하지 않고 간선만 더하므로 처음 조회할 때 만든 색인이
/// enrich 끝까지 유효하다. 참조마다 전체 정점을 훑던 해석을 키 조회로 바꾸되,
/// 후보 0개·1개·2개 이상을 None·One·Ambiguous로 가르는 규칙은 그대로 둔다.
/// 그래서 한 색인은 처음 조회한 그래프 하나에만 써야 한다.
#[derive(Default)]
pub(crate) struct VertexIndex {
    exact: OnceCell<RoutineIndex>,
    folded: OnceCell<RoutineIndex>,
    /// ASCII 대문자로 접은 id → 정점. ci 방언의 단일 후보 판정에 쓴다.
    folded_ids: OnceCell<BTreeMap<String, Vec<VertexId>>>,
}

impl VertexIndex {
    /// 정확 일치만 볼지, 대소문자 무시 단일 후보까지 볼지 정한 조회 방식.
    pub(crate) fn lookup(&self, ci: bool) -> Lookup<'_> {
        Lookup {
            index: self,
            ci,
            routine_ci: ci,
            schema_ci: ci,
        }
    }

    fn routines(&self, g: &Graph, ci: bool) -> &RoutineIndex {
        if ci {
            self.folded.get_or_init(|| RoutineIndex::new(g, fold_case))
        } else {
            self.exact
                .get_or_init(|| RoutineIndex::new(g, str::to_owned))
        }
    }

    fn folded_ids(&self, g: &Graph) -> &BTreeMap<String, Vec<VertexId>> {
        self.folded_ids.get_or_init(|| {
            #[cfg(test)]
            count_vertex_scan();
            let mut ids: BTreeMap<String, Vec<VertexId>> = BTreeMap::new();
            for vertex in g.vertices() {
                let key = fold_case(vertex.id.as_str());
                ids.entry(key).or_default().push(vertex.id.clone());
            }
            ids
        })
    }
}

/// routine 이름 해석 후보. 이름 키는 만들 때 준 규칙으로 접은 값이다.
#[derive(Default)]
struct RoutineIndex {
    /// (스키마, 표시 이름) → 함수·프로시저·패키지 정점.
    routines: BTreeMap<(String, String), Vec<VertexId>>,
    /// (패키지 id, 멤버 이름) → 함수·프로시저 정점. 패키지 id는 접지 않는다.
    members: BTreeMap<(VertexId, String), Vec<VertexId>>,
}

impl RoutineIndex {
    fn new(g: &Graph, fold: fn(&str) -> String) -> Self {
        #[cfg(test)]
        count_vertex_scan();
        let mut index = Self::default();
        for vertex in g.vertices() {
            if matches!(
                vertex.kind,
                VertexKind::Function | VertexKind::Procedure | VertexKind::Package
            ) {
                let key = (fold(&vertex.schema), fold(&vertex.name));
                index
                    .routines
                    .entry(key)
                    .or_default()
                    .push(vertex.id.clone());
            }
            if matches!(vertex.kind, VertexKind::Function | VertexKind::Procedure) {
                if let Some(package) = vertex.id.parent() {
                    let key = (package, fold(&vertex.name));
                    index
                        .members
                        .entry(key)
                        .or_default()
                        .push(vertex.id.clone());
                }
            }
        }
        index
    }
}

/// 이름 해석 방식과 그 색인. ci면 정확 일치가 없을 때 대소문자 무시 단일
/// 후보를 본다.
#[derive(Clone, Copy)]
pub(crate) struct Lookup<'a> {
    index: &'a VertexIndex,
    ci: bool,
    /// routine 이름 비교의 대소문자 무시 여부다. MySQL은 테이블 이름 규칙과 달리
    /// routine 이름을 항상 대소문자 무시로 비교한다.
    routine_ci: bool,
    /// 스키마(MySQL은 DB) 한정자의 대소문자 무시 여부다. routine 이름 규칙이 아니라
    /// 테이블 이름 규칙을 따른다 — MySQL lower_case_table_names=0이면 DB 이름은
    /// 대소문자를 구분한다. routine 조회로 바꿔도 바뀌지 않는다.
    schema_ci: bool,
}

impl Lookup<'_> {
    /// routine 이름을 대소문자 무시로 비교하는 방언이면 routine 해석에만 켠다.
    pub(crate) fn fold_routine_names(self, on: bool) -> Self {
        Lookup {
            routine_ci: self.routine_ci || on,
            ..self
        }
    }

    /// routine 정점·이름을 찾을 때의 조회 방식이다.
    fn for_routines(self) -> Self {
        Lookup {
            ci: self.routine_ci,
            ..self
        }
    }

    /// 이 조회 방식의 비교 규칙으로 이름 키를 만든다.
    fn key(&self, value: &str) -> String {
        if self.ci {
            fold_case(value)
        } else {
            value.to_owned()
        }
    }
}

/// ci 비교 `a == b || a.eq_ignore_ascii_case(b)`와 같은 동치류를 만드는 키.
fn fold_case(value: &str) -> String {
    value.to_ascii_uppercase()
}

/// 후보 수로 routine 해석 결과를 정한다 — 둘 이상이면 추측하지 않는다.
fn routine_hit(candidates: Option<&Vec<VertexId>>) -> RoutineHit {
    match candidates.map(Vec::as_slice).unwrap_or_default() {
        [] => RoutineHit::None,
        [only] => RoutineHit::One(only.clone()),
        many => RoutineHit::Ambiguous(many.to_vec()),
    }
}

/// 멤버 정점 id를 찾는다 — document_to_graph가 이름 충돌을 `name@kind`로
/// 분리하므로, 평범한 id에 우리 kind가 없으면 접미사 id를 시도한다.
/// 못 찾으면 None — 유령 id로 간선을 만들지 않는다.
fn resolve_member(
    g: &Graph,
    schema: &str,
    obj: &str,
    name: &str,
    kind: VertexKind,
    suffix: &str,
    lookup: Lookup<'_>,
) -> Option<VertexId> {
    resolve_renamed(g, VertexId::member(schema, obj, name), kind, suffix, lookup)
}

fn resolve_routine_vertex(
    g: &Graph,
    schema: &str,
    routine: &RoutineDoc,
    kind: VertexKind,
    suffix: &str,
    lookup: Lookup<'_>,
) -> Option<VertexId> {
    resolve_renamed(
        g,
        VertexId::routine(
            schema,
            routine.member_of.as_deref(),
            &routine.name,
            routine.signature.as_deref(),
        ),
        kind,
        suffix,
        lookup,
    )
}

/// 객체 레벨 정점(routine 등)을 같은 규칙으로 찾는다.
fn resolve_object(
    g: &Graph,
    schema: &str,
    name: &str,
    kind: VertexKind,
    suffix: &str,
    lookup: Lookup<'_>,
) -> Option<VertexId> {
    resolve_renamed(g, VertexId::object(schema, name), kind, suffix, lookup)
}

/// base id가 다른 kind에게 점유됐으면 `base@suffix`를 시도한다 —
/// graph.rs의 resolve_collision과 같은 명명 규칙을 공유해야 한다.
fn resolve_renamed(
    g: &Graph,
    base: VertexId,
    kind: VertexKind,
    suffix: &str,
    lookup: Lookup<'_>,
) -> Option<VertexId> {
    let renamed = VertexId::from_raw(&format!("{}@{suffix}", base.as_str()));
    [base, renamed]
        .into_iter()
        .filter_map(|id| vertex_hit(g, &id, lookup))
        .find(|id| g.vertex(id).map(|v| v.kind == kind).unwrap_or(false))
}

/// 정점 조회 — 정확 일치가 없을 때 ci가 켜져 있으면 대소문자 무시 단일 후보를
/// 찾는다. Oracle의 미인용 식별자는 대문자로 접혀 몸체의 `orders`와 카탈로그의
/// `ORDERS`가 같은 대상이지만, 대소문자만 다른 두 객체가 있으면 어느 쪽인지
/// 추측할 수 없어 None을 돌려 유령 간선을 막는다.
fn vertex_hit(g: &Graph, id: &VertexId, lookup: Lookup<'_>) -> Option<VertexId> {
    if g.vertex(id).is_some() {
        return Some(id.clone());
    }
    if !lookup.ci {
        return None;
    }
    match lookup.index.folded_ids(g).get(&fold_case(id.as_str())) {
        Some(hits) if hits.len() == 1 => Some(hits[0].clone()),
        _ => None,
    }
}

/// 관계로 읽거나 쓸 수 있는 정점만 찾는다.
///
/// 인자 없는 함수 `s.t()`와 타입의 정점 id도 `s.t`다. 종류를 보지 않으면 함수가 뒤 스키마의 테이블을
/// 가리고, 함수 정점에 `writes`가 걸린다.
fn relation_hit(g: &Graph, id: &VertexId, lookup: Lookup<'_>) -> Option<VertexId> {
    let relation = |id: &VertexId| g.vertex(id).is_some_and(|vertex| is_relation(vertex.kind));
    if relation(id) {
        return Some(id.clone());
    }
    if !lookup.ci {
        return None;
    }
    let mut hits = lookup
        .index
        .folded_ids(g)
        .get(&fold_case(id.as_str()))?
        .iter()
        .filter(|candidate| relation(candidate));
    match (hits.next(), hits.next()) {
        (Some(only), None) => Some(only.clone()),
        _ => None,
    }
}

/// FROM·DML 대상이 될 수 있는 정점 종류인가. 시퀀스도 `SELECT last_value FROM q`로 읽는다.
fn is_relation(kind: VertexKind) -> bool {
    matches!(
        kind,
        VertexKind::Table
            | VertexKind::View
            | VertexKind::MaterializedView
            | VertexKind::Synonym
            | VertexKind::Sequence
    )
}

/// 대소문자 구분이 collation에 달린 방언(SQL Server)에서 정확히 일치하는 관계가 없을 때,
/// 대소문자만 다른 카탈로그 관계를 찾아 누락 이유로 덧붙일 문구를 만든다.
///
/// 문서는 collation을 싣지 않으므로 이어 주지는 않는다 — 대소문자를 구분하는 DB에서는
/// 다른 객체다. 후보가 여럿이면 고르지 않고 수만 알린다.
pub(crate) fn case_only_hint(
    g: &Graph,
    dialect: &str,
    id: &VertexId,
    lookup: Lookup<'_>,
) -> Option<String> {
    if !matches!(dialect, "sqlserver" | "mssql") {
        return None;
    }
    let variants: Vec<&VertexId> = lookup
        .index
        .folded_ids(g)
        .get(&fold_case(id.as_str()))?
        .iter()
        .filter(|variant| *variant != id)
        .filter(|variant| {
            g.vertex(variant).is_some_and(|vertex| {
                matches!(
                    vertex.kind,
                    VertexKind::Table
                        | VertexKind::View
                        | VertexKind::MaterializedView
                        | VertexKind::Synonym
                )
            })
        })
        .collect();
    let suffix = "not matched (a case-insensitive collation is not assumed)";
    match variants.as_slice() {
        [] => None,
        [only] => Some(format!(
            "{only} differs only by letter case and is {suffix}"
        )),
        many => Some(format!(
            "{} catalog objects differ only by letter case and are {suffix}",
            many.len()
        )),
    }
}

/// 스키마 안에서 routine 정점을 이름으로 찾는다. 정확한 id(name 그대로)가
/// 먼저이고, 없으면 routine kind 정점의 표시 이름과 비교한다 — 호출자는
/// 시그니처를 모르므로 이름이 유일할 때만 받아들인다(resolve()와 같은 철학).
fn resolve_routine(g: &Graph, schema: &str, name: &str, lookup: Lookup<'_>) -> RoutineHit {
    // 정확한 base id가 있어도 같은 표시 이름의 시그니처 정점이 있으면
    // 호출 인자 수를 모르는 이 경로에서 무인자 overload를 임의로 고르면 안
    // 된다. 모든 routine 후보를 먼저 모아 하나일 때만 선택한다.
    let routines = &lookup.index.routines(g, lookup.ci).routines;
    let candidates = routines.get(&(lookup.key(schema), lookup.key(name)));
    if lookup.ci && !lookup.schema_ci {
        // routine 이름만 접는 방언이다 — 접힌 후보 중 스키마가 정확히 같은 것만 남긴다.
        let exact: Vec<VertexId> = candidates
            .into_iter()
            .flatten()
            .filter(|id| g.vertex(id).is_some_and(|vertex| vertex.schema == schema))
            .cloned()
            .collect();
        return routine_hit(Some(&exact));
    }
    routine_hit(candidates)
}

/// 한 몸체를 같은 카탈로그·방언·소스 해시로 적용하는 문맥이다。
struct BodyContext<'a, 'doc> {
    catalog: &'a scope::CatalogIndex<'doc>,
    schema: &'a str,
    ci: bool,
    body_hash: String,
    sqlserver_trigger: bool,
    /// routine 정의문이 선언한 한 부분 이름의 해석 순서. 없으면 `schema`로 찾는다.
    search_path: Option<&'a SearchPath>,
}

/// trigger 파싱 결과를 그래프 간선으로 반영한다 — DML + calls + fired-columns.
fn apply_trigger(
    g: &mut Graph,
    context: BodyContext<'_, '_>,
    owner_table: &str,
    trigger_id: &VertexId,
    parsed: &mut ParsedTrigger,
    notes: &mut Vec<String>,
) -> bool {
    let BodyContext {
        catalog,
        schema,
        ci,
        body_hash,
        sqlserver_trigger,
        search_path,
    } = context;
    if g.vertex(trigger_id).is_none() {
        notes.push(format!(
            "trigger {trigger_id}: vertex missing from the catalog; edges omitted"
        ));
        return false;
    }
    note_ignored_relations(trigger_id, &parsed.ignored_relations, notes);
    settle_qualified_calls(catalog, trigger_id, parsed, notes);
    let namespace = Namespace {
        schema,
        search_path,
    };
    apply_dml_edges(g, catalog, namespace, trigger_id, parsed, notes, ci);
    let transition = if sqlserver_trigger {
        Some((owner_table, &["inserted", "deleted"][..]))
    } else if !parsed.fired_columns.is_empty() {
        Some((owner_table, &["new", "old"][..]))
    } else {
        None
    };
    parsed.partial |= scope::apply_dml_column_effects(
        g,
        catalog,
        schema,
        trigger_id,
        &parsed.dml_statements,
        scope::DmlApplyOptions {
            body_hash: &body_hash,
            transition,
            allow_local_temps: parsed.locals_are_certain(),
            locations_trusted: parsed.locations_trusted,
            scalar_symbols: &parsed.scalar_symbols,
            search_path,
        },
        &mut parsed.diagnostics,
    );
    parsed.partial |= builtins::apply_builtin_calls(
        g,
        namespace,
        trigger_id,
        &parsed.builtin_calls,
        CallNotes {
            notes,
            diagnostics: &mut parsed.diagnostics,
        },
        catalog,
    );
    apply_call_edges(
        g,
        namespace,
        trigger_id,
        &parsed.calls,
        CallNotes {
            notes,
            diagnostics: &mut parsed.diagnostics,
        },
        (catalog, ci),
    );
    // NEW.x / OLD.x는 발사 테이블의 컬럼을 읽는다는 뜻이다. 컬럼이 id 충돌로
    // `@column`으로 분리됐을 수 있어 kind-aware 해석자를 쓴다.
    let mut made = std::collections::BTreeSet::new();
    for column in &parsed.fired_columns {
        let Some(target) = resolve_member(
            g,
            schema,
            owner_table,
            column,
            VertexKind::Column,
            "column",
            catalog.lookup(ci),
        ) else {
            continue;
        };
        if !made.insert(target.clone()) {
            continue;
        }
        g.add_edge(Edge {
            from: trigger_id.clone(),
            to: target.clone(),
            kind: EdgeKind::Reads,
            evidence: vec![Evidence {
                layer: EvidenceLayer::BodyParse,
                detail: format!("trigger {trigger_id} reads NEW/OLD.{column} on {owner_table}"),
            }],
        });
    }
    parsed.partial
}

/// routine 파싱 결과를 그래프 간선으로 반영한다 — trigger와 같은 DML/calls
/// 규칙이지만 발사 테이블(NEW/OLD)은 없다.
fn apply_routine(
    g: &mut Graph,
    context: BodyContext<'_, '_>,
    owner: &VertexId,
    parsed: &mut ParsedTrigger,
    notes: &mut Vec<String>,
) -> bool {
    let BodyContext {
        catalog,
        schema,
        ci,
        body_hash,
        search_path,
        ..
    } = context;
    if g.vertex(owner).is_none() {
        notes.push(format!(
            "routine {owner}: vertex missing from the catalog; edges omitted"
        ));
        return false;
    }
    note_ignored_relations(owner, &parsed.ignored_relations, notes);
    settle_qualified_calls(catalog, owner, parsed, notes);
    apply_dml_edges(
        g,
        catalog,
        Namespace {
            schema,
            search_path,
        },
        owner,
        parsed,
        notes,
        ci,
    );
    parsed.partial |= scope::apply_dml_column_effects(
        g,
        catalog,
        schema,
        owner,
        &parsed.dml_statements,
        scope::DmlApplyOptions {
            body_hash: &body_hash,
            transition: None,
            allow_local_temps: parsed.locals_are_certain(),
            locations_trusted: parsed.locations_trusted,
            scalar_symbols: &parsed.scalar_symbols,
            search_path,
        },
        &mut parsed.diagnostics,
    );
    parsed.partial |= builtins::apply_builtin_calls(
        g,
        Namespace {
            schema,
            search_path,
        },
        owner,
        &parsed.builtin_calls,
        CallNotes {
            notes,
            diagnostics: &mut parsed.diagnostics,
        },
        catalog,
    );
    apply_call_edges(
        g,
        Namespace {
            schema,
            search_path,
        },
        owner,
        &parsed.calls,
        CallNotes {
            notes,
            diagnostics: &mut parsed.diagnostics,
        },
        (catalog, ci),
    );
    parsed.partial
}

fn note_ignored_relations(from: &VertexId, relations: &BTreeSet<String>, notes: &mut Vec<String>) {
    if relations.is_empty() {
        return;
    }
    notes.push(format!(
        "{from}: skipped {} database-qualified relations without catalog identities ({})",
        relations.len(),
        relations.iter().cloned().collect::<Vec<_>>().join(", ")
    ));
}

/// 데이터베이스까지 한정한 호출을 수집한 데이터베이스와 견준다(`local_qualified_relation`과 같은 규칙).
///
/// 같으면 스키마로 한정한 호출이 되고, 다르거나 모르면 로컬의 동명 routine에 잇지 않고 부분 분석으로 알린다.
fn settle_qualified_calls(
    catalog: &scope::CatalogIndex<'_>,
    from: &VertexId,
    parsed: &mut ParsedTrigger,
    notes: &mut Vec<String>,
) {
    for name in std::mem::take(&mut parsed.qualified_calls) {
        if let Ok((schema, routine)) = catalog.local_qualified_relation(&name) {
            parsed.record_call((Some(schema), routine), None);
            continue;
        }
        let message = format!(
            "{from} calls '{name}', which belongs to a different or unknown database/catalog; edge omitted"
        );
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic::new(
            "SG_CROSS_DATABASE",
            message.clone(),
            None,
        ));
        notes.push(message);
    }
}

/// 한 부분 이름을 찾는 곳 — 몸체 소유자의 스키마와, routine 정의문이 선언한 해석 순서.
#[derive(Clone, Copy)]
struct Namespace<'a> {
    schema: &'a str,
    search_path: Option<&'a SearchPath>,
}

impl Namespace<'_> {
    /// 스키마를 적지 않은 관계 이름의 스키마. `holds`는 그 스키마에 이름이 있는지 답한다.
    /// 경로가 없으면 소유자 스키마이고, 경로에 수집한 스키마가 없으면 None이다.
    fn relation_schema(&self, name: &str, holds: impl Fn(&str) -> bool) -> Option<String> {
        match self.search_path {
            Some(path) => path.relation_schema(name, holds).map(str::to_owned),
            None => Some(self.schema.to_owned()),
        }
    }
}

/// 몸체 문장의 writes/reads 대상을 간선으로 만든다 — trigger와 routine이 공유.
fn apply_dml_edges(
    g: &mut Graph,
    catalog: &scope::CatalogIndex<'_>,
    namespace: Namespace<'_>,
    from: &VertexId,
    parsed: &mut ParsedTrigger,
    notes: &mut Vec<String>,
    ci: bool,
) {
    settle_cte_writes(parsed, catalog.cte_context());
    apply_shadowed_relations(g, catalog, namespace, from, parsed, ci);
    note_unsettled_names(g, catalog, from, parsed, notes);
    settle_aliased_sequences(g, catalog, namespace.schema, from, parsed, notes, ci);
    apply_sequence_edges(g, catalog, namespace, from, parsed, notes, ci);
    for (kind, targets) in [
        (EdgeKind::Writes, &parsed.writes),
        (EdgeKind::Reads, &parsed.reads),
    ] {
        for (ref_schema, table) in targets {
            let lookup = catalog.lookup(ci);
            let target_schema = match ref_schema {
                Some(schema) => schema.clone(),
                // 경로에 수집한 스키마가 없으면 SearchPath::notes가 한 번에 알린다.
                None => match namespace.relation_schema(table, |schema| {
                    relation_hit(g, &VertexId::object(schema, table), lookup).is_some()
                }) {
                    Some(schema) => schema,
                    None => continue,
                },
            };
            let target_id = VertexId::object(&target_schema, table);
            let Some(target) = relation_hit(g, &target_id, lookup) else {
                let hint = case_only_hint(g, catalog.dialect(), &target_id, catalog.lookup(ci))
                    .map(|hint| format!("; {hint}"))
                    .unwrap_or_default();
                notes.push(format!(
                    "{from} references {target_schema}.{table}, which is missing from the catalog{hint}"
                ));
                continue;
            };
            g.add_edge(Edge {
                from: from.clone(),
                to: target.clone(),
                kind,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::BodyParse,
                    detail: format!("{from} {:?} {target}", kind),
                }],
            });
        }
    }
    for (kind, targets) in [
        (EdgeKind::Writes, parsed.qualified_writes.clone()),
        (EdgeKind::Reads, parsed.qualified_reads.clone()),
    ] {
        for name in targets {
            let (target_schema, table) = match catalog.local_qualified_relation(&name) {
                Ok(target) => target,
                Err(message) => {
                    parsed.partial = true;
                    notes.push(format!("{from}: {message}"));
                    parsed.diagnostics.push(schemagraph_core::Diagnostic {
                        code: "SG_CROSS_DATABASE".into(),
                        message,
                        location: None,
                        candidates: Vec::new(),
                        omitted_candidates: 0,
                    });
                    continue;
                }
            };
            let target_id = VertexId::object(&target_schema, &table);
            let lookup = catalog.lookup(ci);
            let Some(target) = relation_hit(g, &target_id, lookup) else {
                notes.push(format!(
                    "{from} references {target_schema}.{table}, which is missing from the catalog"
                ));
                continue;
            };
            g.add_edge(Edge {
                from: from.clone(),
                to: target.clone(),
                kind,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::BodyParse,
                    detail: format!("{from} {:?} {target}", kind),
                }],
            });
        }
    }
}

/// 임시 relation이 가린 참조를 다룬다. 선언이 앞서 실행됐다고 확정하면 실제 테이블과 무관하다.
///
/// 선언이 갈래 안이거나 임시 relation이 지워졌을 수 있으면 같은 이름의 실제 테이블도 대상일 수 있다.
/// 그 간선을 빼면 실제 쓰기를 잃으므로, 남기고 부분 분석으로 표시한다.
fn apply_shadowed_relations(
    g: &mut Graph,
    catalog: &scope::CatalogIndex<'_>,
    namespace: Namespace<'_>,
    from: &VertexId,
    parsed: &mut ParsedTrigger,
    ci: bool,
) {
    if parsed.locals_are_certain() {
        return;
    }
    let mut kept = BTreeSet::new();
    for (kind, (ref_schema, table)) in &parsed.shadowed {
        let lookup = catalog.lookup(ci);
        let holds =
            |schema: &str| relation_hit(g, &VertexId::object(schema, table), lookup).is_some();
        let Some(schema) = ref_schema
            .clone()
            .or_else(|| namespace.relation_schema(table, holds))
        else {
            continue;
        };
        let Some(target) = relation_hit(g, &VertexId::object(&schema, table), lookup) else {
            continue;
        };
        kept.insert(target.clone());
        g.add_edge(body_edge(from, target, *kind));
    }
    for target in kept {
        parsed.partial = true;
        parsed.diagnostics.push(schemagraph_core::Diagnostic::new(
            "SG_DML_TEMP_STATE",
            format!("a temporary relation may hide {target} here, but its creation is conditional or its state is unknown; the edge to the catalog relation is kept"),
            None,
        ));
    }
}

/// 몸체가 `search_path`를 바꾼 뒤의 이름은 잇지 않고, 가리킬 수 있는 정점을 후보로 알린다.
fn note_unsettled_names(
    g: &Graph,
    catalog: &scope::CatalogIndex<'_>,
    from: &VertexId,
    parsed: &mut ParsedTrigger,
    notes: &mut Vec<String>,
) {
    for (name, uses) in &parsed.unsettled_names {
        let mut candidates = Vec::new();
        for schema in catalog.schema_names() {
            for used in uses {
                let NameUse::Routine(arguments) = used else {
                    let id = VertexId::object(schema, name);
                    candidates.extend(relation_hit(g, &id, catalog.lookup(false)));
                    continue;
                };
                let mut hit = resolve_routine(g, schema, name, catalog.lookup(false));
                if let Some(arguments) = arguments {
                    hit = match builtins::narrow(g, catalog, hit, arguments) {
                        builtins::Narrowed::Hit(hit) => hit,
                        builtins::Narrowed::Rejected => RoutineHit::None,
                    };
                }
                match hit {
                    RoutineHit::One(routine) => candidates.push(routine),
                    RoutineHit::Ambiguous(routines) => candidates.extend(routines),
                    RoutineHit::None => {}
                }
            }
        }
        candidates.sort();
        candidates.dedup();
        let message = format!(
            "{from} references {name} after the body changes search_path; its schema is unknown and no edge was recorded"
        );
        parsed.partial = true;
        parsed.diagnostics.push(
            schemagraph_core::Diagnostic::new("SG_SEARCH_PATH_CHANGED", message.clone(), None)
                .with_candidates_by(candidates, |id| {
                    g.vertex(id).map(|vertex| vertex.kind.reference_class())
                }),
        );
        notes.push(message);
    }
}

/// FROM 별칭으로 한정한 의사 열이 그 관계의 컬럼인지 카탈로그로 가른다.
///
/// 컬럼이 있으면 컬럼 읽기라 시퀀스로 세지 않고(읽기는 컬럼 해석이 남긴다), 없으면 시퀀스 사용이다.
/// 컬럼을 모르는 관계(파생 테이블·미수집·시노님)면 어느 쪽인지 알 수 없어 부분 분석으로 알린다.
fn settle_aliased_sequences(
    g: &Graph,
    catalog: &scope::CatalogIndex<'_>,
    schema: &str,
    from: &VertexId,
    parsed: &mut ParsedTrigger,
    notes: &mut Vec<String>,
    ci: bool,
) {
    for aliased in std::mem::take(&mut parsed.aliased_sequences) {
        let lookup = catalog.lookup(ci);
        let holds: BTreeSet<Option<bool>> = aliased
            .relations
            .iter()
            .map(|relation| {
                let (relation_schema, name) = relation.as_ref()?;
                let relation_schema = relation_schema.as_deref().unwrap_or(schema);
                let id = relation_hit(g, &VertexId::object(relation_schema, name), lookup)?;
                let kind = g.vertex(&id)?.kind;
                if kind == VertexKind::Synonym {
                    return None;
                }
                let column = resolve_member(
                    g,
                    relation_schema,
                    name,
                    &aliased.column,
                    VertexKind::Column,
                    "column",
                    lookup,
                );
                Some(column.is_some())
            })
            .collect();
        match holds.iter().copied().collect::<Vec<_>>().as_slice() {
            [Some(true)] => {}
            [Some(false)] => parsed.record_sequence(aliased.used),
            _ => {
                let message = format!(
                    "{from} uses {}, which may be a sequence value or a column of an aliased relation; no edge was recorded",
                    aliased.text
                );
                parsed.partial = true;
                parsed.diagnostics.push(schemagraph_core::Diagnostic::new(
                    "SG_BODY_PARTIAL",
                    message.clone(),
                    None,
                ));
                notes.push(message);
            }
        }
    }
}

/// 이름이 확정된 시퀀스 사용을 `uses-sequence` 간선으로 만든다.
fn apply_sequence_edges(
    g: &mut Graph,
    catalog: &scope::CatalogIndex<'_>,
    namespace: Namespace<'_>,
    from: &VertexId,
    parsed: &ParsedTrigger,
    notes: &mut Vec<String>,
    ci: bool,
) {
    let shadowed: &[_] = match namespace.search_path {
        Some(path) if path.shadows_types() => &parsed.shadowed_sequences,
        _ => &[],
    };
    for (ref_schema, name) in parsed.sequences.iter().chain(shadowed) {
        let lookup = catalog.lookup(ci);
        let hit = |schema: &str| resolve_sequence(g, schema, name, lookup);
        let Some(schema) = ref_schema
            .clone()
            .or_else(|| namespace.relation_schema(name, |schema| hit(schema).is_some()))
        else {
            continue;
        };
        match hit(&schema) {
            Some(target) => g.add_edge(body_edge(from, target, EdgeKind::UsesSequence)),
            None => notes.push(format!(
                "{from} uses sequence {schema}.{name}, which is missing from the catalog"
            )),
        }
    }
    if parsed.dynamic_sequences > 0 {
        notes.push(format!(
            "{from} uses {} sequence reference(s) whose name is decided at run time",
            parsed.dynamic_sequences
        ));
    }
}

/// 스키마 안의 시퀀스 정점. 같은 이름의 테이블이 있으면 `@sequence`로 갈라진 id를 찾는다.
fn resolve_sequence(g: &Graph, schema: &str, name: &str, lookup: Lookup<'_>) -> Option<VertexId> {
    resolve_object(g, schema, name, VertexKind::Sequence, "sequence", lookup)
}

/// 몸체 해석이 근거인 간선 하나.
fn body_edge(from: &VertexId, to: VertexId, kind: EdgeKind) -> Edge {
    Edge {
        from: from.clone(),
        kind,
        evidence: vec![Evidence {
            layer: EvidenceLayer::BodyParse,
            detail: format!("{from} {kind:?} {to}"),
        }],
        to,
    }
}

/// 호출 해석이 남기는 limitation note와 몸체의 구조화 진단.
///
/// 모호한 오버로드 호출은 note 문구를 그대로 두고, 같은 문구의 진단에 후보 정점을
/// 싣는다 — `dead`가 불릴 수 있는 오버로드를 후보로 내지 않게 하는 근거다.
struct CallNotes<'a> {
    notes: &'a mut Vec<String>,
    diagnostics: &'a mut Vec<schemagraph_core::Diagnostic>,
}

/// EXECUTE FUNCTION/PROCEDURE 호출 대상을 간선으로 — routine 정점 id는
/// 시그니처를 포함할 수 있어 이름으로 해석한다.
fn apply_call_edges(
    g: &mut Graph,
    namespace: Namespace<'_>,
    from: &VertexId,
    calls: &builtins::Calls<builtins::RoutineCall>,
    out: CallNotes<'_>,
    (catalog, ci): (&scope::CatalogIndex<'_>, bool),
) {
    let CallNotes { notes, diagnostics } = out;
    let schema = namespace.schema;
    for call in calls.iter() {
        let (ref_schema, name) = (&call.schema, &call.name);
        let lookup = catalog.lookup(ci).for_routines();
        let (target, hit) = match (ref_schema, namespace.search_path) {
            // 선언된 search_path는 경로의 모든 수집 스키마에서 후보를 모은다. 수집한 스키마가
            // 없으면 SearchPath::notes가 한 번에 알린다.
            (None, Some(path)) => {
                match path.routine_hit(g, catalog, name, call.arguments.as_ref(), lookup) {
                    Some(hit) => (path.routine_label(name), hit),
                    None => continue,
                }
            }
            _ => {
                let target_schema = ref_schema.clone().unwrap_or_else(|| schema.to_owned());
                let hit = match resolve_routine(g, &target_schema, name, lookup) {
                    RoutineHit::None => {
                        // `pkg.member()` 꼴 — qualifier가 스키마가 아니라 패키지면
                        // 멤버 정점 schema.pkg.member를 찾는다.
                        ref_schema
                            .as_ref()
                            .map(|pkg| resolve_pkg_member(g, schema, pkg, name, lookup))
                            .unwrap_or(RoutineHit::None)
                    }
                    hit => hit,
                };
                (format!("{target_schema}.{name}"), hit)
            }
        };
        // 인자 수를 받지 못하는 오버로드는 부를 수 없다. 모두 그렇다면 대상이 문서에 없으므로 후보도 남기지 않는다.
        let hit = match &call.arguments {
            Some(arguments) => match builtins::narrow(g, catalog, hit, arguments) {
                builtins::Narrowed::Hit(hit) => hit,
                builtins::Narrowed::Rejected => {
                    notes.push(format!(
                        "{from} calls {target} with {} argument(s), which no collected overload takes; edge omitted",
                        arguments.count
                    ));
                    continue;
                }
            },
            None => hit,
        };
        match hit {
            RoutineHit::One(target) => {
                g.add_edge(Edge {
                    from: from.clone(),
                    to: target.clone(),
                    kind: EdgeKind::Calls,
                    evidence: vec![Evidence {
                        layer: EvidenceLayer::BodyParse,
                        detail: format!("{from} calls {target}"),
                    }],
                });
            }
            RoutineHit::None => notes.push(format!(
                "{from} calls {target}, which is missing from the catalog \
                 (built-in or not collected)"
            )),
            RoutineHit::Ambiguous(candidates) => {
                let note = format!(
                    "{from} calls {target}, which has {} overloads; edge omitted",
                    candidates.len()
                );
                // 확정 간선은 만들지 않는다. 진단의 후보는 note와 같은 문구라
                // record_body가 note 진단을 따로 만들지 않는다.
                diagnostics.push(
                    schemagraph_core::Diagnostic::new("SG_BODY_PARTIAL", note.clone(), None)
                        .with_candidates(candidates),
                );
                notes.push(note);
            }
        }
    }
}

/// `schema.pkg.member` 정점을 찾는다 — 멤버 kind는 procedure/function 둘
/// 다 될 수 있어 둘을 시도하고, 시그니처가 붙은 id(`pkg.m(int)`)는
/// `schema.pkg.` 접두 안의 이름 스캔으로 찾는다. 오버로드가 여럿이면
/// Ambiguous — resolve_routine과 같이 추측하지 않는다.
fn resolve_pkg_member(
    g: &Graph,
    schema: &str,
    pkg: &str,
    name: &str,
    lookup: Lookup<'_>,
) -> RoutineHit {
    let base = VertexId::routine(schema, Some(pkg), name, None);
    if let Some(id) = resolve_renamed(g, base.clone(), VertexKind::Procedure, "procedure", lookup)
        .or_else(|| resolve_renamed(g, base, VertexKind::Function, "function", lookup))
    {
        return RoutineHit::One(id);
    }
    let package_id = VertexId::object(schema, pkg);
    let members = &lookup.index.routines(g, lookup.ci).members;
    routine_hit(members.get(&(package_id, lookup.key(name))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemagraph_source::document::*;

    fn col(name: &str, ordinal: u32) -> ColumnDoc {
        ColumnDoc {
            name: name.into(),
            data_type: "INTEGER".into(),
            nullable: false,
            default: None,
            ordinal,
            pk_position: 0,
        }
    }

    fn table(name: &str, columns: Vec<ColumnDoc>) -> ObjectDoc {
        ObjectDoc {
            name: name.into(),
            kind: "table".into(),
            columns,
            constraints: vec![],
            indexes: vec![],
            triggers: vec![],
            body: None,
            usage: None,
        }
    }

    /// 문서의 방언을 바꾸고, 인용 없이 만든 이름을 대문자로 저장하는 서버면 관계·컬럼 철자도 맞춘다.
    fn set_dialect(doc: &mut CatalogDocument, dialect: &str) {
        doc.dialect = dialect.into();
        if !matches!(dialect, "oracle" | "db2") {
            return;
        }
        for object in doc
            .schemas
            .iter_mut()
            .flat_map(|schema| &mut schema.objects)
        {
            object.name = object.name.to_uppercase();
            for column in &mut object.columns {
                column.name = column.name.to_uppercase();
            }
        }
    }

    fn doc_with_view(body: &str) -> CatalogDocument {
        CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "sqlite".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "main".into(),
                routines: vec![],
                objects: vec![
                    table("orders", vec![col("id", 1), col("customer_id", 2)]),
                    table("customers", vec![col("id", 1), col("name", 2)]),
                    ObjectDoc {
                        name: "order_totals".into(),
                        kind: "view".into(),
                        columns: vec![],
                        constraints: vec![],
                        indexes: vec![],
                        triggers: vec![],
                        body: Some(body.to_owned()),
                        usage: None,
                    },
                ],
            }],
        }
    }

    /// trigger 하나가 달린 orders 테이블만 있는 document — view 없이 만든다
    /// (view 몸체 파싱 실패 notes가 섞이지 않도록).
    fn doc_with_trigger(body: &str) -> CatalogDocument {
        CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "sqlite".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "main".into(),
                routines: vec![],
                objects: vec![
                    {
                        let mut t = table("orders", vec![col("id", 1), col("customer_id", 2)]);
                        t.triggers.push(TriggerDoc {
                            name: "trg_touch".into(),
                            body: Some(body.to_owned()),
                        });
                        t
                    },
                    table("customers", vec![col("id", 1), col("name", 2)]),
                ],
            }],
        }
    }

    fn sqlserver_trigger_doc(body: &str) -> CatalogDocument {
        let mut doc = doc_with_trigger(body);
        doc.dialect = "sqlserver".into();
        doc.schemas[0].name = "dbo".into();
        doc.schemas[0].objects[0].columns.push(col("name", 3));
        doc
    }

    /// 진단 코드를 묶은 줄을 뺀 note. 컬럼 분석의 상태와 별개로 객체 간선을 빠짐없이 읽었는지 본다.
    fn object_notes(notes: &[String]) -> Vec<&String> {
        notes
            .iter()
            .filter(|note| !note.contains(BODY_DIAGNOSTICS_NOTE))
            .collect()
    }

    fn build(doc: &CatalogDocument) -> (Graph, Vec<String>) {
        let mut g = schemagraph_source::graph::document_to_graph(doc);
        let (_n, notes) = enrich_from_document(&mut g, doc);
        (g, notes)
    }

    #[test]
    fn view의_테이블_참조가_reads_간선이_된다() {
        let doc = doc_with_view(
            "CREATE VIEW order_totals AS SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id",
        );
        let (g, _) = build(&doc);
        let edges = g.edges();
        assert!(edges.iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "main.order_totals"
            && e.to.as_str() == "main.orders"));
        assert!(edges.iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "main.order_totals"
            && e.to.as_str() == "main.customers"));
    }

    #[test]
    fn 별칭이_있는_컬럼_참조는_member_간선이_된다() {
        let doc = doc_with_view(
            "CREATE VIEW order_totals AS SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id",
        );
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "main.order_totals"
            && e.to.as_str() == "main.customers.name"));
    }

    #[test]
    fn 없는_테이블은_유령을_만들지_않고_notes를_남긴다() {
        let doc = doc_with_view("CREATE VIEW order_totals AS SELECT * FROM ghost_table");
        let (g, notes) = build(&doc);
        assert!(!g.vertices().any(|v| v.id.as_str() == "main.ghost_table"));
        assert!(notes.iter().any(|n| n.contains("ghost_table")));
    }

    #[test]
    fn 파싱_실패는_notes로_보고된다() {
        let doc = doc_with_view("CREATE VIEW v AS SELECT ((( broken syntax");
        let mut g = schemagraph_source::graph::document_to_graph(&doc);
        let (_n, notes) = enrich_from_document(&mut g, &doc);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("parse failed"));
    }

    #[test]
    fn 서브쿼리의_비한정_컬럼을_해당_스코프에서_해석한다() {
        let doc = doc_with_view(
            "CREATE VIEW order_totals AS SELECT o.id FROM orders o WHERE o.customer_id IN (SELECT id FROM customers)",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(g
            .edges()
            .iter()
            .any(|e| e.kind == EdgeKind::Reads && e.to.as_str() == "main.customers.id"));
    }

    /// Oracle은 카탈로그가 대문자(미인용 식별자 접힘)인데 몸체는 소문자로
    /// 쓰이는 게 보통 — ci 해석이 소문자 참조를 대문자 정점으로 연결해야 한다.
    #[test]
    fn oracle의_소문자_몸체가_대문자_정점으로_해석된다() {
        let doc = CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "oracle".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "SGFIX".into(),
                routines: vec![],
                objects: vec![
                    table("ORDERS", vec![col("ID", 1), col("CUSTOMER_ID", 2)]),
                    table("CUSTOMERS", vec![col("ID", 1), col("NAME", 2)]),
                    ObjectDoc {
                        name: "ORDER_TOTALS".into(),
                        kind: "view".into(),
                        columns: vec![],
                        constraints: vec![],
                        indexes: vec![],
                        triggers: vec![],
                        body: Some(
                            "CREATE VIEW order_totals AS SELECT o.id, c.name \
                             FROM orders o JOIN customers c ON c.id = o.customer_id"
                                .to_owned(),
                        ),
                        usage: None,
                    },
                ],
            }],
        };
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "SGFIX.ORDER_TOTALS"
            && e.to.as_str() == "SGFIX.ORDERS"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "SGFIX.ORDER_TOTALS"
            && e.to.as_str() == "SGFIX.CUSTOMERS.NAME"));
    }

    /// 대소문자만 다른 두 객체가 공존하고 몸체가 둘 중 어느 철자도 정확히
    /// 쓰지 않으면 ci는 어느 쪽인지 모른다 — 추측 간선 대신 miss를 남긴다.
    #[test]
    fn oracle의_미인용_식별자는_대문자_객체에만_붙는다() {
        let doc = CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "oracle".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "SGFIX".into(),
                routines: vec![],
                objects: vec![
                    table("ORDERS", vec![col("ID", 1)]),
                    table("orders", vec![col("id", 1)]),
                    ObjectDoc {
                        name: "V".into(),
                        kind: "view".into(),
                        columns: vec![],
                        constraints: vec![],
                        indexes: vec![],
                        triggers: vec![],
                        body: Some("CREATE VIEW v AS SELECT id FROM Orders".to_owned()),
                        usage: None,
                    },
                ],
            }],
        };
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "SGFIX.V"
            && e.to.as_str() == "SGFIX.ORDERS"));
        assert!(!g
            .edges()
            .iter()
            .any(|e| e.kind == EdgeKind::Reads && e.to.as_str() == "SGFIX.orders"));
    }

    #[test]
    fn trigger의_update_대상이_writes_간선이_된다() {
        let doc = doc_with_trigger(
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders \
             BEGIN UPDATE customers SET name = name WHERE id = NEW.customer_id; END",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "main.orders.trg_touch"
            && e.to.as_str() == "main.customers"));
    }

    #[test]
    fn sqlserver_trigger의_inserted_deleted는_transition_relation으로_취급한다() {
        let doc = sqlserver_trigger_doc(
            "CREATE TRIGGER trg_touch AFTER UPDATE ON orders \
             AS BEGIN SET NOCOUNT ON; INSERT INTO customers (id, name) \
             SELECT n.id, o.name FROM inserted n JOIN deleted o ON o.id = n.id; END",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert_eq!(
            g.analysis()[&VertexId::from_raw("dbo.orders.trg_touch")].state,
            schemagraph_core::AnalysisState::Complete,
            "{notes:?}"
        );
        assert!(g.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "dbo.orders.trg_touch"
                && edge.to.as_str() == "dbo.customers"
        }));
        assert!(!g.edges().iter().any(|edge| {
            edge.from.as_str() == "dbo.orders.trg_touch" && edge.to.as_str().ends_with(".inserted")
        }));
        assert!(!g.edges().iter().any(|edge| {
            edge.from.as_str() == "dbo.orders.trg_touch" && edge.to.as_str().ends_with(".deleted")
        }));
    }

    #[test]
    fn sqlserver_trigger의_최상위_end_뒤를_못_읽으면_부분_분석이다() {
        // `UPDATE customers …` 뒤에 `;` 없이 `END TRY`가 오고, `END TRY` 뒤에도 `;`가 없어
        // sqlparser가 다시 읽지 못한다. trigger는 절차형 추출로 가지 않으므로 앞 문장의 간선을
        // 남기고 부분 분석으로 표시한다. 이전에는 CATCH의 `UPDATE orders`를 버리고 complete였다.
        let doc = sqlserver_trigger_doc(
            "CREATE TRIGGER trg_touch AFTER UPDATE ON orders AS BEGIN \
             SET NOCOUNT ON; BEGIN TRY; UPDATE customers SET name = 'x' END TRY \
             BEGIN CATCH; UPDATE orders SET customer_id = 0; END CATCH; END",
        );
        let (g, notes) = build(&doc);
        let analysis = &g.analysis()[&VertexId::from_raw("dbo.orders.trg_touch")];
        assert_eq!(
            analysis.state,
            schemagraph_core::AnalysisState::Partial,
            "{notes:?} {:?}",
            analysis.diagnostics
        );
        assert!(analysis.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "SG_BODY_PARTIAL" && diagnostic.message.contains("top-level END")
        }));
        assert!(g.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "dbo.orders.trg_touch"
                && edge.to.as_str() == "dbo.customers"
        }));
    }

    #[test]
    fn sqlserver_trigger의_qualified_transition_relation은_물리참조로_남긴다() {
        let doc = sqlserver_trigger_doc(
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders \
             AS BEGIN INSERT INTO customers (name) \
             SELECT name FROM dbo.inserted; END",
        );
        let (g, notes) = build(&doc);
        assert!(notes.iter().any(|note| note.contains("dbo.inserted")));
        assert_eq!(
            g.analysis()[&VertexId::from_raw("dbo.orders.trg_touch")].state,
            schemagraph_core::AnalysisState::Partial
        );
        assert!(!g.edges().iter().any(|edge| {
            edge.from.as_str() == "dbo.orders.trg_touch" && edge.to.as_str() == "dbo.inserted"
        }));
    }

    #[test]
    fn sqlserver_trigger의_미지관계는_진단한다() {
        let doc = sqlserver_trigger_doc(
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders \
             AS BEGIN INSERT INTO customers (name) \
             SELECT name FROM ghost_table; END",
        );
        let (g, notes) = build(&doc);
        assert!(notes.iter().any(|note| note.contains("ghost_table")));
        assert_eq!(
            g.analysis()[&VertexId::from_raw("dbo.orders.trg_touch")].state,
            schemagraph_core::AnalysisState::Partial
        );
    }

    #[test]
    fn sqlserver_routine의_inserted는_transition_relation이_아니다() {
        let mut doc = doc_with_routine(
            vec![routine(
                "read_inserted",
                Some("sql"),
                "SELECT id FROM inserted",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (g, notes) = build(&doc);
        assert!(notes.iter().any(|note| note.contains("inserted")));
        assert_eq!(
            g.analysis()[&VertexId::from_raw("public.read_inserted")].state,
            schemagraph_core::AnalysisState::Partial
        );
    }

    #[test]
    fn 다른_방언의_trigger_inserted는_transition_relation이_아니다() {
        let mut doc = doc_with_trigger(
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders \
             BEGIN INSERT INTO customers (name) SELECT name FROM inserted; END",
        );
        doc.dialect = "postgres".into();
        let (g, notes) = build(&doc);
        assert!(notes.iter().any(|note| note.contains("inserted")));
        assert_eq!(
            g.analysis()[&VertexId::from_raw("main.orders.trg_touch")].state,
            schemagraph_core::AnalysisState::Partial
        );
    }

    #[test]
    fn trigger의_new_컬럼은_발사테이블_member_reads가_된다() {
        let doc = doc_with_trigger(
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders \
             BEGIN UPDATE customers SET name = name WHERE id = NEW.customer_id; END",
        );
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "main.orders.trg_touch"
            && e.to.as_str() == "main.orders.customer_id"));
    }

    #[test]
    fn trigger_본문의_조인테이블은_reads가_된다() {
        let doc = doc_with_trigger(
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders \
             BEGIN UPDATE customers SET name = name \
             WHERE id IN (SELECT customer_id FROM orders); END",
        );
        let (g, _) = build(&doc);
        // 쓰기 대상 customers는 writes, 서브쿼리의 orders는 reads.
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "main.orders.trg_touch"
            && e.to.as_str() == "main.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "main.orders.trg_touch"
            && e.to.as_str() == "main.orders"));
    }

    #[test]
    fn trigger_껍질이_없으면_통째로_파싱한다() {
        // reader가 내부 문장만 저장한 경우를 흉내낸다.
        let doc = doc_with_trigger("DELETE FROM customers WHERE id = 1");
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "main.orders.trg_touch"
            && e.to.as_str() == "main.customers"));
    }

    #[test]
    fn trigger_파싱_실패는_notes로_보고된다() {
        let doc = doc_with_trigger("CREATE TRIGGER t BEGIN ((( 깨짐; END");
        let (_g, notes) = build(&doc);
        assert!(notes.iter().any(|n| n.contains("parse failed")));
    }

    /// routine이 달린 document — PG 방언의 EXECUTE FUNCTION trigger도 실험한다.
    fn doc_with_routine(routines: Vec<RoutineDoc>, trigger_body: &str) -> CatalogDocument {
        CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "postgres".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "public".into(),
                routines,
                objects: vec![
                    {
                        let mut t = table("orders", vec![col("id", 1), col("customer_id", 2)]);
                        if !trigger_body.is_empty() {
                            t.triggers.push(TriggerDoc {
                                name: "trg_touch".into(),
                                body: Some(trigger_body.to_owned()),
                            });
                        }
                        t
                    },
                    table("customers", vec![col("id", 1), col("name", 2)]),
                ],
            }],
        }
    }

    fn routine(name: &str, language: Option<&str>, body: &str) -> RoutineDoc {
        RoutineDoc {
            source: None,
            name: name.into(),
            kind: "function".into(),
            language: language.map(|l| l.to_owned()),
            body: Some(body.to_owned()),
            signature: None,
            usage: None,
            member_of: None,
        }
    }

    #[test]
    fn sql_routine의_질의가_reads_간선이_된다() {
        let doc = doc_with_routine(
            vec![routine(
                "order_count",
                Some("sql"),
                "SELECT count(*) FROM orders",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.order_count"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn create_function_껍질의_as_몸체를_벗겨_파싱한다() {
        let doc = doc_with_routine(
            vec![routine(
                "touch_customer",
                Some("sql"),
                "CREATE FUNCTION touch_customer() RETURNS int AS $$ UPDATE customers SET name = name WHERE id = 1; $$ LANGUAGE sql",
            )],
            "",
        );
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.touch_customer"
            && e.to.as_str() == "public.customers"));
    }

    #[test]
    fn 이름_충돌한_routine의_몸체_간선이_분리된_정점에_붙는다() {
        // 테이블 orders와 같은 이름의 함수 — document_to_graph가
        // public.orders@function으로 분리한다. 파서가 옛 id로 유령 간선을
        // 만들면 이 테스트가 잡는다.
        let doc = doc_with_routine(
            vec![routine(
                "orders",
                Some("sql"),
                "SELECT count(*) FROM customers",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(
            g.edges().iter().any(|e| e.kind == EdgeKind::Reads
                && e.from.as_str() == "public.orders@function"
                && e.to.as_str() == "public.customers"),
            "notes: {notes:?}"
        );
        // 테이블 정점을 소스로 하는 몸체 간선은 없어야 한다.
        assert!(!g
            .edges()
            .iter()
            .any(|e| e.from.as_str() == "public.orders" && e.kind == EdgeKind::Reads));
    }

    #[test]
    fn 호출_해석은_정확한_id가_routine일_때만_받는다() {
        // 함수 orders는 테이블과 충돌해 @function으로 분리됐다. 호출자가
        // orders()를 부르면 정확한 id(public.orders)는 테이블이라 건너뛰고
        // 이름 스캔으로 분리된 함수 정점을 찾아야 한다.
        let doc = doc_with_routine(
            vec![
                routine("orders", Some("sql"), "SELECT 1"),
                routine("caller", Some("sql"), "SELECT orders()"),
            ],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(
            g.edges().iter().any(|e| e.kind == EdgeKind::Calls
                && e.from.as_str() == "public.caller"
                && e.to.as_str() == "public.orders@function"),
            "notes: {notes:?}"
        );
        assert!(!g
            .edges()
            .iter()
            .any(|e| e.kind == EdgeKind::Calls && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn tsql의_try_if_exec_declare가_전부_추출된다() {
        // T-SQL 절차형 구문 — DECLARE/SET @v=/IF..BEGIN/TRY..CATCH/EXEC가
        // 모두 도매 파싱을 깨뜨리지만 문장 추출로 전부 간선이 된다.
        let mut doc = doc_with_routine(
            vec![
                routine("audit_orders", Some("sql"), "BEGIN END"),
                routine(
                    "sync_orders",
                    Some("sql"),
                    "BEGIN \
                     SET NOCOUNT ON; \
                     DECLARE @n INT; \
                     SET @n = (SELECT COUNT(*) FROM customers); \
                     IF @n > 0 BEGIN \
                       UPDATE orders SET customer_id = 1 WHERE id = @n; \
                     END \
                     BEGIN TRY \
                       EXEC audit_orders @n; \
                     END TRY \
                     BEGIN CATCH \
                       INSERT INTO customers (name) VALUES ('err'); \
                     END CATCH \
                     END",
                ),
            ],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (g, notes) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.sync_orders"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.sync_orders"
            && e.to.as_str() == "public.orders"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Calls
            && e.from.as_str() == "public.sync_orders"
            && e.to.as_str() == "public.audit_orders"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.sync_orders"
            && e.to.as_str() == "public.customers"));
        assert!(
            !notes
                .iter()
                .any(|n| n.contains("sync_orders") && n.contains("parse failed")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn tsql의_while_begin과_cursor_for_select가_추출된다() {
        let mut doc = doc_with_routine(
            vec![routine(
                "drain",
                Some("sql"),
                "BEGIN \
                 DECLARE c CURSOR FOR SELECT id FROM customers; \
                 DECLARE @i INT = 0; \
                 WHILE @i < 10 BEGIN \
                   UPDATE orders SET customer_id = @i WHERE id = @i; \
                   SET @i = @i + 1; \
                 END \
                 END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.drain"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.drain"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn tsql_부분복구는_간선과_불완전_한계를_함께_남긴다() {
        // EXEC('..'+@t)는 동적 실행이라 못 읽지만 UPDATE는 살아야 한다 —
        // 도매 실패가 몸체 전체를 버리는 일은 없어야 한다.
        let mut doc = doc_with_routine(
            vec![routine(
                "wipe",
                Some("sql"),
                "BEGIN UPDATE customers SET name = 'x' WHERE id = 1; \
                 EXEC('DELETE FROM ' + @t); END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (g, notes) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.wipe"
            && e.to.as_str() == "public.customers"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("wipe") && n.contains("not extracted")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn 몸체_선두의_주석이_첫_문장을_삼키지_않는다() {
        // 프로브는 CREATE 앞의 -- 주석을 몸체에 그대로 싣는다 — 주석이
        // 문장 머리 판별을 가리면 첫 조각째 버려져 간선이 빠진다.
        let mut doc = doc_with_routine(
            vec![routine(
                "drain",
                Some("sql"),
                "-- cursor가 읽는 대상\n\
                 CREATE PROCEDURE drain AS \
                 BEGIN DECLARE c CURSOR FOR SELECT id FROM customers; END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.drain"
            && e.to.as_str() == "public.customers"));
    }

    #[test]
    fn tsql_복구불가_몸체는_파싱실패로_정직하게_보고한다() {
        // 간선이 하나도 안 나오면 부분 복구 성공으로 꾸미지 않고
        // 원래 파싱 실패를 그대로 보고한다.
        let mut doc = doc_with_routine(
            vec![routine(
                "noop",
                Some("sql"),
                "BEGIN PRINT 'x'; THROW 50001, 'e', 1; END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (g, notes) = build(&doc);
        assert!(!g.edges().iter().any(|e| e.from.as_str() == "public.noop"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("noop") && n.contains("parse failed")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn 미지원_언어_routine은_파싱대신_한계를_보고한다() {
        let doc = doc_with_routine(
            vec![routine(
                "touch_customer",
                Some("plpython3u"),
                "UPDATE customers SET name = name WHERE id = 1",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.iter().any(|n| n.contains("plpython3u")));
        assert!(!g
            .edges()
            .iter()
            .any(|e| e.from.as_str() == "public.touch_customer"));
    }

    #[test]
    fn plpgsql_몸체의_dml이_간선이_된다() {
        let doc = doc_with_routine(
            vec![routine(
                "touch_customer",
                Some("plpgsql"),
                "BEGIN UPDATE customers SET name = name WHERE id = 1; END",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.touch_customer"
            && e.to.as_str() == "public.customers"));
    }

    #[test]
    fn plpgsql의_선언부_조건_루프가_전부_추출된다() {
        // 선언 기본값의 서브쿼리, IF의 EXISTS, FOR .. IN 질의 — 어느 것도
        // 몸체 밖 참조가 아니라 간선이어야 한다.
        let doc = doc_with_routine(
            vec![routine(
                "sync_orders",
                Some("plpgsql"),
                "DECLARE max_id int := (SELECT max(id) FROM orders); \
                 BEGIN \
                 IF EXISTS (SELECT 1 FROM customers WHERE id = 1) THEN \
                   UPDATE orders SET customer_id = 1 WHERE id = max_id; \
                 END IF; \
                 FOR r IN (SELECT id FROM customers) LOOP \
                   UPDATE orders SET customer_id = r.id WHERE id = r.id; \
                 END LOOP; \
                 END",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(object_notes(&notes).is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.sync_orders"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.sync_orders"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn plpgsql의_리터럴과_format_동적sql은_파싱한다() {
        // PostgreSQL format은 제한된 %I/%L/%s 형식과 상수 인자를 평가한다.
        let doc = doc_with_routine(
            vec![routine(
                "wipe",
                Some("plpgsql"),
                "BEGIN EXECUTE 'DELETE FROM customers'; \
                 EXECUTE format('DELETE FROM %I', 'orders'); END",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.wipe"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.wipe"
            && e.to.as_str() == "public.orders"));
        assert!(notes.is_empty(), "notes: {notes:?}");
    }

    #[test]
    fn dynamic_sql_does_not_treat_a_literal_prefix_as_the_complete_command() {
        for command in [
            "EXECUTE 'DELETE FROM customers' || suffix",
            "EXECUTE ('DELETE FROM customers' || suffix)",
        ] {
            let doc = doc_with_routine(
                vec![routine(
                    "dynamic_cleanup",
                    Some("plpgsql"),
                    &format!("BEGIN {command}; UPDATE orders SET customer_id = 1; END"),
                )],
                "",
            );
            let (graph, notes) = build(&doc);
            let targets: BTreeSet<_> = graph
                .edges()
                .iter()
                .filter(|edge| edge.from.as_str() == "public.dynamic_cleanup")
                .map(|edge| (edge.kind, edge.to.as_str()))
                .collect();
            assert_eq!(
                targets,
                BTreeSet::from([
                    (EdgeKind::Writes, "public.orders"),
                    (EdgeKind::Writes, "public.orders.customer_id"),
                ])
            );
            assert!(
                notes
                    .iter()
                    .any(|note| note.contains("1 body statement(s) not extracted")),
                "{notes:?}"
            );
        }
    }

    #[test]
    fn dynamic_sql_evaluates_a_whole_constant_concatenation() {
        for (dialect, language, command) in [
            (
                "postgres",
                "plpgsql",
                "EXECUTE ('DELETE FROM ' || 'customers')",
            ),
            (
                "oracle",
                "plsql",
                "EXECUTE IMMEDIATE ('DELETE FROM ' || 'customers')",
            ),
            ("sqlserver", "sql", "EXEC(N'DELETE FROM ' + N'customers')"),
        ] {
            let mut doc = doc_with_routine(
                vec![routine(
                    "dynamic_cleanup",
                    Some(language),
                    &format!("BEGIN {command}; END"),
                )],
                "",
            );
            set_dialect(&mut doc, dialect);
            let (graph, notes) = build(&doc);
            assert!(notes.is_empty(), "{dialect}: {notes:?}");
            assert!(graph
                .edges()
                .iter()
                .any(|edge| edge.kind == EdgeKind::Writes
                    && edge.from.as_str() == "public.dynamic_cleanup"
                    && edge.to.as_str().eq_ignore_ascii_case("public.customers")));
        }
    }

    #[test]
    fn dynamic_sql_tracks_straight_line_variables_and_reassignment() {
        let doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("plpgsql"),
                "DECLARE sql_text text := 'DELETE FROM ' || 'customers'; \
                 BEGIN sql_text := 'DELETE FROM orders'; EXECUTE sql_text; END",
            )],
            "",
        );
        let (graph, notes) = build(&doc);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.dynamic_cleanup"
                && edge.to.as_str() == "public.orders"));
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.dynamic_cleanup"
                && edge.to.as_str() == "public.customers"));
    }

    #[test]
    fn dynamic_sql_tracks_tsql_set_variables() {
        let mut doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("sql"),
                "BEGIN DECLARE @sql_text nvarchar(max) = N'DELETE FROM customers'; \
                 SET @sql_text = N'DELETE FROM orders'; EXEC @sql_text; END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (graph, notes) = build(&doc);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.dynamic_cleanup"
                && edge.to.as_str() == "public.orders"));
    }

    #[test]
    fn dynamic_sql_tracks_all_tsql_select_assignments() {
        let mut doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("sql"),
                "BEGIN DECLARE @a nvarchar(max) = N'DELETE FROM customers'; \
                 DECLARE @b nvarchar(max) = N'DELETE FROM customers'; \
                 SELECT @a = N'x', @b = N'DELETE FROM orders'; EXEC(@b); END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (graph, notes) = build(&doc);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.dynamic_cleanup"
                && edge.to.as_str() == "public.orders"));
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.dynamic_cleanup"
                && edge.to.as_str() == "public.customers"));
    }

    #[test]
    fn dynamic_sql_does_not_assume_tsql_select_assignment_order() {
        let mut doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("sql"),
                "BEGIN DECLARE @a nvarchar(max) = N'DELETE FROM customers'; \
                 DECLARE @b nvarchar(max) = N'DELETE FROM customers'; \
                 SELECT @a = @b, @b = N'DELETE FROM orders'; \
                 EXEC(@a); EXEC(@b); END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (graph, notes) = build(&doc);
        assert!(graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.dynamic_cleanup"
                && edge.to.as_str() == "public.orders"));
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.dynamic_cleanup"
                && edge.to.as_str() == "public.customers"));
        assert!(
            notes.iter().any(|note| note.contains("not extracted")),
            "{notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_requires_tsql_unicode_literals_and_targets() {
        for (name, declaration, expect_orders) in [
            (
                "plain_unicode",
                "DECLARE @sql nvarchar(max) = 'DELETE FROM orders -- 한글';",
                false,
            ),
            (
                "n_unicode",
                "DECLARE @sql nvarchar(max) = N'DELETE FROM orders -- 한글';",
                true,
            ),
            (
                "n_to_varchar",
                "DECLARE @sql varchar(max) = N'DELETE FROM orders -- 한글';",
                false,
            ),
        ] {
            let mut doc = doc_with_routine(
                vec![routine(
                    name,
                    Some("sql"),
                    &format!("BEGIN {declaration} EXEC(@sql); END"),
                )],
                "",
            );
            doc.dialect = "sqlserver".into();
            let (graph, notes) = build(&doc);
            let has_orders = graph.edges().iter().any(|edge| {
                edge.kind == EdgeKind::Writes
                    && edge.from.as_str() == format!("public.{name}")
                    && edge.to.as_str() == "public.orders"
            });
            assert_eq!(has_orders, expect_orders, "{name}: {notes:?}");
            if !expect_orders {
                assert!(notes
                    .iter()
                    .any(|note| note.contains(name) && note.contains("not extracted")));
            } else {
                assert!(notes.is_empty(), "{name}: {notes:?}");
            }
        }
    }

    #[test]
    fn dynamic_sql_rejects_truncated_text_declarations() {
        let doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("plpgsql"),
                "DECLARE sql_text varchar(8) := 'DELETE FROM customers'; \
                 BEGIN EXECUTE sql_text; END",
            )],
            "",
        );
        let (graph, notes) = build(&doc);
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.dynamic_cleanup"));
        assert!(
            notes.iter().any(|note| note.contains("not extracted")),
            "{notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_invalidates_exec_output_arguments_and_fetch_targets() {
        let mut doc = doc_with_routine(
            vec![
                routine("mutate", Some("sql"), "SELECT 1"),
                routine(
                    "exec_caller",
                    Some("sql"),
                    "BEGIN DECLARE @sql nvarchar(max) = N'DELETE FROM customers'; \
                     EXEC mutate @sql OUTPUT; EXEC(@sql); END",
                ),
                routine(
                    "fetch_caller",
                    Some("plpgsql"),
                    "DECLARE sql_text text := 'DELETE FROM customers'; \
                     DECLARE c CURSOR FOR SELECT id FROM customers; \
                     BEGIN FETCH c INTO sql_text; EXECUTE sql_text; END",
                ),
            ],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (graph, notes) = build(&doc);
        assert!(!graph.edges().iter().any(|edge| {
            (edge.from.as_str() == "public.exec_caller"
                || edge.from.as_str() == "public.fetch_caller")
                && edge.kind == EdgeKind::Writes
        }));
        assert!(notes
            .iter()
            .any(|note| note.contains("exec_caller") && note.contains("not extracted")));
        assert!(notes
            .iter()
            .any(|note| note.contains("fetch_caller") && note.contains("not extracted")));

        let mut callee = routine("mutate", Some("plpgsql"), "SELECT 1");
        callee.kind = "procedure".into();
        let call_doc = doc_with_routine(
            vec![
                callee,
                routine(
                    "call_caller",
                    Some("plpgsql"),
                    "DECLARE sql_text text := 'DELETE FROM customers'; \
                     BEGIN CALL mutate(sql_text); EXECUTE sql_text; END",
                ),
            ],
            "",
        );
        let (call_graph, call_notes) = build(&call_doc);
        assert!(!call_graph.edges().iter().any(|edge| {
            edge.from.as_str() == "public.call_caller" && edge.kind == EdgeKind::Writes
        }));
        assert!(
            call_notes
                .iter()
                .any(|note| note.contains("call_caller") && note.contains("not extracted")),
            "{call_notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_does_not_fold_shadowed_postgres_format() {
        let doc = doc_with_routine(
            vec![
                routine("format", Some("sql"), "SELECT 1"),
                routine(
                    "dynamic_cleanup",
                    Some("plpgsql"),
                    "BEGIN EXECUTE format('DELETE FROM %I', 'customers'); END",
                ),
            ],
            "",
        );
        let (graph, notes) = build(&doc);
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.dynamic_cleanup"));
        assert!(
            notes
                .iter()
                .any(|note| note.contains("dynamic_cleanup") && note.contains("not extracted")),
            "{notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_invalidates_variables_after_a_branch() {
        let doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("plpgsql"),
                "DECLARE sql_text text := 'DELETE FROM customers'; \
                 BEGIN IF true THEN sql_text := 'DELETE FROM orders'; END IF; \
                 EXECUTE sql_text; END",
            )],
            "",
        );
        let (graph, notes) = build(&doc);
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.dynamic_cleanup"
                && edge.kind == EdgeKind::Writes));
        assert!(
            notes
                .iter()
                .any(|note| note.contains("1 body statement(s) not extracted")),
            "{notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_unknown_assignment_and_nested_scope_do_not_guess() {
        for body in [
            "DECLARE sql_text text := 'DELETE FROM customers'; BEGIN sql_text := make_sql(); EXECUTE sql_text; END",
            "DECLARE sql_text text := 'DELETE FROM customers'; BEGIN BEGIN sql_text := 'DELETE FROM orders'; END; EXECUTE sql_text; END",
        ] {
            let doc = doc_with_routine(
                vec![routine("dynamic_cleanup", Some("plpgsql"), body)],
                "",
            );
            let (graph, notes) = build(&doc);
            assert!(!graph
                .edges()
                .iter()
                .any(|edge| edge.from.as_str() == "public.dynamic_cleanup"));
            assert!(notes.iter().any(|note| note.contains("not extracted")), "{notes:?}");
        }
    }

    #[test]
    fn dynamic_sql_invalidates_values_written_by_select_into() {
        let doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("plpgsql"),
                "DECLARE sql_text text := 'DELETE FROM customers'; \
                 BEGIN SELECT body INTO sql_text FROM command_text; EXECUTE sql_text; END",
            )],
            "",
        );
        let (graph, notes) = build(&doc);
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.dynamic_cleanup"));
        assert!(
            notes.iter().any(|note| note.contains("not extracted")),
            "{notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_rejects_format_outside_postgres() {
        let mut doc = doc_with_routine(
            vec![routine(
                "dynamic_cleanup",
                Some("plsql"),
                "BEGIN EXECUTE IMMEDIATE format('DELETE FROM %I', 'customers'); END",
            )],
            "",
        );
        doc.dialect = "oracle".into();
        let (graph, notes) = build(&doc);
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.dynamic_cleanup"));
        assert!(
            notes.iter().any(|note| note.contains("not extracted")),
            "{notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_recovers_complete_quoted_commands_across_dialects() {
        for (dialect, language, command) in [
            (
                "postgres",
                "plpgsql",
                "EXECUTE $sql$UPDATE customers SET name = 'BEGIN; END'$sql$",
            ),
            (
                "postgres",
                "plpgsql",
                "EXECUTE (('UPDATE customers SET name = ''한글'''))",
            ),
            (
                "oracle",
                "plsql",
                "EXECUTE IMMEDIATE q'[UPDATE customers SET name = 'BEGIN; END']'",
            ),
            (
                "oracle",
                "plsql",
                "EXECUTE IMMEDIATE q'!UPDATE customers SET name = '한글'!'",
            ),
            (
                "oracle",
                "plsql",
                "EXECUTE IMMEDIATE q'한UPDATE customers SET name = 'BEGIN; END'한'",
            ),
            (
                "sqlserver",
                "sql",
                "EXEC(N'UPDATE customers SET name = ''BEGIN; END''')",
            ),
            (
                "sqlserver",
                "sql",
                "EXECUTE(N'UPDATE customers SET name = ''한글''')",
            ),
        ] {
            let mut doc = doc_with_routine(
                vec![routine(
                    "dynamic_touch",
                    Some(language),
                    &format!("BEGIN {command}; END"),
                )],
                "",
            );
            set_dialect(&mut doc, dialect);
            let (graph, notes) = build(&doc);
            assert!(notes.is_empty(), "{dialect}: {command}: {notes:?}");
            assert!(
                graph
                    .edges()
                    .iter()
                    .any(|edge| edge.kind == EdgeKind::Writes
                        && edge.from.as_str() == "public.dynamic_touch"
                        && edge.to.as_str().eq_ignore_ascii_case("public.customers")),
                "{dialect}: {command}"
            );
        }
    }

    #[test]
    fn dynamic_sql_recovers_cursor_loop_and_return_queries_with_binding_calls() {
        for command in [
            "RETURN QUERY EXECUTE $q$SELECT id FROM customers WHERE id = $1$q$ USING customer_key()",
            "FOR row IN EXECUTE 'SELECT id FROM customers WHERE id = $1' USING customer_key() LOOP NULL; END LOOP",
            "OPEN cur FOR EXECUTE 'SELECT id FROM customers WHERE id = $1' USING customer_key()",
            "EXECUTE 'SELECT id FROM customers WHERE id = $1' INTO STRICT found_id USING customer_key()",
        ] {
            let doc = doc_with_routine(
                vec![
                    routine("customer_key", Some("sql"), "SELECT 1"),
                    routine("dynamic_read", Some("plpgsql"), &format!("BEGIN {command}; END")),
                ],
                "",
            );
            let (graph, notes) = build(&doc);
            assert!(notes.is_empty(), "{command}: {notes:?}");
            for (kind, target) in [(EdgeKind::Reads, "public.customers"), (EdgeKind::Calls, "public.customer_key")] {
                assert!(graph.edges().iter().any(|edge| edge.kind == kind
                    && edge.from.as_str() == "public.dynamic_read"
                    && edge.to.as_str() == target), "{command}: missing {target}");
            }
        }
    }

    #[test]
    fn dynamic_sql_does_not_resolve_remote_execution_as_local_dependencies() {
        let mut doc = doc_with_routine(
            vec![routine("remote_read", Some("sql"),
                "BEGIN EXEC(N'SELECT id FROM customers') AT linked_db; UPDATE orders SET customer_id = 1; END")],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (graph, notes) = build(&doc);
        assert!(
            notes.iter().any(|note| note.contains("not extracted")),
            "{notes:?}"
        );
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.remote_read"
                && edge.to.as_str() == "public.customers"));
        assert!(graph
            .edges()
            .iter()
            .any(|edge| edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.remote_read"
                && edge.to.as_str() == "public.orders"));
    }

    #[test]
    fn dynamic_sql_does_not_drop_database_qualifiers_for_local_edges() {
        let mut doc = doc_with_routine(
            vec![routine(
                "remote_read",
                Some("sql"),
                "BEGIN EXEC(N'SELECT id FROM otherdb.dbo.customers'); \
                 UPDATE orders SET customer_id = 1; END",
            )],
            "",
        );
        doc.dialect = "sqlserver".into();
        let (graph, notes) = build(&doc);
        assert!(!graph.edges().iter().any(|edge| {
            edge.from.as_str() == "public.remote_read" && edge.to.as_str() == "public.customers"
        }));
        assert!(graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.remote_read"
                && edge.to.as_str() == "public.orders"
        }));
        assert!(
            notes.iter().any(|note| {
                note.contains("otherdb.dbo.customers") && note.contains("database")
            }),
            "{notes:?}"
        );
    }

    #[test]
    fn dynamic_sql_keywords_inside_data_or_comments_are_not_executed() {
        let doc = doc_with_routine(
            vec![
                routine("touch_customer", Some("sql"), "SELECT 1"),
                routine(
                    "message",
                    Some("sql"),
                    "SELECT 'EXECUTE FUNCTION touch_customer(); BEGIN' AS message /* END */",
                ),
            ],
            "",
        );
        let (graph, notes) = build(&doc);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.message"));
    }

    #[test]
    fn dynamic_sql_handles_short_and_empty_bodies_without_panicking() {
        for body in ["x", ";", " "] {
            let doc = doc_with_routine(vec![routine("short_body", Some("plpgsql"), body)], "");
            let (graph, notes) = build(&doc);
            if body == "x" {
                assert!(
                    notes
                        .iter()
                        .any(|note| note.contains("1 body statement(s) not extracted")),
                    "{notes:?}"
                );
            }
            assert!(!graph
                .edges()
                .iter()
                .any(|edge| edge.from.as_str() == "public.short_body"));
        }
    }

    #[test]
    fn dynamic_sql_quote_boundaries_preserve_data_and_quoted_identifiers() {
        for (dialect, body) in [
            (
                "postgres",
                "SELECT E'escaped \\' EXECUTE FUNCTION touch_customer(); BEGIN'",
            ),
            (
                "postgres",
                "SELECT $q$EXECUTE FUNCTION touch_customer(); BEGIN$q$",
            ),
            ("sqlserver", "SELECT id AS [BEGIN] FROM orders"),
        ] {
            let mut doc = doc_with_routine(
                vec![
                    routine("touch_customer", Some("sql"), "SELECT 1"),
                    routine("message", Some("sql"), body),
                ],
                "",
            );
            doc.dialect = dialect.into();
            let (graph, notes) = build(&doc);
            assert!(notes.is_empty(), "{body}: {notes:?}");
            assert!(
                !graph
                    .edges()
                    .iter()
                    .any(|edge| edge.from.as_str() == "public.message"
                        && edge.kind == EdgeKind::Calls)
            );
            if dialect == "sqlserver" {
                assert!(graph
                    .edges()
                    .iter()
                    .any(|edge| edge.from.as_str() == "public.message"
                        && edge.to.as_str() == "public.orders"));
            }
        }
    }

    #[test]
    fn dynamic_sql_incomplete_literals_do_not_become_routine_calls() {
        for command in [
            "EXEC(N'SELECT id FROM customers'",
            "EXEC N'SELECT id FROM customers",
        ] {
            let mut doc = doc_with_routine(
                vec![
                    routine("N", Some("sql"), "SELECT 1"),
                    routine("broken", Some("sql"), command),
                ],
                "",
            );
            doc.dialect = "sqlserver".into();
            let (graph, notes) = build(&doc);
            assert!(!notes.is_empty(), "{command}");
            assert!(!graph
                .edges()
                .iter()
                .any(|edge| edge.from.as_str() == "public.broken"));
        }
    }

    #[test]
    fn plsql의_bare_호출이_calls_간선이_된다() {
        // PL/SQL은 CALL 없이 프로시저를 부른다 — f(...) 꼴을 CALL로 재작성.
        let mut callee = routine(
            "touch_customer",
            Some("plsql"),
            "BEGIN UPDATE customers SET name = name WHERE id = 1; END",
        );
        callee.kind = "procedure".into();
        let doc = doc_with_routine(
            vec![
                callee,
                routine("nightly", Some("plsql"), "BEGIN touch_customer(1); END"),
            ],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Calls
            && e.from.as_str() == "public.nightly"
            && e.to.as_str() == "public.touch_customer"));
    }

    #[test]
    fn plsql의_is_헤더와_선언부를_건너뛴다() {
        // Oracle ALL_SOURCE 원문은 PROCEDURE p IS 헤더를 포함한다.
        let doc = doc_with_routine(
            vec![routine(
                "touch_customer",
                Some("plsql"),
                "PROCEDURE touch_customer IS cnt NUMBER; \
                 BEGIN UPDATE customers SET name = name WHERE id = 1; END;",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.touch_customer"
            && e.to.as_str() == "public.customers"));
    }

    /// COPY FROM은 대상 테이블에 쓰고 COPY TO는 원본 관계를 읽는다. 둘 다
    /// 놓치면 ETL 적재기가 impact에서 조용히 사라진다.
    #[test]
    fn plpgsql의_copy_from은_writes_copy_to는_reads가_된다() {
        let doc = doc_with_routine(
            vec![
                routine(
                    "load_orders",
                    Some("plpgsql"),
                    "BEGIN COPY orders FROM '/tmp/orders.csv' WITH (FORMAT csv); END",
                ),
                routine(
                    "dump_customers",
                    Some("plpgsql"),
                    "BEGIN COPY customers TO '/tmp/customers.csv'; END",
                ),
                routine(
                    "dump_join",
                    Some("plpgsql"),
                    "BEGIN COPY (SELECT o.id FROM orders o JOIN customers c ON c.id = o.customer_id) \
                     TO STDOUT; END",
                ),
            ],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        let has = |kind: EdgeKind, from: &str, to: &str| {
            g.edges()
                .iter()
                .any(|e| e.kind == kind && e.from.as_str() == from && e.to.as_str() == to)
        };
        assert!(has(EdgeKind::Writes, "public.load_orders", "public.orders"));
        assert!(!has(EdgeKind::Reads, "public.load_orders", "public.orders"));
        assert!(has(
            EdgeKind::Reads,
            "public.dump_customers",
            "public.customers"
        ));
        assert!(!has(
            EdgeKind::Writes,
            "public.dump_customers",
            "public.customers"
        ));
        assert!(has(EdgeKind::Reads, "public.dump_join", "public.orders"));
        assert!(has(EdgeKind::Reads, "public.dump_join", "public.customers"));
    }

    #[test]
    fn plpgsql의_perform과_return_query가_reads가_된다() {
        let doc = doc_with_routine(
            vec![routine(
                "report",
                Some("plpgsql"),
                "BEGIN PERFORM id FROM customers; \
                 RETURN QUERY SELECT id FROM orders; END",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.report"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.report"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn plpgsql_몸체의_세미콜론_문자열은_문장을_나누지_않는다() {
        // 'a;b' 안의 ;가 조각을 갈라 뒷 문장이 뭉개지면 UPDATE가 사라진다.
        let doc = doc_with_routine(
            vec![routine(
                "mark",
                Some("plpgsql"),
                "BEGIN UPDATE customers SET name = 'a;b' WHERE id = 1; \
                 UPDATE orders SET customer_id = 2 WHERE id = 1; END",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.mark"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.mark"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn package_body의_멤버_문장이_패키지_정점에_귀속된다() {
        // 멤버별 정점 분리는 미지원 — 대신 멤버 몸체의 간선이 패키지 정점에
        // 붙고, 귀속이 부분적이라는 한계가 보고돼야 한다.
        let mut pkg = routine(
            "order_ops",
            Some("plsql"),
            "PACKAGE BODY order_ops IS \
             PROCEDURE touch(cid IN NUMBER) IS \
             BEGIN UPDATE customers SET name = name WHERE id = cid; END touch; \
             FUNCTION count_all RETURN NUMBER IS n NUMBER; \
             BEGIN SELECT count(*) INTO n FROM orders; RETURN n; END count_all; \
             END order_ops;",
        );
        pkg.kind = "package".into();
        let doc = doc_with_routine(vec![pkg], "");
        let (g, notes) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.order_ops"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.order_ops"
            && e.to.as_str() == "public.orders"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("attributed to the package vertex")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn member_of_멤버는_패키지_아래_정점과_contains_간선이_된다() {
        // member_of가 실린 멤버는 schema.pkg.member 정점이 되고 몸체
        // 간선은 멤버에 귀속된다 — 패키지 정점에는 스펙만 남는다.
        let mut pkg = routine(
            "order_ops",
            Some("plsql"),
            "PACKAGE order_ops IS END order_ops;",
        );
        pkg.kind = "package".into();
        let mut touch = routine(
            "touch",
            Some("plsql"),
            "PROCEDURE touch(cid IN NUMBER) IS \
             BEGIN UPDATE customers SET name = name WHERE id = cid; END touch;",
        );
        touch.kind = "procedure".into();
        touch.member_of = Some("order_ops".into());
        let mut count_all = routine(
            "count_all",
            Some("plsql"),
            "FUNCTION count_all RETURN NUMBER IS n NUMBER; \
             BEGIN SELECT count(*) INTO n FROM orders; RETURN n; END count_all;",
        );
        count_all.member_of = Some("order_ops".into());
        let doc = doc_with_routine(vec![pkg, touch, count_all], "");
        let (g, _) = build(&doc);
        // 멤버 정점 + 패키지→멤버 contains.
        assert!(g
            .vertex(&VertexId::from_raw("public.order_ops.touch"))
            .is_some());
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Contains
            && e.from.as_str() == "public.order_ops"
            && e.to.as_str() == "public.order_ops.touch"));
        // 멤버 몸체 간선은 멤버에 귀속 — 패키지 정점에는 붙지 않는다.
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.order_ops.touch"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.order_ops.count_all"
            && e.to.as_str() == "public.orders"));
        assert!(!g
            .edges()
            .iter()
            .any(|e| e.from.as_str() == "public.order_ops" && e.kind != EdgeKind::Contains));
    }

    #[test]
    fn pkg_member_꼴_호출은_멤버_정점으로_해석된다() {
        // CALL order_ops.touch()의 qualifier는 스키마가 아니라 패키지다.
        let mut pkg = routine(
            "order_ops",
            Some("plsql"),
            "PACKAGE order_ops IS END order_ops;",
        );
        pkg.kind = "package".into();
        let mut touch = routine(
            "touch",
            Some("plsql"),
            "PROCEDURE touch IS BEGIN NULL; END touch;",
        );
        touch.kind = "procedure".into();
        touch.member_of = Some("order_ops".into());
        let caller = routine("nightly", Some("plsql"), "BEGIN order_ops.touch(1); END");
        let doc = doc_with_routine(vec![pkg, touch, caller], "");
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Calls
            && e.from.as_str() == "public.nightly"
            && e.to.as_str() == "public.order_ops.touch"));
    }

    #[test]
    fn inferred_간선은_fk_없는_이름_규칙만_추정한다() {
        // shipments.product_id는 선언 FK가 없어 추정되고, order_items.product_id는
        // 선언 FK가 있어 추정 대상이 아니다. customer+customers 양쪽이 있으면
        // 모호라 추측하지 않는다.
        let mut order_items = table(
            "order_items",
            vec![col("id", 1), col("product_id", 2), col("qty", 3)],
        );
        order_items.constraints.push(ConstraintDoc {
            name: "oi_fk".into(),
            kind: "fk".into(),
            columns: vec!["product_id".into()],
            referenced: None,
        });
        let doc = CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "postgres".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "public".into(),
                routines: vec![],
                objects: vec![
                    table("customers", vec![col("id", 1), col("name", 2)]),
                    table("products", vec![col("id", 1)]),
                    table("shipments", vec![col("id", 1), col("product_id", 2)]),
                    order_items,
                    // customer와 customers가 공존해 customer_id 후보가 모호.
                    table("customer", vec![col("id", 1)]),
                    table("returns", vec![col("id", 1), col("customer_id", 2)]),
                ],
            }],
        };
        let mut g = schemagraph_source::graph::document_to_graph(&doc);
        let (made, notes) = enrich_inferred(&mut g, &doc);
        assert_eq!(made, 1);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Inferred
            && e.from.as_str() == "public.shipments"
            && e.to.as_str() == "public.products"));
        // 선언 FK가 있는 product_id는 추정하지 않는다.
        assert!(!g
            .edges()
            .iter()
            .any(|e| e.kind == EdgeKind::Inferred && e.from.as_str() == "public.order_items"));
        // 모호한 customer_id(returns)는 추측하지 않고 수만 센다.
        assert!(!g
            .edges()
            .iter()
            .any(|e| e.kind == EdgeKind::Inferred && e.from.as_str() == "public.returns"));
        assert!(
            notes.iter().any(|n| n.contains("ambiguous")),
            "notes: {notes:?}"
        );
        // inferred는 의존성 질의 근거가 아니다.
        assert!(!EdgeKind::Inferred.is_dependency());
    }

    #[test]
    fn plpgsql의_select_into_변수는_테이블로_오인되지_않는다() {
        // SELECT .. INTO n은 변수 귀속 — 벗기지 않으면 n이 테이블처럼
        // 보여 "카탈로그에 없음" 노이즈가 된다.
        let doc = doc_with_routine(
            vec![routine(
                "order_count",
                Some("plpgsql"),
                "DECLARE n int; BEGIN SELECT count(*) INTO n FROM orders; \
                 RETURN n; END",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.order_count"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn trigger의_execute_function이_calls_간선이_된다() {
        let doc = doc_with_routine(
            vec![routine("trg_orders_touch_fn", Some("plpgsql"), "BEGIN END")],
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders EXECUTE FUNCTION trg_orders_touch_fn()",
        );
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Calls
            && e.from.as_str() == "public.orders.trg_touch"
            && e.to.as_str() == "public.trg_orders_touch_fn"));
    }

    #[test]
    fn 없는_routine_호출은_유령을_만들지_않고_notes를_남긴다() {
        let doc = doc_with_routine(
            vec![],
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders EXECUTE FUNCTION ghost_fn()",
        );
        let (g, notes) = build(&doc);
        assert!(!g.edges().iter().any(|e| e.kind == EdgeKind::Calls));
        assert!(notes.iter().any(|n| n.contains("ghost_fn")));
    }

    #[test]
    fn routine_몸체의_함수_호출이_calls_간선이_된다() {
        let doc = doc_with_routine(
            vec![
                routine("order_count", Some("sql"), "SELECT count(*) FROM orders"),
                routine(
                    "daily_report",
                    Some("sql"),
                    "SELECT order_count() FROM orders LIMIT 1",
                ),
            ],
            "",
        );
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Calls
            && e.from.as_str() == "public.daily_report"
            && e.to.as_str() == "public.order_count"));
    }

    #[test]
    fn 내장_함수는_calls도_notes도_만들지_않는다() {
        let doc = doc_with_routine(
            vec![routine(
                "order_count",
                Some("sql"),
                "SELECT count(*), coalesce(max(total), 0) FROM orders",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(!g.edges().iter().any(|e| e.kind == EdgeKind::Calls));
        assert!(
            !notes
                .iter()
                .any(|n| n.contains("count") || n.contains("coalesce")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn call_문장의_프로시저가_calls_간선이_된다() {
        let mut proc = routine(
            "touch_customer",
            Some("sql"),
            "UPDATE customers SET name = name WHERE id = 1",
        );
        proc.kind = "procedure".into();
        let doc = doc_with_routine(
            vec![
                proc,
                routine("nightly", Some("sql"), "CALL touch_customer(1)"),
            ],
            "",
        );
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Calls
            && e.from.as_str() == "public.nightly"
            && e.to.as_str() == "public.touch_customer"));
    }

    #[test]
    fn 오버로드가_모호하면_간선을_생략하고_notes를_남긴다() {
        // 양쪽 다 시그니처가 있으면 이름만으로는 못 고른다 — 정점 id가
        // `name(sig)` 꼴이라 정확 일치가 없고 이름 매치만 2개다.
        let mut int_ver = routine("touch_customer", Some("plpgsql"), "BEGIN END");
        int_ver.signature = Some("integer".into());
        let mut text_ver = routine("touch_customer", Some("plpgsql"), "BEGIN END");
        text_ver.signature = Some("text".into());
        let doc = doc_with_routine(
            vec![int_ver, text_ver],
            "CREATE TRIGGER trg_touch AFTER INSERT ON orders EXECUTE FUNCTION touch_customer()",
        );
        let (g, notes) = build(&doc);
        assert!(!g.edges().iter().any(|e| e.kind == EdgeKind::Calls));
        assert!(notes.iter().any(|n| n.contains("overloads")));
        // 간선 대신 진단 하나가 두 후보를 싣는다 — note 문구로 같은 진단을 또 만들지 않는다.
        let trigger = g
            .analysis()
            .get(&VertexId::from_raw("public.orders.trg_touch"))
            .expect("trigger analysis");
        let ambiguous: Vec<_> = trigger
            .diagnostics
            .iter()
            .filter(|d| d.message.contains("overloads"))
            .collect();
        assert_eq!(ambiguous.len(), 1, "{:?}", trigger.diagnostics);
        assert_eq!(ambiguous[0].code, "SG_BODY_PARTIAL");
        assert_eq!(
            ambiguous[0]
                .candidates
                .iter()
                .map(VertexId::as_str)
                .collect::<Vec<_>>(),
            [
                "public.touch_customer(integer)",
                "public.touch_customer(text)"
            ]
        );
    }

    #[test]
    fn 해석된_호출의_진단에는_후보를_싣지_않는다() {
        let mut int_ver = routine("touch_customer", Some("plpgsql"), "BEGIN END");
        int_ver.signature = Some("integer".into());
        let doc = doc_with_routine(
            vec![
                int_ver,
                routine("nightly", Some("sql"), "SELECT touch_customer(1)"),
            ],
            "",
        );
        let (g, _) = build(&doc);
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Calls
            && e.from.as_str() == "public.nightly"
            && e.to.as_str() == "public.touch_customer(integer)"));
        assert!(g
            .analysis()
            .values()
            .flat_map(|analysis| &analysis.diagnostics)
            .all(|diagnostic| diagnostic.candidates.is_empty()));
    }

    #[test]
    fn db2_sql_routine_전문에서_정적_dml을_추출한다() {
        let mut routine = routine(
            "touch_customer",
            Some("sql"),
            "CREATE PROCEDURE touch_customer(IN customer INTEGER) \
             LANGUAGE SQL MODIFIES SQL DATA \
             UPDATE customers SET name = 'touched' WHERE id = customer",
        );
        routine.kind = "procedure".into();
        let mut doc = doc_with_routine(vec![routine], "");
        set_dialect(&mut doc, "db2");
        let (graph, notes) = build(&doc);
        assert!(
            graph.edges().iter().any(|edge| {
                edge.kind == EdgeKind::Writes
                    && edge.from.as_str() == "public.touch_customer"
                    && edge.to.as_str() == "public.CUSTOMERS"
            }),
            "edges: {:?}, notes: {:?}",
            graph.edges(),
            notes
        );
        assert!(object_notes(&notes).is_empty(), "notes: {notes:?}");
    }

    #[test]
    fn db2_begin_atomic과_주석속_가짜_sql을_구분한다() {
        let mut routine = routine(
            "touch_customer",
            Some("sql"),
            "CREATE PROCEDURE touch_customer() LANGUAGE SQL \
             BEGIN ATOMIC \
               -- UPDATE ghost_table SET value = 1;\n\
               UPDATE customers SET name = 'observed'; \
             END",
        );
        routine.kind = "procedure".into();
        let mut doc = doc_with_routine(vec![routine], "");
        set_dialect(&mut doc, "db2");
        let (graph, notes) = build(&doc);
        assert!(
            graph.edges().iter().any(|edge| {
                edge.kind == EdgeKind::Writes
                    && edge.from.as_str() == "public.touch_customer"
                    && edge.to.as_str() == "public.CUSTOMERS"
            }),
            "edges: {:?}, notes: {:?}",
            graph.edges(),
            notes
        );
        assert!(!graph
            .vertices()
            .any(|vertex| vertex.id.as_str().contains("ghost_table")));
        assert!(notes.is_empty(), "notes: {notes:?}");
    }

    #[test]
    fn informix_spl_routine_header와_body를_분리한다() {
        let mut routine = routine(
            "touch_customer",
            Some("spl"),
            "CREATE PROCEDURE touch_customer(customer INTEGER) \
             RETURNING INTEGER; \
             DEFINE marker INTEGER; \
             UPDATE customers SET name = 'observed' WHERE id = customer; \
             RETURN 1; \
             END PROCEDURE",
        );
        routine.kind = "procedure".into();
        let mut doc = doc_with_routine(vec![routine], "");
        doc.dialect = "informix".into();
        let (graph, notes) = build(&doc);
        assert!(graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.touch_customer"
                && edge.to.as_str() == "public.customers"
        }));
        assert!(object_notes(&notes).is_empty(), "notes: {notes:?}");
    }

    #[test]
    fn informix_trigger_wrapper의_static_dml이_writes가_된다() {
        let mut doc =
            doc_with_trigger("(UPDATE customers SET name = 'observed' WHERE id = NEW.customer_id)");
        doc.dialect = "informix".into();
        let (graph, notes) = build(&doc);
        assert!(graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "main.orders.trg_touch"
                && edge.to.as_str() == "main.customers"
        }));
        assert!(notes.is_empty(), "notes: {notes:?}");
    }

    #[test]
    fn db2_unrecognized_external_body는_추측하지_않고_미추출로_센다() {
        let routine = routine(
            "external_marker",
            Some("c"),
            "CREATE FUNCTION external_marker() LANGUAGE C EXTERNAL NAME 'x UPDATE ghost_table'",
        );
        let mut doc = doc_with_routine(vec![routine], "");
        doc.dialect = "db2".into();
        let (graph, notes) = build(&doc);
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.external_marker"));
        assert!(notes.iter().any(|note| note.contains("language c")));
    }

    #[test]
    fn db2_비sql_language는_body가_sql처럼_보여도_건너뛴다() {
        let routine = routine(
            "external_marker",
            Some("c"),
            "CREATE FUNCTION external_marker() LANGUAGE C UPDATE customers SET name = 'x'",
        );
        let mut doc = doc_with_routine(vec![routine], "");
        doc.dialect = "db2".into();
        let (graph, notes) = build(&doc);
        assert!(!graph
            .edges()
            .iter()
            .any(|edge| edge.from.as_str() == "public.external_marker"));
        assert!(notes.iter().any(|note| note.contains("language c")));
    }

    #[test]
    fn informix_반환형없는_procedure와_define뒤_dml을_추출한다() {
        let mut routine = routine(
            "touch_customer",
            Some("spl"),
            "CREATE PROCEDURE touch_customer(customer INTEGER) \
             DEFINE marker INTEGER; \
             UPDATE customers SET name = 'observed' WHERE id = customer; \
             END PROCEDURE",
        );
        routine.kind = "procedure".into();
        let mut doc = doc_with_routine(vec![routine], "");
        doc.dialect = "informix".into();
        let (graph, notes) = build(&doc);
        assert!(graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "public.touch_customer"
                && edge.to.as_str() == "public.customers"
        }));
        assert!(object_notes(&notes).is_empty(), "notes: {notes:?}");
    }

    #[test]
    fn informix_full_trigger_wrapper에서_action을_추출한다() {
        let mut doc = doc_with_trigger(
            "CREATE TRIGGER orders_touch INSERT ON orders \
             REFERENCING NEW AS n FOR EACH ROW \
             (-- UPDATE ghost_table SET value = 1;\n\
              UPDATE customers SET name = 'observed' WHERE id = n.customer_id)",
        );
        doc.dialect = "informix".into();
        let (graph, notes) = build(&doc);
        assert!(graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "main.orders.trg_touch"
                && edge.to.as_str() == "main.customers"
        }));
        assert!(notes.is_empty(), "notes: {notes:?}");
    }

    #[test]
    fn informix_jdbc_raw_trigger의_qualified_assignment와_세미콜론을_추출한다() {
        let mut doc = doc_with_trigger(
            "create trigger \"informix\".orders_touch insert on \"informix\".orders \
             referencing new as n \
             for each row \
             ( update \"informix\".customers \
               set \"informix\".customers.name = 'observed' \
               where (id = n.customer_id ) );",
        );
        doc.dialect = "informix".into();
        doc.schemas[0].name = "informix".into();
        let (graph, notes) = build(&doc);
        assert!(graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "informix.orders.trg_touch"
                && edge.to.as_str() == "informix.customers"
        }));
        assert!(
            graph.edges().iter().any(|edge| {
                edge.kind == EdgeKind::Reads
                    && edge.from.as_str() == "informix.orders.trg_touch"
                    && edge.to.as_str() == "informix.orders.customer_id"
            }),
            "edges: {:?}, notes: {:?}",
            graph.edges(),
            notes
        );
        assert!(
            !notes.iter().any(|note| note.contains("parsing failed")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn informix_malformed_full_trigger_wrapper는_limitation을_남긴다() {
        let mut doc = doc_with_trigger(
            "create trigger \"informix\".orders_touch insert on \"informix\".orders \
             referencing new as n for each row ( update ((( broken );",
        );
        doc.dialect = "informix".into();
        doc.schemas[0].name = "informix".into();
        let (graph, notes) = build(&doc);
        assert!(!graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes && edge.from.as_str() == "informix.orders.trg_touch"
        }));
        assert!(notes.iter().any(|note| note.contains("parse failed")));
    }

    #[test]
    fn informix_row_alias_rewrite_preserves_unicode_and_qualified_names() {
        let text = "한글 = n.id; 한n.id; schema.n.id; foo$n.id; 'n.id'; n.id";
        assert_eq!(
            replace_trigger_alias(text, "n"),
            "한글 = NEW.id; 한n.id; schema.n.id; foo$n.id; 'n.id'; NEW.id"
        );
    }

    #[test]
    fn db2_full_trigger_wrapper에서_mode뒤_dml을_추출한다() {
        let mut doc = doc_with_trigger(
            "CREATE TRIGGER orders_touch AFTER INSERT ON orders \
             REFERENCING NEW AS n FOR EACH ROW MODE DB2SQL \
             -- UPDATE ghost_table SET value = 1;\n\
             UPDATE customers SET name = 'observed' WHERE id = n.customer_id",
        );
        set_dialect(&mut doc, "db2");
        let (graph, notes) = build(&doc);
        assert!(graph.edges().iter().any(|edge| {
            edge.kind == EdgeKind::Writes
                && edge.from.as_str() == "main.ORDERS.trg_touch"
                && edge.to.as_str() == "main.CUSTOMERS"
        }));
        assert!(object_notes(&notes).is_empty(), "notes: {notes:?}");
    }

    /// 대문자 카탈로그를 소문자 PL/SQL 몸체가 참조·호출하는 Oracle 문서 —
    /// 관계마다 ci 해석, 호출마다 routine·패키지 멤버 해석을 탄다.
    fn oracle_resolution_doc(procedures: usize) -> CatalogDocument {
        let mut package = routine("PKG", Some("plsql"), "PACKAGE pkg IS END pkg;");
        package.kind = "package".into();
        let mut touch = routine(
            "TOUCH",
            Some("plsql"),
            "PROCEDURE touch IS BEGIN NULL; END touch;",
        );
        touch.kind = "procedure".into();
        touch.member_of = Some("PKG".into());
        let mut routines = vec![package, touch];
        for index in 0..procedures {
            let mut procedure = routine(
                &format!("P{index}"),
                Some("plsql"),
                &format!(
                    "BEGIN UPDATE orders SET id = 1 WHERE customer_id = 0; \
                     INSERT INTO customers(id) SELECT id FROM orders; p{}(1); pkg.touch(); END;",
                    (index + 1) % procedures
                ),
            );
            procedure.kind = "procedure".into();
            routines.push(procedure);
        }
        CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "oracle".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "APP".into(),
                routines,
                objects: vec![
                    table("ORDERS", vec![col("ID", 1), col("CUSTOMER_ID", 2)]),
                    table("CUSTOMERS", vec![col("ID", 1), col("NAME", 2)]),
                ],
            }],
        }
    }

    fn has_edge(g: &Graph, from: &str, to: &str, kind: EdgeKind) -> bool {
        g.edges()
            .iter()
            .any(|e| e.from.as_str() == from && e.to.as_str() == to && e.kind == kind)
    }

    #[test]
    fn 이름_해석은_참조_수와_무관하게_정점을_몇_번만_훑는다() {
        for procedures in [4, 16] {
            let doc = oracle_resolution_doc(procedures);
            take_vertex_scans();
            let (g, notes) = build(&doc);
            let scans = take_vertex_scans();
            // ci id 색인과 ci routine 색인 — 참조·호출 수와 무관한 상수다.
            assert!(scans <= 3, "{procedures} procedures: {scans} vertex scans");
            for index in 0..procedures {
                let from = format!("APP.P{index}");
                assert!(
                    has_edge(&g, &from, "APP.ORDERS", EdgeKind::Writes),
                    "{notes:?}"
                );
                assert!(has_edge(&g, &from, "APP.CUSTOMERS", EdgeKind::Writes));
                assert!(has_edge(&g, &from, "APP.ORDERS", EdgeKind::Reads));
                let next = format!("APP.P{}", (index + 1) % procedures);
                assert!(has_edge(&g, &from, &next, EdgeKind::Calls), "{notes:?}");
                assert!(
                    has_edge(&g, &from, "APP.PKG.TOUCH", EdgeKind::Calls),
                    "{notes:?}"
                );
            }
        }
        // SQL 식 안의 호출은 Binder가 정확한 이름으로 해석한다.
        let callers: Vec<_> = (0..16)
            .map(|index| {
                routine(
                    &format!("f{index}"),
                    Some("sql"),
                    &format!("SELECT f{}(1) + f{}(2)", (index + 1) % 16, (index + 2) % 16),
                )
            })
            .collect();
        take_vertex_scans();
        let (g, notes) = build(&doc_with_routine(callers, ""));
        assert!(take_vertex_scans() <= 1);
        assert!(
            has_edge(&g, "public.f0", "public.f1", EdgeKind::Calls),
            "{notes:?}"
        );
        assert!(
            has_edge(&g, "public.f15", "public.f1", EdgeKind::Calls),
            "{notes:?}"
        );
    }

    /// 색인 이전의 선형 탐색 — 색인 해석이 같은 후보를 고르는지 대조하는 기준이다.
    fn linear_vertex_hit(g: &Graph, id: &VertexId, ci: bool) -> Option<VertexId> {
        if g.vertex(id).is_some() {
            return Some(id.clone());
        }
        if !ci {
            return None;
        }
        let mut hits = g
            .vertices()
            .map(|v| &v.id)
            .filter(|v| v.as_str().eq_ignore_ascii_case(id.as_str()));
        let first = hits.next()?;
        hits.next().is_none().then(|| first.clone())
    }

    fn linear_renamed(
        g: &Graph,
        base: VertexId,
        kind: VertexKind,
        suffix: &str,
        ci: bool,
    ) -> Option<VertexId> {
        let renamed = VertexId::from_raw(&format!("{}@{suffix}", base.as_str()));
        [base, renamed]
            .into_iter()
            .filter_map(|id| linear_vertex_hit(g, &id, ci))
            .find(|id| g.vertex(id).map(|v| v.kind == kind).unwrap_or(false))
    }

    fn linear_name_eq(a: &str, b: &str, ci: bool) -> bool {
        a == b || (ci && a.eq_ignore_ascii_case(b))
    }

    fn linear_routine(g: &Graph, schema: &str, name: &str, ci: bool) -> Vec<VertexId> {
        g.vertices()
            .filter(|v| {
                linear_name_eq(&v.schema, schema, ci)
                    && linear_name_eq(&v.name, name, ci)
                    && matches!(
                        v.kind,
                        VertexKind::Function | VertexKind::Procedure | VertexKind::Package
                    )
            })
            .map(|v| v.id.clone())
            .collect()
    }

    fn linear_pkg_member(
        g: &Graph,
        schema: &str,
        pkg: &str,
        name: &str,
        ci: bool,
    ) -> Vec<VertexId> {
        let base = VertexId::routine(schema, Some(pkg), name, None);
        if let Some(id) = linear_renamed(g, base.clone(), VertexKind::Procedure, "procedure", ci)
            .or_else(|| linear_renamed(g, base, VertexKind::Function, "function", ci))
        {
            return vec![id];
        }
        let package_id = VertexId::object(schema, pkg);
        g.vertices()
            .filter(|v| {
                linear_name_eq(&v.name, name, ci)
                    && matches!(v.kind, VertexKind::Procedure | VertexKind::Function)
                    && v.id.parent().as_ref() == Some(&package_id)
            })
            .map(|v| v.id.clone())
            .collect()
    }

    /// RoutineHit을 후보 목록과 같은 모양으로 바꿔 비교한다.
    fn hit_shape(hit: RoutineHit) -> (usize, Option<VertexId>) {
        match hit {
            RoutineHit::None => (0, None),
            RoutineHit::One(id) => (1, Some(id)),
            RoutineHit::Ambiguous(candidates) => (candidates.len(), None),
        }
    }

    fn candidate_shape(candidates: Vec<VertexId>) -> (usize, Option<VertexId>) {
        match candidates.as_slice() {
            [only] => (1, Some(only.clone())),
            many => (many.len(), None),
        }
    }

    #[test]
    fn 색인_해석은_선형_탐색과_같은_후보를_고른다() {
        let mut routines = Vec::new();
        for (name, kind, signature, member_of) in [
            ("F", "function", None, None),
            ("f", "function", None, None),
            ("G", "function", Some("integer"), None),
            ("G", "function", Some("text"), None),
            ("g", "procedure", None, None),
            ("PKG", "package", None, None),
            ("M", "procedure", None, Some("PKG")),
            ("M", "function", Some("integer"), Some("PKG")),
            ("N", "function", None, Some("PKG")),
            ("K", "function", Some("integer"), Some("PKG")),
            ("K", "function", Some("text"), Some("PKG")),
            ("pkg", "package", None, None),
            ("m", "procedure", None, Some("pkg")),
            ("ORDERS", "function", None, None),
        ] {
            let mut doc_routine = routine(name, Some("plsql"), "BEGIN NULL; END");
            doc_routine.kind = kind.into();
            doc_routine.signature = signature.map(str::to_owned);
            doc_routine.member_of = member_of.map(str::to_owned);
            routines.push(doc_routine);
        }
        let mut other = routine("F", Some("plsql"), "BEGIN NULL; END");
        other.kind = "procedure".into();
        let doc = CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "oracle".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![
                SchemaDoc {
                    name: "APP".into(),
                    routines,
                    objects: vec![
                        table("ORDERS", vec![col("ID", 1), col("id", 2)]),
                        table("orders", vec![col("ID", 1)]),
                        table("Orders", vec![col("ID", 1)]),
                        table("CUSTOMERS", vec![col("ID", 1)]),
                    ],
                },
                SchemaDoc {
                    name: "app".into(),
                    routines: vec![other],
                    objects: vec![table("customers", vec![col("id", 1)])],
                },
            ],
        };
        let g = schemagraph_source::graph::document_to_graph(&doc);
        let index = VertexIndex::default();
        let mut ids: Vec<VertexId> = g.vertices().map(|v| v.id.clone()).collect();
        let variants: Vec<VertexId> = ids
            .iter()
            .flat_map(|id| {
                [
                    VertexId::from_raw(&id.as_str().to_ascii_lowercase()),
                    VertexId::from_raw(&id.as_str().to_ascii_uppercase()),
                ]
            })
            .collect();
        ids.extend(variants);
        ids.push(VertexId::from_raw("APP.MISSING"));
        let schemas = ["APP", "app", "App", "OTHER"];
        let names = [
            "F", "f", "G", "g", "K", "k", "M", "m", "N", "n", "PKG", "pkg", "ORDERS", "orders", "X",
        ];
        // 비교가 후보 0개·1개·2개 이상과 ci에서만 찾는 경우를 모두 지나는지도 센다.
        let mut routine_shapes = BTreeSet::new();
        let mut member_shapes = BTreeSet::new();
        let mut folded_only_hits = 0;
        for ci in [false, true] {
            let lookup = index.lookup(ci);
            for id in &ids {
                let expected = linear_vertex_hit(&g, id, ci);
                folded_only_hits += usize::from(expected.is_some() && g.vertex(id).is_none());
                assert_eq!(vertex_hit(&g, id, lookup), expected, "{id} ci={ci}");
            }
            for schema in schemas {
                for name in names {
                    let expected = candidate_shape(linear_routine(&g, schema, name, ci));
                    routine_shapes.insert((ci, expected.0.min(2)));
                    assert_eq!(
                        hit_shape(resolve_routine(&g, schema, name, lookup)),
                        expected,
                        "{schema}.{name} ci={ci}"
                    );
                    for pkg in ["PKG", "pkg", "Pkg", "X"] {
                        let expected =
                            candidate_shape(linear_pkg_member(&g, schema, pkg, name, ci));
                        member_shapes.insert((ci, expected.0.min(2)));
                        assert_eq!(
                            hit_shape(resolve_pkg_member(&g, schema, pkg, name, lookup)),
                            expected,
                            "{schema}.{pkg}.{name} ci={ci}"
                        );
                    }
                }
            }
        }
        assert_eq!(routine_shapes.len(), 6, "{routine_shapes:?}");
        assert_eq!(member_shapes.len(), 6, "{member_shapes:?}");
        assert!(folded_only_hits > 0);
    }

    /// 같은 테이블에 쓰는 단일 행 INSERT `rows`개 뒤에, 공백만 다른 사본을 덧붙인다.
    fn repeated_insert_body(rows: usize, duplicates: &[usize]) -> String {
        let mut body: String = (0..rows)
            .map(|row| format!("INSERT INTO orders (id, customer_id) VALUES ({row}, {row});\n"))
            .collect();
        for row in duplicates {
            body.push_str(&format!(
                "INSERT  INTO orders (id, customer_id)\n VALUES ({row}, {row});\n"
            ));
        }
        body
    }

    #[test]
    fn dml_문장_중복_확인은_해시가_같은_후보와만_비교한다() {
        let body = repeated_insert_body(2_000, &[7, 1_999]);
        work::take_compared_statements();
        let parsed = parse_routine_body(&GenericDialect {}, &body, NameRules::default())
            .expect("INSERT만 있는 몸체");
        // 위치만 다른 사본은 합쳐지고 처음 나온 순서가 그대로 남는다.
        assert_eq!(parsed.dml_statements.len(), 2_000);
        let leading: Vec<String> = parsed
            .dml_statements
            .iter()
            .take(2)
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            leading,
            [
                "INSERT INTO orders (id, customer_id) VALUES (0, 0)",
                "INSERT INTO orders (id, customer_id) VALUES (1, 1)"
            ]
        );
        // 문장 전체를 비교하는 일은 실제 사본 두 개와 드문 해시 충돌에만 생긴다.
        let compared = work::take_compared_statements();
        assert!(compared <= 4, "statement comparisons: {compared}");
    }

    #[test]
    fn 위치만_다른_같은_dml은_컬럼_근거를_한_번만_남긴다() {
        let doc = doc_with_routine(
            vec![routine(
                "touch_customer",
                Some("sql"),
                "UPDATE customers SET name = 'x' WHERE id = 1; \
                 UPDATE  customers SET name = 'x'\n WHERE id = 1; \
                 UPDATE customers SET name = 'y' WHERE id = 2",
            )],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        let writes = g
            .edges()
            .into_iter()
            .find(|e| {
                e.kind == EdgeKind::Writes
                    && e.from.as_str() == "public.touch_customer"
                    && e.to.as_str() == "public.customers.name"
            })
            .expect("컬럼 쓰기 간선");
        // 서로 다른 UPDATE 두 개만 근거가 된다.
        assert_eq!(writes.evidence.len(), 2, "{:?}", writes.evidence);
    }

    #[test]
    fn 긴_union_all_insert는_복제하지_않고_쓰기_대상을_모은다() {
        // Oracle·구 SQL Server의 다중 행 INSERT 관용구다. 문장을 복제하면 집합 연산
        // 사슬 길이만큼 재귀해 기본 테스트 스레드(2MiB)의 스택이 넘친다.
        let rows: Vec<String> = (0..3_000)
            .map(|row| format!("SELECT {row} FROM customers"))
            .collect();
        let body = format!("INSERT INTO orders (id) {}", rows.join(" UNION ALL "));
        let parsed = parse_routine_body(&GenericDialect {}, &body, NameRules::default())
            .expect("INSERT SELECT");
        assert_eq!(parsed.dml_statements.len(), 1);
        assert_eq!(parsed.writes, [(None, "orders".to_owned())]);
        assert_eq!(parsed.reads, [(None, "customers".to_owned())]);
    }

    #[test]
    fn 집합_연산자가_상한을_넘는_뷰는_파싱하지_않고_센_수를_남긴다() {
        let terms = parse_limits::MAX_SET_OPERATORS + 2;
        let doc = doc_with_view(&vec!["SELECT id FROM orders"; terms].join(" UNION ALL "));
        let (g, notes) = build(&doc);
        let expected = format!(
            "statement 1 has {} set operators, over the {} analysis limit",
            terms - 1,
            parse_limits::MAX_SET_OPERATORS
        );
        assert!(
            notes.iter().any(|note| note.contains(&expected)),
            "notes: {notes:?}"
        );
        let view = VertexId::object("main", "order_totals");
        assert_eq!(
            g.analysis()[&view].state,
            schemagraph_core::AnalysisState::Unsupported
        );
    }

    #[test]
    fn 이항_연산자가_상한을_넘는_routine은_미추출로_센다() {
        // `id = n OR …` 항마다 연산자가 둘이다 — 50,001항이면 100,001개로 상한을 넘는다.
        let terms = parse_limits::MAX_INFIX_OPERATORS / 2 + 1;
        let condition: Vec<String> = (0..terms).map(|term| format!("id = {term}")).collect();
        let body = format!("SELECT id FROM orders WHERE {}", condition.join(" OR "));
        let doc = doc_with_routine(vec![routine("wide_filter", Some("sql"), &body)], "");
        let (_g, notes) = build(&doc);
        let expected = format!(
            "statement 1 has an operator chain of {} infix operators, over the {} analysis limit",
            terms * 2 - 1,
            parse_limits::MAX_INFIX_OPERATORS
        );
        assert!(
            notes
                .iter()
                .any(|note| note.contains("wide_filter") && note.contains(&expected)),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn 갈래가_상한보다_많아도_사슬이_없는_case_뷰는_분석한다() {
        // 갈래마다 연산자가 하나라 문장 전체로 합하면 상한을 넘지만, 갈래는 sqlparser가
        // Vec으로 모으는 형제 원소라 트리가 깊어지지 않는다.
        let arms: String = (0..=parse_limits::MAX_INFIX_OPERATORS)
            .map(|arm| format!(" WHEN id = {arm} THEN 'v{arm}'"))
            .collect();
        let mut doc = doc_with_view(&format!("SELECT CASE{arms} END AS a FROM orders"));
        doc.schemas[0].objects[2].columns = vec![col("a", 1)];
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        let view = VertexId::object("main", "order_totals");
        assert_eq!(
            g.analysis()[&view].state,
            schemagraph_core::AnalysisState::Complete
        );
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from == view
            && e.to.as_str() == "main.orders"));
    }

    #[test]
    fn 세미콜론_없이_이어진_tsql_문장은_합이_상한을_넘어도_분석한다() {
        // 문장마다 연산자가 백여 개라 몸체 전체로 합하면 상한을 넘지만, sqlparser는 IF 블록
        // 안의 문장을 형제 목록으로 모으므로 사슬은 문장 하나 길이다. 사슬을 더 길게 하면
        // 디버그 빌드의 기본 테스트 스레드(2MiB)가 사슬 재귀로 넘친다.
        let increments = " + 1".repeat(100);
        let statements = parse_limits::MAX_INFIX_OPERATORS / 100 + 1;
        let block =
            format!("UPDATE orders SET customer_id = customer_id{increments} WHERE id = 1 ")
                .repeat(statements);
        let body = format!("CREATE PROCEDURE touch AS BEGIN IF 1 = 1 BEGIN {block}END; END");
        let mut doc = doc_with_routine(vec![routine("touch", Some("sql"), &body)], "");
        doc.dialect = "sqlserver".into();
        let (g, notes) = build(&doc);
        assert!(
            !notes.iter().any(|note| note.contains("analysis limit")),
            "notes: {notes:?}"
        );
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.touch"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn 상한_안의_긴_union_뷰는_재귀_없이_출처를_합친다() {
        // 왼쪽 깊은 집합 연산 사슬을 재귀로 내려가면 기본 테스트 스레드(2MiB)가 넘친다.
        let terms: Vec<&str> = (0..5_000)
            .map(|term| {
                if term % 2 == 0 {
                    "SELECT id AS a FROM orders"
                } else {
                    "SELECT customer_id FROM orders"
                }
            })
            .collect();
        let mut doc = doc_with_view(&terms.join(" UNION ALL "));
        doc.schemas[0].objects[2].columns = vec![col("a", 1)];
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        let mut sources: Vec<String> = g
            .edges()
            .into_iter()
            .filter(|e| e.kind == EdgeKind::DerivesFrom && e.from.as_str() == "main.order_totals.a")
            .map(|e| e.to.as_str().to_owned())
            .collect();
        sources.sort();
        assert_eq!(sources, ["main.orders.customer_id", "main.orders.id"]);
    }

    /// `DO $t0$ DO $t1$ … <inner> … $t1$; $t0$;`처럼 태그를 바꿔 가며 `levels`단 중첩한다.
    fn nested_do(levels: usize, inner: &str) -> String {
        (0..levels).rev().fold(inner.to_owned(), |body, level| {
            format!("DO $t{level}$ {body} $t{level}$;")
        })
    }

    #[test]
    fn 한두_단계_do_블록의_안쪽_문장은_그대로_추출한다() {
        let doc = doc_with_routine(
            vec![
                routine(
                    "touch_nested",
                    Some("plpgsql"),
                    &nested_do(2, "UPDATE customers SET name = 'x' WHERE id = 1;"),
                ),
                routine(
                    "read_quoted",
                    Some("plpgsql"),
                    "DO 'BEGIN PERFORM 1 FROM orders; END';",
                ),
            ],
            "",
        );
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.touch_nested"
            && e.to.as_str() == "public.customers"));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.read_quoted"
            && e.to.as_str() == "public.orders"));
    }

    #[test]
    fn 중첩_do_블록은_깊이_상한까지만_내려가고_나머지는_미추출로_센다() {
        // 상한이 없으면 15,000단 몸체 하나로 추출 재귀가 스택을 넘는다.
        let body = nested_do(15_000, "UPDATE customers SET name = 'x' WHERE id = 1;");
        let doc = doc_with_routine(vec![routine("deep_do", Some("plpgsql"), &body)], "");
        let (g, notes) = build(&doc);
        // 상한 너머의 안쪽 UPDATE는 추측하지 않고 미추출 한 건으로 남긴다.
        assert!(
            !g.edges()
                .iter()
                .any(|e| e.kind == EdgeKind::Writes && e.from.as_str() == "public.deep_do"),
            "nested DO beyond the limit must not be extracted"
        );
        assert!(
            notes.iter().any(|note| note.contains("public.deep_do")
                && note.contains("1 body statement(s) not extracted")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn 참조_대입이_추적_총량을_넘으면_변수_평가를_끄고_진단을_남긴다() {
        // `bN text := a`마다 64KiB 값이 하나씩 복사된다. 총량 상한을 넘은 뒤에는 앞서
        // 알던 `target` 값으로도 동적 SQL을 접지 않는다.
        let big = "x".repeat(65_000);
        let copies: String = (0..100)
            .map(|copy| format!(" b{copy} text := a;"))
            .collect();
        let body = format!(
            "DECLARE target text := 'customers'; a text := '{big}';{copies} \
             BEGIN EXECUTE 'SELECT 1 FROM ' || target; END"
        );
        let doc = doc_with_routine(vec![routine("copy_values", Some("plpgsql"), &body)], "");
        let (g, notes) = build(&doc);
        let record = &g.analysis()[&VertexId::object("public", "copy_values")];
        assert_eq!(record.state, schemagraph_core::AnalysisState::Partial);
        let limit = record
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "SG_VARIABLE_STATE_LIMIT")
            .expect("variable tracking limit diagnostic");
        assert!(
            limit.message.contains(&format!(
                "over the {}-byte limit",
                constant_sql::MAX_TRACKED_TEXT_BYTES
            )),
            "{limit:?}"
        );
        assert!(!g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.copy_values"
            && e.to.as_str() == "public.customers"));
        assert!(
            notes.iter().any(|note| note.contains("copy_values")
                && note.contains("1 body statement(s) not extracted")),
            "notes: {notes:?}"
        );
    }

    #[test]
    fn 추적_상한_안의_변수는_동적_sql을_그대로_접는다() {
        let big = "x".repeat(65_000);
        let copies: String = (0..8).map(|copy| format!(" b{copy} text := a;")).collect();
        let body = format!(
            "DECLARE target text := 'customers'; a text := '{big}';{copies} \
             BEGIN EXECUTE 'SELECT 1 FROM ' || target; END"
        );
        let doc = doc_with_routine(vec![routine("copy_values", Some("plpgsql"), &body)], "");
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Reads
            && e.from.as_str() == "public.copy_values"
            && e.to.as_str() == "public.customers"));
    }

    /// 추적 변수 상한을 하나 넘기는 선언 목록.
    fn declarations_over_the_variable_limit() -> String {
        (0..=constant_sql::MAX_TRACKED_VARIABLES)
            .map(|index| format!(" v{index} text := 'x';"))
            .collect()
    }

    #[test]
    fn 추적_상한을_넘어도_뒤에_동적_sql이_없으면_몸체는_complete다() {
        // 상한은 변수 값을 버릴 뿐이다. 그 값으로 접을 동적 SQL이 없으면 결과가 그대로라
        // 한계로 싣지 않는다.
        let body = format!(
            "DECLARE{} BEGIN UPDATE customers SET name = 'y' WHERE id = 1; END",
            declarations_over_the_variable_limit()
        );
        let doc = doc_with_routine(vec![routine("many_variables", Some("plpgsql"), &body)], "");
        let (g, notes) = build(&doc);
        assert!(notes.is_empty(), "notes: {notes:?}");
        let record = &g.analysis()[&VertexId::object("public", "many_variables")];
        assert_eq!(
            record.state,
            schemagraph_core::AnalysisState::Complete,
            "{record:?}"
        );
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Writes
            && e.from.as_str() == "public.many_variables"
            && e.to.as_str() == "public.customers"));
    }

    #[test]
    fn 추적_상한_뒤_분기가_평가를_끈_동적_sql에는_상한_진단을_붙이지_않는다() {
        // 분기 뒤로는 상한과 무관하게 평가가 꺼진다. 그 뒤 동적 SQL의 미추출은 상한 탓이 아니다.
        let body = format!(
            "DECLARE target text := 'customers';{} BEGIN \
             IF 1 = 1 THEN UPDATE customers SET name = 'y' WHERE id = 1; END IF; \
             EXECUTE 'SELECT 1 FROM ' || target; END",
            declarations_over_the_variable_limit()
        );
        let doc = doc_with_routine(vec![routine("branch_first", Some("plpgsql"), &body)], "");
        let (g, notes) = build(&doc);
        let record = &g.analysis()[&VertexId::object("public", "branch_first")];
        assert_eq!(record.state, schemagraph_core::AnalysisState::Partial);
        assert!(
            !record
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "SG_VARIABLE_STATE_LIMIT"),
            "{record:?}"
        );
        assert!(
            notes.iter().any(|note| note.contains("branch_first")
                && note.contains("1 body statement(s) not extracted")),
            "notes: {notes:?}"
        );
    }

    /// 이 수정 전의 한 번씩 찾던 인용 경계 — 스캐너가 결과를 바꾸지 않았는지 대조한다.
    fn reference_quote_end(s: &str, i: usize, last: usize) -> Option<usize> {
        let bytes = s.as_bytes();
        let prefix = bytes.get(i + 1) == Some(&b'\'') && (i == 0 || !continues_name(bytes[i - 1]));
        match bytes[i] {
            b'\'' => Some(skip_string(s, i)),
            b'"' | b'`' | b'[' => Some(skip_quoted_ident(s, i)),
            b'-' if bytes.get(i + 1) == Some(&b'-') => Some(skip_line_comment(s, i)),
            b'/' if bytes.get(i + 1) == Some(&b'*') => Some(skip_block_comment(s, i)),
            b'$' if i == last || dollar_opens(s, i) => {
                let tag = dollar_tag(s, i)?;
                let after = i + tag.len();
                s[after..].find(tag).map(|k| after + k + tag.len())
            }
            b'e' | b'E' if prefix => Some(skip_escape_string(s, i + 1)),
            b'q' | b'Q' if prefix => {
                let (close, start) = q_quote_delimiter(s, i)?;
                let delimiter = format!("{close}'");
                s[start..]
                    .find(&delimiter)
                    .map(|offset| start + offset + delimiter.len())
            }
            _ => None,
        }
    }

    #[test]
    fn 인용_경계_스캐너는_한_번씩_찾던_결과와_같다() {
        let mut texts: Vec<String> = [
            "SELECT $1, $2 FROM t WHERE a = $$x$$ AND b = $tag$ y $tag$",
            "SELECT * FROM V$SESSION; UPDATE A$B$C SET x = 1; SELECT A$B$C",
            "$a$ unclosed $b$ closed $b$ $c$ $a$ tail $",
            "q'[a]' q'!b!' q'한c한' q'x unclosed q'(d)' Q'{e}' q'<f>' q' space",
            "e'\\'' E'x' re'y' -- note $a$\n/* $b$ */ 'it''s' \"q\"\"x\" [br]]x] `bt`",
            "$$ $$$ $a$$a$ $_$ $1$ $a1$x$a1$ q'aq'a'",
            "SELECT '한글' FROM \"표\" WHERE q'가나다가' = x",
        ]
        .map(str::to_owned)
        .to_vec();
        // 까다로운 문자만 섞은 결정적 의사 난수 문자열도 대조한다.
        let alphabet: Vec<char> = "$q'aQ_1 \n-*/\"[]e`한".chars().collect();
        let mut seed = 0x2545_f491_u64;
        for _ in 0..60 {
            texts.push(
                (0..120)
                    .map(|_| {
                        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                        alphabet[(seed >> 33) as usize % alphabet.len()]
                    })
                    .collect(),
            );
        }
        let mut indexed = (0, 0);
        for text in &texts {
            let forward = QuoteScanner::new(text);
            let backward = QuoteScanner::new(text);
            let mut last = 0;
            for i in 0..text.len() {
                let expected = reference_quote_end(text, i, last);
                assert_eq!(forward.end(i), expected, "{text:?} at {i}");
                last = expected.unwrap_or(last);
            }
            let mut last = 0;
            for i in (0..text.len()).rev() {
                let expected = reference_quote_end(text, i, last);
                assert_eq!(backward.end(i), expected, "{text:?} at {i}");
                last = expected.unwrap_or(last);
            }
            indexed.0 += usize::from(forward.dollar_tags.get().is_some());
            indexed.1 += usize::from(forward.q_closers.get().is_some());
        }
        // 실패한 검색 뒤 위치 색인을 쓰는 경로를 dollar·q-quote 모두 지났는지 센다.
        assert!(indexed.0 > 10 && indexed.1 > 10, "{indexed:?}");
    }

    #[test]
    fn 닫히지_않은_인용_표식이_많아도_스캔마다_끝까지_한_번만_찾는다() {
        let tags: Vec<String> = (0..2_000).map(|tag| format!("$t{tag}$")).collect();
        let dollar = format!("SELECT 1 FROM orders; {}", tags.join(" "));
        let quotes = format!("SELECT 1 FROM orders; {}", vec!["q'a"; 2_000].join(" "));
        for body in [&dollar, &quotes] {
            work::take_searched_bytes();
            assert_eq!(find_all_keywords(body, "SELECT"), [0]);
            assert_eq!(split_top_level(body).len(), 2);
            let searched = work::take_searched_bytes();
            // 스캔 두 번이 각각 처음 실패한 검색에서만 끝까지 훑는다.
            assert!(
                searched <= 2 * body.len(),
                "searched {searched} bytes of {}",
                body.len()
            );
        }
    }

    #[test]
    fn 절차형_블록의_안쪽_문장은_참조로_훑던_순서로_꺼낸다() {
        let cases: [(&dyn Dialect, &str); 2] = [
            (
                &MsSqlDialect {},
                "IF @a = 1 BEGIN UPDATE orders SET id = 1; DELETE FROM customers; END \
                 ELSE BEGIN INSERT INTO orders (id) VALUES (2); END; \
                 WHILE @a > 0 BEGIN UPDATE customers SET id = 3; END",
            ),
            (
                &GenericDialect {},
                "CASE WHEN 1 = 1 THEN UPDATE orders SET id = 1; \
                 ELSE DELETE FROM customers; END CASE",
            ),
        ];
        let mut blocks = 0;
        for (dialect, sql) in cases {
            let statements = sqlparser::parser::Parser::parse_sql(dialect, sql).expect("블록 문장");
            for statement in statements {
                let by_reference: Vec<Statement> =
                    nested_statements(&statement).into_iter().cloned().collect();
                blocks += usize::from(!by_reference.is_empty());
                assert_eq!(into_nested_statements(statement), by_reference);
            }
        }
        // IF·WHILE·CASE 블록을 모두 지났는지 센다.
        assert_eq!(blocks, 3);
    }
}
