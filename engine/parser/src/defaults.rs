//! 컬럼 DEFAULT 식의 함수·시퀀스 의존성을 실제 카탈로그 정점에 연결한다.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use schemagraph_core::{
    AnalysisState, Diagnostic, Edge, EdgeKind, Evidence, EvidenceLayer, Graph, ObjectAnalysis,
    VertexId, VertexKind, DEFAULT_PARTIAL_CODE,
};
use schemagraph_source::document::CatalogDocument;
use sqlparser::ast::{
    visit_expressions, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    ObjectNamePart,
};
use sqlparser::dialect::{Dialect, MySqlDialect};

use super::identifiers::{split_name, Folding, SqlTrim};
use super::sequences::{
    is_rewritten, literal_argument, mentions_sequence, sequence_use, SequenceUse,
};
use super::{
    builtins::{
        builtin_spelling, choose, is_builtin_function, is_builtin_name, is_builtin_schema, narrow,
        regclass_literal, Choice, Narrowed,
    },
    call_arguments, find_all_keywords, may_depend, mysql_text, parse_limits, resolve_member,
    resolve_routine, resolve_sequence, scope, skip_ws_comments, QuoteScanner, RoutineHit,
};

/// 한 부분 이름을 모든 스키마에서 찾은 결과. 같은 이름의 DEFAULT가 많은 문서에서 컬럼마다 스키마를 다시 훑지 않는다.
#[derive(Default)]
struct EverySchema {
    routines: BTreeMap<String, Vec<VertexId>>,
    sequences: BTreeMap<String, Vec<VertexId>>,
}

/// 컬럼마다 DEFAULT 식을 읽어 간선을 만들고, 확정하지 못한 참조는 note로 남긴다.
pub(super) fn enrich(
    graph: &mut Graph,
    document: &CatalogDocument,
    catalog: &scope::CatalogIndex<'_>,
    dialect: &dyn Dialect,
    ci: bool,
    notes: &mut Vec<String>,
) {
    let mut every_schema = EverySchema::default();
    let mysql = dialect.is::<MySqlDialect>();
    let sequences = mysql && has_sequences(document);
    for schema in &document.schemas {
        for object in &schema.objects {
            for column in &object.columns {
                let Some(default) = column.default.as_deref() else {
                    continue;
                };
                let Some(owner) = resolve_member(
                    graph,
                    &schema.name,
                    &object.name,
                    &column.name,
                    VertexKind::Column,
                    "column",
                    catalog.lookup(ci),
                ) else {
                    continue;
                };
                let parsed = parse_limits::parse_expression(dialect, default);
                let sequences = sequences || (mysql && quotes_identifier(default));
                // 시퀀스가 없으면 문자열 컬럼의 기본값은 리터럴이거나 내장 함수의 식이다.
                if mysql && parsed.is_ok() && is_textual(&column.data_type) && !sequences {
                    continue;
                }
                let mut reader = DefaultReader {
                    graph,
                    catalog,
                    dialect: &document.dialect,
                    schema: &schema.name,
                    owner,
                    ci,
                    notes,
                    mysql,
                    every_schema: &mut every_schema,
                    linked_literals: Vec::new(),
                    gaps: Vec::new(),
                };
                let Ok(expression) = parsed else {
                    // 기본값 원문과 파서 오류에는 비밀 리터럴이 있을 수 있어 싣지 않는다.
                    let message = format!(
                        "column {} DEFAULT parse failed; dependencies unavailable",
                        reader.owner
                    );
                    if mysql && mysql_literal(&column.data_type, default, sequences) {
                        reader.notes.push(message);
                    } else {
                        reader.gap(message, Vec::new());
                        reader.record_gaps(AnalysisState::Unsupported);
                    }
                    continue;
                };
                let _ = visit_expressions(&expression, |expression| {
                    reader.read(expression);
                    ControlFlow::<()>::Continue(())
                });
                reader.record_gaps(AnalysisState::Partial);
            }
        }
    }
}

/// 시퀀스가 있을 수 있는 서버의 문서인가. 시퀀스는 MariaDB에만 있다.
///
/// 네이티브 리더와 Go 프로브는 MariaDB도 방언을 `mysql`로 싣는다. 그 문서는 수집한 시퀀스로 알아본다.
fn has_sequences(document: &CatalogDocument) -> bool {
    document.dialect == "mariadb"
        || document
            .schemas
            .iter()
            .flat_map(|schema| &schema.objects)
            .any(|object| object.kind == "sequence")
}

/// 주석과 문자열 밖에 백틱으로 인용한 이름이 있는가. MariaDB는 식 안의 이름을 백틱으로 돌려준다.
fn quotes_identifier(default: &str) -> bool {
    if !default.contains('`') {
        return false;
    }
    let normalized = mysql_text::normalize(default);
    let (text, mut index) = (normalized.text.as_ref(), 0);
    let quotes = QuoteScanner::new(text);
    while index < text.len() {
        if text.as_bytes()[index] == b'`' {
            return true;
        }
        index = quotes.end(index).unwrap_or(index + 1);
    }
    false
}

/// MySQL·MariaDB의 문자열 타입인가. 기본값이 따옴표 없는 원문일 수 있는 타입이다.
fn is_textual(data_type: &str) -> bool {
    let base = data_type
        .split(['(', ' '])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "char"
            | "varchar"
            | "nchar"
            | "nvarchar"
            | "tinytext"
            | "text"
            | "mediumtext"
            | "longtext"
            | "enum"
            | "set"
            | "binary"
            | "varbinary"
    )
}

/// 식으로 읽지 못한 MySQL·MariaDB DEFAULT가 객체를 가리킬 수 없는 리터럴인가.
///
/// `information_schema.columns.column_default`는 문자열 기본값을 따옴표 없이 돌려준다(MariaDB 10.2.7부터는 따옴표를
/// 붙인다). `pending review (manual)`의 괄호는 호출이 아니다. 두 서버 모두 DEFAULT 식에서 저장 함수를 부르지 못하므로
/// 의존할 수 있는 객체는 MariaDB의 시퀀스뿐이다. `sequences`는 이 기본값이 MariaDB의
/// 식일 수 있는가다.
fn mysql_literal(data_type: &str, default: &str, sequences: bool) -> bool {
    if sequences && calls_sequence(default) {
        return false;
    }
    is_textual(data_type) || !may_depend(default)
}

/// 인용 밖에 MariaDB 시퀀스 함수의 호출이나 `NEXT VALUE FOR`가 있는가.
fn calls_sequence(text: &str) -> bool {
    SEQUENCE_FUNCTIONS.iter().any(|name| {
        find_all_keywords(text, name)
            .into_iter()
            .any(|at| skip_ws_comments(&text[at + name.len()..]).starts_with('('))
    }) || mentions_sequence(text)
}

/// MariaDB의 시퀀스 함수. 첫 인자가 시퀀스 이름이다.
const SEQUENCE_FUNCTIONS: [&str; 3] = ["nextval", "lastval", "setval"];

/// DEFAULT 식 하나를 읽는 동안의 상태.
struct DefaultReader<'a, 'doc> {
    graph: &'a mut Graph,
    catalog: &'a scope::CatalogIndex<'doc>,
    dialect: &'a str,
    schema: &'a str,
    owner: VertexId,
    ci: bool,
    notes: &'a mut Vec<String>,
    mysql: bool,
    every_schema: &'a mut EverySchema,
    /// 시퀀스 함수의 인자로 이미 이은 이름 리터럴. 그 안의 `::regclass`를 다시 이으면 근거가 겹친다.
    linked_literals: Vec<String>,
    /// 확정하지 못한 참조와 그 후보들.
    gaps: Vec<Diagnostic>,
}

impl DefaultReader<'_, '_> {
    fn folding(&self) -> Folding {
        Folding::for_dialect(self.dialect)
    }

    fn postgres(&self) -> bool {
        self.folding() == Folding::AsciiLower
    }

    fn read(&mut self, expression: &Expr) {
        if self.postgres() {
            if let Some(name) = regclass_literal(expression) {
                self.regclass(name);
                return;
            }
        }
        // 카탈로그의 DEFAULT는 서버가 식을 풀어 쓴 것이라, 가려진 타입 이름은 스키마로 한정되어 온다.
        if let Some(sequence) = sequence_use(self.folding(), expression, false) {
            self.sequence(sequence);
            if let Expr::Function(function) = expression {
                self.linked_literals
                    .extend(literal_argument(&function.args).map(str::to_owned));
            }
            // 같은 인자 수를 받는 사용자 `nextval`이 있으면 이름만으로는 어느 쪽인지 모른다. 그 후보를 함께 남긴다.
            let one_part =
                matches!(expression, Expr::Function(function) if function.name.0.len() == 1);
            if is_rewritten(expression) || !one_part {
                return;
            }
        }
        if let Expr::Function(function) = expression {
            // MySQL·MariaDB의 DEFAULT는 저장 함수를 부르지 못한다. 따옴표 없는 문자열 `pending(manual)`을 호출로
            // 읽으면 이름만 같은 함수에 잇게 된다.
            if self.mysql {
                self.mariadb_sequence(function);
            } else {
                self.call(function);
            }
        }
    }

    /// MariaDB `nextval(s.q)`·`setval(q, 1)`의 시퀀스를 잇는다. 이름은 문자열이 아니라 식별자다.
    fn mariadb_sequence(&mut self, function: &Function) {
        let [ObjectNamePart::Identifier(name)] = function.name.0.as_slice() else {
            return;
        };
        if !SEQUENCE_FUNCTIONS
            .iter()
            .any(|sequence| name.value.eq_ignore_ascii_case(sequence))
        {
            return;
        }
        let FunctionArguments::List(list) = &function.args else {
            return;
        };
        let written = match list.args.first() {
            Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(name)))) => {
                Some((None, name.value.clone()))
            }
            Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::CompoundIdentifier(parts)))) => {
                match parts.as_slice() {
                    [schema, name] => Some((Some(schema.value.clone()), name.value.clone())),
                    _ => None,
                }
            }
            _ => None,
        };
        self.sequence(written.map_or(SequenceUse::Dynamic, |(schema, name)| {
            SequenceUse::Named(schema, name)
        }));
    }

    fn sequence(&mut self, sequence: SequenceUse) {
        let owner = &self.owner;
        let (schema, name) = match sequence {
            SequenceUse::Named(schema, name) => (schema, name),
            SequenceUse::Dynamic => {
                let message = format!(
                    "column {owner} DEFAULT: sequence name is not a literal; dependency unresolved"
                );
                self.gap(message, Vec::new());
                return;
            }
            // `lastval()`은 어떤 시퀀스인지 적지 않고 의존도 만들지 않는다.
            SequenceUse::Session => return,
        };
        if !self.link_sequence(schema.as_deref(), &name) {
            let schema = schema.as_deref().unwrap_or(self.schema);
            let message = format!(
                "column {} DEFAULT: sequence {schema}.{name} unavailable in catalog; dependency unresolved",
                self.owner
            );
            self.gap(message, Vec::new());
        }
    }

    /// `'s.q'::regclass`가 시퀀스를 가리키면 잇는다. 테이블을 가리킬 수도 있어 찾지 못해도 알리지 않는다 — 시퀀스
    /// 함수의 인자라면 그 호출이 알린다.
    fn regclass(&mut self, literal: &str) {
        let Some((parts, rest)) = split_name(literal.sql_trim(), self.folding()) else {
            return;
        };
        if !rest.sql_trim().is_empty() {
            return;
        }
        if self.linked_literals.iter().any(|known| known == literal) {
            return;
        }
        match parts.as_slice() {
            [name] => self.link_sequence(None, name),
            [schema, name] => self.link_sequence(Some(schema), name),
            _ => false,
        };
    }

    /// 이름이 가리키는 시퀀스를 잇거나 모호한 후보를 남긴다. 어느 시퀀스도 찾지 못하면 거짓이다.
    fn link_sequence(&mut self, schema: Option<&str>, name: &str) -> bool {
        let lookup = self.catalog.lookup(self.ci);
        if schema.is_some() || !self.postgres() {
            let schema = schema.unwrap_or(self.schema);
            return match resolve_sequence(self.graph, schema, name, lookup) {
                Some(target) => {
                    self.link(target, EdgeKind::UsesSequence, "uses sequence");
                    true
                }
                None => false,
            };
        }
        // PostgreSQL은 수집한 세션의 경로에서 보이는 이름만 한정하지 않고 돌려준다. 그 경로는 문서에 없어 소유
        // 스키마의 이름이라고 볼 수 없다.
        let (graph, catalog) = (&*self.graph, self.catalog);
        let mut candidates = self
            .every_schema
            .sequences
            .entry(name.to_owned())
            .or_insert_with(|| {
                catalog
                    .schema_names()
                    .filter_map(|schema| resolve_sequence(graph, schema, name, lookup))
                    .collect()
            })
            .clone();
        match candidates.len() {
            0 => return false,
            1 => self.link(
                candidates.remove(0),
                EdgeKind::UsesSequence,
                "uses sequence",
            ),
            count => {
                // 어느 것이든 지우면 이 컬럼이 깨질 수 있다. 모두 이어 영향 분석에서 빠지지 않게 하고, 확정하지
                // 못했다는 사실은 분석에 남긴다.
                for target in &candidates {
                    self.link(target.clone(), EdgeKind::UsesSequence, "may use sequence");
                }
                let message = format!(
                    "column {} DEFAULT: sequence {name} is held by {count} schemas; every candidate is linked",
                    self.owner
                );
                self.gap(message, candidates);
            }
        }
        true
    }

    /// 이름으로 찾은 함수들. PostgreSQL의 한 부분 이름은 문서에 없는 세션 경로로 찾은 것이라 모든 스키마에서 모은다.
    fn functions(&mut self, schema: Option<&str>, name: &str) -> RoutineHit {
        let lookup = self.catalog.lookup(self.ci);
        if schema.is_some() || !self.postgres() {
            return resolve_routine(self.graph, schema.unwrap_or(self.schema), name, lookup);
        }
        let (graph, catalog) = (&*self.graph, self.catalog);
        let found = self
            .every_schema
            .routines
            .entry(name.to_owned())
            .or_insert_with(|| {
                let mut ids: Vec<VertexId> = catalog
                    .schema_names()
                    .flat_map(
                        |schema| match resolve_routine(graph, schema, name, lookup) {
                            RoutineHit::One(id) => vec![id],
                            RoutineHit::Ambiguous(ids) => ids,
                            RoutineHit::None => Vec::new(),
                        },
                    )
                    // DEFAULT는 프로시저를 부르지 못한다.
                    .filter(|id| {
                        graph
                            .vertex(id)
                            .is_some_and(|vertex| vertex.kind == VertexKind::Function)
                    })
                    .collect();
                ids.sort();
                ids.dedup();
                ids
            });
        match found.as_slice() {
            [] => RoutineHit::None,
            [id] => RoutineHit::One(id.clone()),
            ids => RoutineHit::Ambiguous(ids.to_vec()),
        }
    }

    fn call(&mut self, function: &Function) {
        let owner = &self.owner;
        let parts = function
            .name
            .0
            .iter()
            .filter_map(|part| part.as_ident())
            .collect::<Vec<_>>();
        if parts.is_empty() || parts.len() > 2 || parts.len() != function.name.0.len() {
            let message = format!("column {owner} DEFAULT: unsupported function qualification");
            self.gap(message, Vec::new());
            return;
        }
        let name = scope::name(self.dialect, parts[parts.len() - 1]);
        let written_schema = (parts.len() == 2).then(|| scope::name(self.dialect, parts[0]));
        let folding = self.folding();
        let arguments = call_arguments(function);
        let hit = self.functions(written_schema.as_deref(), &name);
        // 인자 수가 맞지 않는 오버로드는 부를 수 없다. 모두 후보로 남기면 하나뿐인 대상도 모호해진다.
        let mut rejected = false;
        let mut hit = if self.postgres() {
            match narrow(self.graph, self.catalog, hit, &arguments) {
                Narrowed::Hit(hit) => hit,
                Narrowed::Rejected => {
                    rejected = true;
                    RoutineHit::None
                }
            }
        } else {
            hit
        };
        let owner = &self.owner;
        let one_part = parts.len() == 1;
        // `"LOWER"`는 `lower`가 아닌 다른 이름이라 내장 함수일 수 없다.
        let builtin = is_builtin_name(folding, &name) && builtin_spelling(parts[parts.len() - 1]);
        if self.postgres() && one_part && builtin {
            match choose(self.graph, self.catalog, &name, &arguments, [hit]) {
                Choice::Builtin => return,
                Choice::User(user) => hit = user,
                Choice::Undecided(candidates) => {
                    let message = format!(
                        "column {owner} DEFAULT: {name} may be the built-in function or one of {} user overload(s); dependency unresolved",
                        candidates.len()
                    );
                    self.gap(message, candidates);
                    return;
                }
            }
        }
        match hit {
            RoutineHit::One(target)
                if self
                    .graph
                    .vertex(&target)
                    .is_some_and(|vertex| vertex.kind == VertexKind::Function) =>
            {
                self.link(target, EdgeKind::DependsOn, "depends on");
            }
            // 이름은 있지만 이 인자 수를 받는 함수가 없다. 실제로 부르는 함수가 문서에 없으므로 후보도 없다.
            RoutineHit::None if rejected => {
                let message = format!(
                    "column {owner} DEFAULT: no collected function {name} takes {} argument(s); dependency unresolved",
                    arguments.count
                );
                self.gap(message, Vec::new());
            }
            RoutineHit::Ambiguous(candidates) => {
                let written =
                    written_schema.map_or(name.clone(), |schema| format!("{schema}.{name}"));
                let message = format!(
                    "column {owner} DEFAULT: {written} has {} overloads; dependency unresolved",
                    candidates.len()
                );
                self.gap(message, candidates);
            }
            // PostgreSQL의 내장 호출은 위에서 끝났다. 여기까지 온 `nvl(1, 2)`는 문서에 없는 사용자 함수다.
            RoutineHit::None
                if !self.postgres()
                    && one_part
                    && parts[0].quote_style.is_none()
                    && is_builtin_function(&name) => {}
            // 시스템 스키마로 한정한 내장 함수는 사용자 객체가 아니다.
            RoutineHit::None
                if self.postgres()
                    && builtin
                    && matches!(
                        choose(self.graph, self.catalog, &name, &arguments, []),
                        Choice::Builtin
                    )
                    && written_schema
                        .as_deref()
                        .is_some_and(|schema| is_builtin_schema(folding, false, schema)) => {}
            _ => {
                let schema = written_schema.as_deref().unwrap_or(self.schema);
                let message = format!(
                    "column {owner} DEFAULT: function {schema}.{name} unavailable in catalog; dependency unresolved"
                );
                // 다른 방언의 내장 함수 목록은 완전하지 않다. `getdate()`를 분석 공백으로 세면 평범한 테이블이 모두
                // 불완전해지므로 한계로만 알린다.
                if self.postgres() {
                    self.gap(message, Vec::new());
                } else {
                    self.notes.push(message);
                }
            }
        }
    }

    /// 확정하지 못한 참조 하나를 한계와 컬럼의 분석에 함께 남긴다.
    fn gap(&mut self, message: String, candidates: Vec<VertexId>) {
        // 문구에는 후보 수만 있으므로, 같은 이름의 다른 호출은 후보까지 비교해야 구분된다.
        let gap = Diagnostic::new(DEFAULT_PARTIAL_CODE, message, None).with_candidates(candidates);
        if self.gaps.contains(&gap) {
            return;
        }
        if !self.gaps.iter().any(|known| known.message == gap.message) {
            self.notes.push(gap.message.clone());
        }
        self.gaps.push(gap);
    }

    fn link(&mut self, target: VertexId, kind: EdgeKind, verb: &str) {
        // `DependsOn`이면 `Edge::is_column_default`가 이 층으로 DEFAULT의 의존을 알아본다.
        self.graph.add_edge(Edge {
            from: self.owner.clone(),
            kind,
            evidence: vec![Evidence {
                layer: EvidenceLayer::BodyParse,
                detail: format!("column {} DEFAULT {verb} {target}", self.owner),
            }],
            to: target,
        });
    }

    /// 확정하지 못한 참조와 그 후보를 컬럼의 분석에 싣는다. note만 남기면 `dead`가 실제로 불리는
    /// 오버로드를 모두 의존자 없는 후보로 내고, `review`가 읽지 못한 식을 완전한 비교로 센다.
    fn record_gaps(self, state: AnalysisState) {
        if self.gaps.is_empty() {
            return;
        }
        self.graph.set_analysis(
            self.owner,
            ObjectAnalysis {
                source: None,
                state,
                scope: "column-default".into(),
                body_hash: None,
                diagnostics: self.gaps,
            },
        );
    }
}
