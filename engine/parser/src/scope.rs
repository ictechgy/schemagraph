//! 스코프마다 FROM·CTE·출력 컬럼을 분리해 별칭이 다른 질의로 새지 않게 한다.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use schemagraph_core::{
    AnalysisState, Diagnostic, Edge, EdgeKind, Evidence, EvidenceLayer, Graph, ObjectAnalysis,
    Origin, OriginKey, SourceLocation, VertexId, VertexKind,
};
use schemagraph_source::document::{CatalogDocument, ObjectDoc, RoutineDoc};
use sha2::{Digest, Sha256};
use sqlparser::ast::{
    visit_expressions_mut, visit_relations, AccessExpr, Assignment, AssignmentTarget, CopySource,
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident, JoinConstraint,
    JoinOperator, MergeAction, MergeInsertKind, NamedWindowExpr, ObjectName, ObjectNamePart,
    OnConflictAction, OnInsert, Query, Select, SelectItem, SelectItemQualifiedWildcardKind,
    SetExpr, Spanned, Statement, TableAlias, TableFactor, TableObject, TableWithJoins,
    UpdateTableFromKind, Value, Visit, Visitor, WildcardAdditionalOptions, WindowType,
};
use sqlparser::dialect::Dialect;

use crate::cache::CacheContext;

type Sources = BTreeSet<VertexId>;

/// 이름 해석에 쓰는 이름 비교 수의 상한. 몸체 하나(뷰 정의 하나, routine·trigger의 DML 전체)마다 센다.
///
/// 이름 하나를 찾는 일은 그 자리에서 보이는 관계나 컬럼 수에 비례하므로, JOIN을 길게 이은 문장은 비교 수가 관계 수의
/// 제곱으로 는다. 관계 100개·컬럼 1만 개가 보이는 질의에서 이름 1만 개를 찾아도 이 안에 든다.
const MAX_NAME_COMPARISONS: usize = 100_000_000;

/// 컬럼 하나를 복제하는 일을 이름 비교 몇 번으로 셀지다. 이름과 출처 집합을 새로 할당한다.
const COLUMN_COPY_COST: usize = 64;

/// 보이는 CTE다. 안쪽 `WITH`는 바깥 것을 복제하지 않고 가리킨다.
///
/// 질의마다 바깥 CTE를 통째로 복제하면 CTE를 길게 이은 문장의 일과 메모리가 CTE 수의 제곱이 된다.
#[derive(Clone, Default)]
struct Ctes<'p> {
    own: BTreeMap<String, Relation>,
    outer: Option<&'p Ctes<'p>>,
}

impl Ctes<'_> {
    fn new() -> Self {
        Self::default()
    }

    /// 가장 안쪽 `WITH`부터 찾는다. 깊이는 질의 중첩 상한(64) 이하다.
    fn get(&self, key: &str) -> Option<&Relation> {
        self.own
            .get(key)
            .or_else(|| self.outer.and_then(|outer| outer.get(key)))
    }
}
type NamedWindows = BTreeMap<String, NamedWindowExpr>;

#[derive(Clone, Copy)]
enum UsingPreservation {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Clone, Default)]
struct Column {
    name: String,
    sources: Sources,
    unknown: bool,
    location: Option<SourceLocation>,
}

#[derive(Clone, Default)]
struct Relation {
    aliases: Vec<Vec<String>>,
    columns: Vec<Column>,
    unknown: bool,
}

#[derive(Clone, Default)]
struct Scope {
    relations: Vec<Relation>,
    columns: Vec<Column>,
    outer: Option<Rc<Scope>>,
    named_windows: NamedWindows,
}

#[cfg(test)]
thread_local! {
    /// 스코프에 관계를 더한 횟수. 조인마다 스코프를 새로 쌓으면 관계 수의 제곱이 된다.
    pub(super) static SCOPE_ADDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Scope {
    fn add(&mut self, relation: Relation) {
        #[cfg(test)]
        SCOPE_ADDS.with(|adds| adds.set(adds.get() + 1));
        self.columns.extend(relation.columns.clone());
        self.relations.push(relation);
    }
}

/// 객체 검색을 몸체마다 전체 카탈로그 순회로 되풀이하지 않는다.
///
/// enrich 한 번이 이 색인 하나를 공유하므로 캐시 키의 문서 단위 값과 캐시 저장이
/// 쓰는 몸체별 DML origin 키도 여기에 둔다.
pub(crate) struct CatalogIndex<'a> {
    tables: BTreeMap<(String, String), Vec<(&'a str, &'a ObjectDoc)>>,
    dialect: &'a str,
    /// 바인더가 대소문자만 다른 단일 관계 후보도 고르는 문서인가(`relation_names_fold_case`).
    /// 캐시 지문이 바인더와 같은 후보 집합을 담아야 낡은 해석을 재사용하지 않는다.
    fold_relation_case: bool,
    /// 문서가 증명하는 CTE 이름의 비교 규칙(`cte_target::name_case`).
    cte_name_case: super::cte_target::NameCase,
    routines: BTreeSet<(String, String)>,
    /// 인자가 없다고 카탈로그가 적은 routine의 (스키마, 이름, 프로시저인가). 시그니처를 싣지 않은 routine과 정점 id가
    /// 같아 그래프만으로는 구분하지 못한다.
    no_arguments: BTreeSet<(&'a str, &'a str, bool)>,
    database: Option<String>,
    doc: &'a CatalogDocument,
    cache_keys: CacheKeyMemo<'a>,
    /// enrich가 다루는 그래프 하나의 이름 해석 색인. 정점 집합이 고정이라
    /// 처음 조회할 때 한 번만 만든다.
    vertices: super::VertexIndex,
    /// DML 분석이 owner별로 origin을 단 간선 키. 캐시 저장이 owner 밖의 컬럼에서
    /// 시작하는 값 계보를 그래프의 모든 origin을 훑지 않고 찾게 한다. 몸체를 저장할
    /// 때 꺼내 비우므로 지금 해석 중인 몸체의 키만 들고 있다.
    dml_origins: RefCell<BTreeMap<VertexId, BTreeSet<OriginKey>>>,
}

/// 캐시 지문의 항목 하나. 필드마다 바이트 길이를 앞에 적는다.
///
/// 구분자로만 이으면 이름에 든 구분자가 필드 경계와 섞여, `public`의 `x.lower`와 `public.x`의 `lower`가 같은
/// 지문이 되고 다른 문서의 결과를 재사용한다.
fn footprint_entry(tag: &str, fields: &[&str]) -> String {
    let mut entry = tag.to_owned();
    for field in fields {
        entry.push_str(&format!("|{}:{field}", field.len()));
    }
    entry
}

/// 지문에 넣는 routine 하나. 필드가 없는 것과 빈 값은 다르다 — 인자가 없다는 사실과 시그니처를 모르는 것은 호출을
/// 다르게 해석한다.
fn routine_footprint(tag: &str, schema: &str, routine: &RoutineDoc) -> String {
    let optional = |value: &Option<String>| format!("{value:?}");
    footprint_entry(
        tag,
        &[
            schema,
            &routine.name,
            &routine.kind,
            &optional(&routine.language),
            &optional(&routine.signature),
            &optional(&routine.member_of),
            &optional(&routine.source),
        ],
    )
}

/// 지문에 넣는 카탈로그 객체 하나.
fn object_footprint(tag: &str, schema: &str, object: &ObjectDoc) -> String {
    let shape = object_shape(object);
    footprint_entry(tag, &[schema, &object.name, &object.kind, &shape])
}

impl<'a> CatalogIndex<'a> {
    pub(crate) fn new(doc: &'a CatalogDocument) -> Self {
        let mut tables: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let mut routines = BTreeSet::new();
        let mut no_arguments = BTreeSet::new();
        for schema in &doc.schemas {
            for routine in &schema.routines {
                let callable = matches!(routine.kind.as_str(), "function" | "procedure");
                if callable
                    && routine.member_of.is_none()
                    && routine
                        .signature
                        .as_deref()
                        .is_some_and(schemagraph_core::is_empty_signature)
                {
                    no_arguments.insert((
                        schema.name.as_str(),
                        routine.name.as_str(),
                        routine.kind == "procedure",
                    ));
                }
                let routine_name = match &routine.member_of {
                    Some(pkg) => format!("{pkg}.{}", routine.name),
                    None => routine.name.clone(),
                };
                routines.insert((
                    catalog_key(&doc.dialect, &schema.name),
                    catalog_key(&doc.dialect, &routine_name),
                ));
            }
            for object in &schema.objects {
                tables
                    .entry((
                        catalog_key(&doc.dialect, &schema.name),
                        catalog_key(&doc.dialect, &object.name),
                    ))
                    .or_default()
                    .push((schema.name.as_str(), object));
            }
        }
        Self {
            tables,
            dialect: &doc.dialect,
            fold_relation_case: super::relation_names_fold_case(doc),
            cte_name_case: super::cte_target::name_case(doc),
            routines,
            no_arguments,
            database: doc
                .context
                .as_ref()
                .and_then(|context| context.database.as_deref())
                .map(|database| database_key(&doc.dialect, database)),
            doc,
            cache_keys: CacheKeyMemo::default(),
            vertices: super::VertexIndex::default(),
            dml_origins: RefCell::default(),
        }
    }

    /// 이 enrich의 그래프에서 이름을 찾는 방식. ci면 대소문자 무시 단일 후보도 본다.
    pub(crate) fn lookup(&self, ci: bool) -> super::Lookup<'_> {
        self.vertices
            .lookup(ci)
            .fold_routine_names(super::routine_names_fold_case(self.dialect))
    }

    /// 이 색인이 정규화 규칙으로 쓰는 문서 방언.
    pub(crate) fn dialect(&self) -> &str {
        self.dialect
    }

    /// 이 정점이 인자를 하나도 받지 않는다고 카탈로그가 적은 함수나 프로시저인가. 같은 이름의 테이블이 있으면
    /// 정점 id가 `s.f@function`으로 갈라지므로 id가 아니라 정점의 이름으로 찾는다.
    pub(crate) fn takes_no_arguments(&self, graph: &Graph, id: &VertexId) -> bool {
        graph.vertex(id).is_some_and(|vertex| {
            let procedure = match vertex.kind {
                VertexKind::Function => false,
                VertexKind::Procedure => true,
                _ => return false,
            };
            let base = VertexId::object(&vertex.schema, &vertex.name);
            // 시그니처가 있는 오버로드(`s.f(integer)`)와 패키지 멤버(`s.p.f`)는 다른 routine이다.
            id.as_str()
                .strip_prefix(base.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('@'))
                && self
                    .no_arguments
                    .contains(&(&*vertex.schema, &*vertex.name, procedure))
        })
    }

    /// 문서에 있는 스키마 이름을 문서 순서로 돌려준다.
    pub(crate) fn schema_names(&self) -> impl Iterator<Item = &'a str> {
        let doc: &'a CatalogDocument = self.doc;
        doc.schemas.iter().map(|schema| schema.name.as_str())
    }

    /// 관계로 읽을 수 있는 객체가 그 (스키마, 이름) 키에 있는가.
    fn holds_relation(&self, schema: &str, table: &str) -> bool {
        self.tables
            .get(&(catalog_key(self.dialect, schema), table.to_owned()))
            .is_some_and(|objects| objects.iter().any(|(_, object)| object.kind != "type"))
    }

    /// CTE 이름의 비교 키다. 객체 단위 수집(`body_relations`)과 같은 규칙이어야 한 몸체의 객체
    /// 간선과 컬럼 간선이 같은 CTE를 본다.
    fn cte_key(&self, normalized: &str) -> String {
        if self.cte_name_case == super::cte_target::NameCase::Insensitive {
            normalized.to_ascii_lowercase()
        } else {
            normalized.to_owned()
        }
    }

    /// 앞에 WITH가 붙은 DML의 CTE 이름 대상을 판정할 문서 쪽 사실이다.
    pub(crate) fn cte_context(&self) -> super::cte_target::Context<'_> {
        super::cte_target::Context::new(self.dialect, self.cte_name_case)
    }

    /// owner의 DML 효과에 origin을 단 간선 키를 기록한다.
    fn record_dml_origin(&self, owner: &VertexId, key: OriginKey) {
        self.dml_origins
            .borrow_mut()
            .entry(owner.clone())
            .or_default()
            .insert(key);
    }

    /// owner 몸체가 기록한 DML origin 키를 꺼내고 비운다. 기록이 없으면 빈 집합이다.
    pub(crate) fn take_dml_origins(&self, owner: &VertexId) -> BTreeSet<OriginKey> {
        self.dml_origins
            .borrow_mut()
            .remove(owner)
            .unwrap_or_default()
    }

    /// Binder와 캐시 footprint가 같은 규칙으로 관계 키를 만든다.
    ///
    /// `parts`는 `name` 규칙으로 정규화한 이름 부분이다. 한 부분이면 기본 스키마를
    /// 붙이고, 세 부분이면 수집 database와 같을 때만 로컬 관계로 본다. database
    /// 부분도 수집 database와 같은 `database_key`로 접는다 — SQL Server의
    /// `MyDb.dbo.t`를 소문자로 접힌 수집 database와 비교해야 하기 때문이다.
    fn relation_key(&self, parts: &[String], default_schema: &str) -> Option<(String, String)> {
        match parts {
            [table] => Some((catalog_key(self.dialect, default_schema), table.clone())),
            [schema, table] => Some((schema.clone(), table.clone())),
            [database, schema, table]
                if self.database.as_deref()
                    == Some(database_key(self.dialect, database).as_str()) =>
            {
                Some((schema.clone(), table.clone()))
            }
            _ => None,
        }
    }

    pub(crate) fn local_qualified_relation(
        &self,
        name: &ObjectName,
    ) -> Result<(String, String), String> {
        let parts: Vec<_> = name
            .0
            .iter()
            .filter_map(|part| part.as_ident())
            .enumerate()
            .map(|(index, ident)| {
                if index == 0 && name.0.len() == 3 {
                    database_ident_key(self.dialect, ident)
                } else {
                    name_for_dialect(self.dialect, ident)
                }
            })
            .collect();
        let [database, schema, table] = parts.as_slice() else {
            return Err(format!(
                "relation '{}' has an unsupported catalog qualification",
                name
            ));
        };
        if self.database.as_deref() != Some(database.as_str()) {
            return Err(format!(
                "relation '{}' belongs to a different or unknown database/catalog",
                name
            ));
        }
        Ok((schema.clone(), table.clone()))
    }
}

struct Binder<'a, 'd> {
    catalog: &'a CatalogIndex<'d>,
    graph: &'a Graph,
    schema: &'a str,
    /// 한 부분 이름을 `schema` 대신 찾는 경로. routine 정의문의 `SET search_path`이거나, 선언이 없는 PostgreSQL
    /// 몸체가 모든 스키마에서 후보를 모으는 경로다. 없으면 `schema`에서만 찾는다.
    search_path: Option<&'a super::SearchPath>,
    /// 해석 중인 뷰의 이름. 뷰는 자신을 읽을 수 없으므로 한 부분 이름의 후보에서 뺀다.
    own_name: Option<&'a str>,
    reads: BTreeMap<VertexId, BTreeSet<(String, Option<SourceLocation>)>>,
    calls: BTreeMap<VertexId, BTreeSet<Option<SourceLocation>>>,
    /// 시퀀스를 쓰는 식. 뷰 해석이 간선으로 바꾼다.
    sequences: Vec<super::sequences::SequenceUse>,
    diagnostics: Vec<Diagnostic>,
    depth: usize,
    window_expansions: usize,
    /// 지금까지 이름 해석에 쓴 비교 수(`MAX_NAME_COMPARISONS`).
    comparisons: usize,
    /// 예산을 다 써서 컬럼 이름을 더 찾지 않는가.
    exhausted: bool,
    scalar_symbols: BTreeSet<String>,
    sqlite_trigger: bool,
    pseudo_relations: BTreeMap<String, Relation>,
    /// 문장열 안에서만 유효한 CTAS/temp 기호. 그래프 정점은 만들지 않고 생성
    /// 질의에서 물려받은 실제 source 컬럼 id만 보관한다.
    local_relations: BTreeMap<Vec<String>, Relation>,
}

/// 입력 원문과 parser 버전으로 근거를 재확인할 때 쓸 해시다.
pub(crate) fn body_hash(body: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(body.as_bytes()))
}

/// 캐시 키 비용을 시간 대신 횟수로 검증하게 하는 테스트 전용 계수다.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CacheKeyCounters {
    /// 몸체별 cache context 계산 횟수.
    pub(crate) contexts: usize,
    /// cache context가 문서 전체를 직렬화하거나 순회한 횟수.
    pub(crate) document_passes: usize,
}

#[cfg(test)]
thread_local! {
    /// 테스트는 스레드마다 병렬로 돌므로 계수도 스레드마다 따로 둔다.
    static CACHE_KEY_COUNTERS: std::cell::Cell<CacheKeyCounters> =
        const { std::cell::Cell::new(CacheKeyCounters { contexts: 0, document_passes: 0 }) };
}

/// 현재 테스트 스레드의 계수를 돌려주고 0으로 되돌린다.
#[cfg(test)]
pub(crate) fn take_cache_key_counters() -> CacheKeyCounters {
    CACHE_KEY_COUNTERS.with(std::cell::Cell::take)
}

/// 현재 테스트 스레드의 계수를 갱신한다.
#[cfg(test)]
fn count_cache_key(update: impl FnOnce(&mut CacheKeyCounters)) {
    CACHE_KEY_COUNTERS.with(|counters| {
        let mut value = counters.get();
        update(&mut value);
        counters.set(value);
    });
}

/// 캐시 키에 쓰는 문서 단위 값을 enrich 한 번에 처음 필요할 때 한 번만 만든다.
///
/// 몸체마다 문서 전체를 직렬화·순회하면 비용이 몸체 수 × 문서 크기가 된다.
/// 캐시 없는 실행은 아무것도 만들지 않고, 신뢰 지문만 쓰는 실행은 문서 전체
/// 지문을 만들지 않는다.
#[derive(Default)]
struct CacheKeyMemo<'a> {
    /// `global\0{doc:?}`까지 흡수한 해시 상태. owner만 이어 붙여 기존 보수
    /// 지문과 같은 값을 만든다 — 외부 BodyCache가 저장한 키를 그대로 찾는다.
    conservative: OnceCell<Sha256>,
    /// owner 메타데이터를 찾지 못한 몸체가 쓰는 전체 스키마 표현의 해시.
    schemas: OnceCell<String>,
    /// owner·참조 관계 후보와 routine overload 모양.
    footprint: OnceCell<FootprintIndex<'a>>,
}

/// 신뢰 지문이 쓰는 문서 후보를 ASCII 대문자로 접은 (스키마, 이름)으로 찾는다.
///
/// 키를 방언 비교 중 가장 느슨한 ASCII 대소문자 무시로 접어 두고 꺼낼 때 방언
/// 비교로 거르면, 몸체마다 문서를 훑던 비교와 같은 후보를 같은 수만큼 얻는다.
struct FootprintIndex<'a> {
    objects: BTreeMap<(String, String), Vec<(&'a str, &'a ObjectDoc)>>,
    /// 트리거 owner의 부모 id → 그 id를 만든 객체.
    object_ids: BTreeMap<VertexId, Vec<(&'a str, &'a ObjectDoc)>>,
    routines: BTreeMap<(String, String), Vec<(&'a str, &'a RoutineDoc)>>,
    /// 모든 routine overload 모양을 정렬해 한 번만 계산한 해시.
    overloads: String,
    /// 이름이 겹쳐 `@kind`로 갈라진 정점 전체의 해시. `s.q`가 시퀀스에서 테이블로 바뀌고 시퀀스가
    /// `s.q@sequence`로 옮겨 가면, 이름은 그대로여도 저장한 간선의 대상 id가 다른 객체를 가리킨다.
    split_ids: String,
}

impl<'a> FootprintIndex<'a> {
    fn new(doc: &'a CatalogDocument, graph: &Graph) -> Self {
        #[cfg(test)]
        count_cache_key(|counters| counters.document_passes += 1);
        let mut index = Self {
            objects: BTreeMap::new(),
            object_ids: BTreeMap::new(),
            routines: BTreeMap::new(),
            overloads: String::new(),
            split_ids: String::new(),
        };
        let mut overloads = Vec::new();
        for schema in &doc.schemas {
            let schema_name = schema.name.as_str();
            for object in &schema.objects {
                let entry = (schema_name, object);
                let key = folded_key(schema_name, &object.name);
                index.objects.entry(key).or_default().push(entry);
                let id = VertexId::object(schema_name, &object.name);
                index.object_ids.entry(id).or_default().push(entry);
            }
            for routine in &schema.routines {
                let key = folded_key(schema_name, &routine.name);
                index
                    .routines
                    .entry(key)
                    .or_default()
                    .push((schema_name, routine));
                overloads.push(routine_footprint("routine", schema_name, routine));
            }
        }
        overloads.sort();
        index.overloads = digest_items(&overloads);
        let mut split_ids: Vec<String> = graph
            .vertices()
            .filter(|vertex| vertex.id.as_str().contains('@'))
            .map(|vertex| {
                footprint_entry(
                    "split",
                    &[vertex.id.as_str(), &format!("{:?}", vertex.kind)],
                )
            })
            .collect();
        split_ids.sort();
        index.split_ids = digest_items(&split_ids);
        index
    }

    /// 방언 비교로 스키마·이름이 같은 객체 후보.
    fn objects(&self, dialect: &str, schema: &str, name: &str) -> Vec<(&'a str, &'a ObjectDoc)> {
        let candidates = self.objects.get(&folded_key(schema, name));
        candidates
            .into_iter()
            .flatten()
            .filter(|(candidate, object)| {
                schema_name_eq(dialect, candidate, schema) && name_eq(dialect, &object.name, name)
            })
            .copied()
            .collect()
    }

    /// 트리거 정점의 부모 id를 만든 객체. owner 스키마 비교도 그대로 거친다.
    fn trigger_owners(
        &self,
        dialect: &str,
        schema: &str,
        trigger: &VertexId,
    ) -> Vec<(&'a str, &'a ObjectDoc)> {
        let candidates = trigger
            .parent()
            .and_then(|parent| self.object_ids.get(&parent));
        candidates
            .into_iter()
            .flatten()
            .filter(|(candidate, _)| schema_name_eq(dialect, candidate, schema))
            .copied()
            .collect()
    }

    /// 방언 비교로 스키마·이름이 같은 routine 후보.
    fn routines(&self, dialect: &str, schema: &str, name: &str) -> Vec<(&'a str, &'a RoutineDoc)> {
        let candidates = self.routines.get(&folded_key(schema, name));
        candidates
            .into_iter()
            .flatten()
            .filter(|(candidate, routine)| {
                schema_name_eq(dialect, candidate, schema) && name_eq(dialect, &routine.name, name)
            })
            .copied()
            .collect()
    }
}

impl<'a> CatalogIndex<'a> {
    /// 몸체가 실제로 소비하는 카탈로그 모양을 fingerprint한다.
    ///
    /// SQL을 정상적으로 AST로 읽으면 참조한 관계의 후보·컬럼 순서와 routine
    /// overload 집합만 포함해 unrelated 구조 변경은 다른 소유자의 결과를
    /// 무효화하지 않는다. 문장을 읽지 못하면 전체 document 표현을 fingerprint에
    /// 넣어 보수적인 global miss로 돌아간다. 문서 단위 값은 이 색인이 한 번만
    /// 만들므로 몸체 수가 늘어도 몸체마다 문서 전체를 다시 읽지 않는다.
    pub(crate) fn cache_context(
        &self,
        graph: &Graph,
        owner: &VertexId,
        body: &str,
    ) -> CacheContext {
        #[cfg(test)]
        count_cache_key(|counters| counters.contexts += 1);
        // 선언된 search_path는 경로의 모든 스키마가 한 부분 이름의 해석을 바꿀 수 있어
        // 관계 footprint로 좁히지 않는다.
        if wraps_definition_or_dynamic_sql(body)
            || super::routine_search_path(self.dialect, body, |_| true).is_some()
        {
            return self.conservative_context(graph, owner);
        }
        let dialect = super::dialect_for(self.dialect);
        let parsed = super::parse_limits::parse_sql(dialect.as_ref(), body);
        let Ok(statements) = parsed else {
            return self.conservative_context(graph, owner);
        };
        if !statements.iter().all(footprint_covers) {
            return self.conservative_context(graph, owner);
        }
        self.scoped_context(graph, owner, &statements)
    }

    /// 문서 전체 표현과 owner 정점으로 전역 miss 지문을 만든다. 문서 부분은
    /// enrich마다 한 번만 해시하고 몸체마다 owner만 이어 붙인다.
    fn conservative_context(&self, graph: &Graph, owner: &VertexId) -> CacheContext {
        let prefix = self.cache_keys.conservative.get_or_init(|| {
            #[cfg(test)]
            count_cache_key(|counters| counters.document_passes += 1);
            let mut hasher = Sha256::new();
            hash_formatted(&mut hasher, format_args!("global\0{:?}", self.doc));
            hasher
        });
        let mut hasher = prefix.clone();
        hash_formatted(&mut hasher, format_args!("\0{:?}", graph.vertex(owner)));
        CacheContext::conservative(format!("sha256:{:x}", hasher.finalize()))
    }

    /// owner·참조 관계의 모양과 routine overload 모양으로 신뢰 지문을 만든다.
    fn scoped_context(
        &self,
        graph: &Graph,
        owner: &VertexId,
        statements: &[Statement],
    ) -> CacheContext {
        let index = self
            .cache_keys
            .footprint
            .get_or_init(|| FootprintIndex::new(self.doc, graph));
        let mut footprint = vec![
            format!("dialect={}", self.doc.dialect),
            format!("owner={}", owner),
            format!("owner-vertex={:?}", graph.vertex(owner)),
            format!("context={:?}", self.doc.context),
        ];
        let owner_metadata_found = self.owner_footprint(index, graph.vertex(owner), &mut footprint);
        if !owner_metadata_found {
            footprint.push(format!("owner-metadata-missing={}", self.schemas_digest()));
        }
        let owner_schema = graph.vertex(owner).map(|vertex| vertex.schema.as_str());
        self.relation_footprint(
            index,
            owner_schema.unwrap_or_default(),
            statements,
            &mut footprint,
        );
        // routine 호출의 한정 방식은 방언마다 다르다. 모든 스키마의 overload
        // 모양을 포함해 불완전한 호출 문맥으로 signature를 고정하지 않는다.
        footprint.push(format!("routines={}", index.overloads));
        footprint.push(format!("split-ids={}", index.split_ids));
        if uses_sequence(self.dialect, statements) {
            footprint.push(format!("sequences={:?}", self.sequences()));
        }
        footprint.sort();
        CacheContext {
            fingerprint: digest_items(&footprint),
            trusted: owner_metadata_found,
        }
    }

    /// owner 자신의 객체·트리거·routine 모양을 담고, 하나라도 찾았는지 돌려준다.
    fn owner_footprint(
        &self,
        index: &FootprintIndex<'_>,
        owner: Option<&schemagraph_core::Vertex>,
        footprint: &mut Vec<String>,
    ) -> bool {
        let schema = owner
            .map(|vertex| vertex.schema.as_str())
            .unwrap_or_default();
        let name = owner.map(|vertex| vertex.name.as_str()).unwrap_or_default();
        let base_name = name.split_once('@').map(|(name, _)| name).unwrap_or(name);
        let objects = match owner {
            Some(vertex) if owns_catalog_object(vertex.kind) => {
                index.objects(self.dialect, schema, base_name)
            }
            Some(vertex) if vertex.kind == VertexKind::Trigger => {
                index.trigger_owners(self.dialect, schema, &vertex.id)
            }
            _ => Vec::new(),
        };
        let routines = index.routines(self.dialect, schema, base_name);
        let found = !objects.is_empty() || !routines.is_empty();
        for (schema_name, object) in objects {
            footprint.push(object_footprint("owner-object", schema_name, object));
            for trigger in &object.triggers {
                footprint.push(footprint_entry(
                    "owner-trigger",
                    &[&trigger.name, &trigger.body.is_some().to_string()],
                ));
            }
        }
        for (schema_name, routine) in routines {
            footprint.push(routine_footprint("owner-routine", schema_name, routine));
        }
        found
    }

    /// 문서의 모든 시퀀스 이름. 시퀀스 참조는 관계 방문에 나오지 않아 이름별로 좁히지 않는다.
    fn sequences(&self) -> BTreeSet<(&str, &str)> {
        let objects = self.doc.schemas.iter().flat_map(|schema| {
            let name = schema.name.as_str();
            schema.objects.iter().map(move |object| (name, object))
        });
        objects
            .filter(|(_, object)| object.kind == "sequence")
            .map(|(schema, object)| (schema, object.name.as_str()))
            .collect()
    }

    /// 몸체가 참조한 관계마다 후보 객체의 모양을, 후보가 없으면 그 사실을 담는다.
    fn relation_footprint(
        &self,
        index: &FootprintIndex<'a>,
        owner_schema: &str,
        statements: &[Statement],
        footprint: &mut Vec<String>,
    ) {
        for parts in relation_names(self.dialect, statements) {
            let Some((ref_schema, ref_name)) = self.relation_key(&parts, owner_schema) else {
                let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
                footprint.push(footprint_entry("cross-database", &parts));
                continue;
            };
            // PostgreSQL 몸체의 한정하지 않은 이름은 search_path를 모르면 모든 수집 스키마에서
            // 후보를 찾는다(`SearchPath::undeclared`). 다른 스키마에 같은 이름이 생기면 답이 바뀌고,
            // 후보가 하나뿐이면 그 컬럼 구성이 결과를 정한다.
            if parts.len() == 1 && matches!(self.dialect, "postgres" | "postgresql") {
                for schema in self.doc.schemas.iter().filter(|s| s.name != ref_schema) {
                    let elsewhere = self.relation_candidates(index, &schema.name, &ref_name);
                    footprint.extend(
                        elsewhere
                            .into_iter()
                            .map(|(schema, object)| object_footprint("elsewhere", schema, object)),
                    );
                }
            }
            let candidates = self.relation_candidates(index, &ref_schema, &ref_name);
            if candidates.is_empty() {
                footprint.push(footprint_entry("missing-object", &[&ref_schema, &ref_name]));
                // SQL Server 누락 메시지는 대소문자만 다른 관계를 적는다(case_only_hint).
                // 그 변형이 생기거나 사라지면 저장한 메시지가 낡으므로 지문에 넣는다.
                if matches!(self.dialect, "sqlserver" | "mssql") {
                    let variants = index.objects.get(&folded_key(&ref_schema, &ref_name));
                    footprint.extend(variants.into_iter().flatten().map(|(schema, object)| {
                        footprint_entry("case-variant", &[schema, &object.name, &object.kind])
                    }));
                }
            }
            footprint.extend(
                candidates
                    .into_iter()
                    .map(|(schema, object)| object_footprint("object", schema, object)),
            );
        }
    }

    /// Binder가 고를 관계 후보. ci 방언은 DML 경로의 vertex_hit가 대소문자 무시
    /// 단일 후보도 고르므로, Binder 후보를 포함하는 접힌 후보 전체를 담는다.
    fn relation_candidates(
        &self,
        index: &FootprintIndex<'a>,
        schema: &str,
        name: &str,
    ) -> Vec<(&'a str, &'a ObjectDoc)> {
        if matches!(self.dialect, "oracle" | "db2") {
            return index.objects(self.dialect, schema, name);
        }
        // SQLite는 이 분기를 타지 않는다. 아래 `self.tables`는 Binder가 관계를 찾는 바로 그
        // 색인이다 — 참조 이름(`name`)과 카탈로그 이름(`catalog_key`)을 같은 ASCII 규칙으로
        // 접으므로, SQLite가 같은 객체로 보는 대소문자 변형만 후보가 된다.
        if self.fold_relation_case && self.dialect != "sqlite" {
            // MySQL(lower_case_table_names≠0)·SQL Server(CI collation)는 정확 일치가
            // 없을 때 대소문자만 다른 단일 후보를 잇는다. 그 변형이 생기거나 사라지면
            // 해석이 바뀌므로 접힌 변형 전체를 지문에 넣는다.
            return index
                .objects
                .get(&folded_key(schema, name))
                .cloned()
                .unwrap_or_default();
        }
        let key = (schema.to_owned(), name.to_owned());
        self.tables.get(&key).cloned().unwrap_or_default()
    }

    /// owner 메타데이터가 없을 때 쓰는 전체 스키마 표현의 해시를 한 번만 만든다.
    fn schemas_digest(&self) -> &str {
        self.cache_keys.schemas.get_or_init(|| {
            #[cfg(test)]
            count_cache_key(|counters| counters.document_passes += 1);
            let mut hasher = Sha256::new();
            hash_formatted(&mut hasher, format_args!("{:?}", self.doc.schemas));
            format!("sha256:{:x}", hasher.finalize())
        })
    }
}

/// 단일 몸체의 cache context — 테스트가 문서마다 새 색인으로 지문을 비교한다.
#[cfg(test)]
pub(crate) fn cache_context(
    doc: &CatalogDocument,
    graph: &Graph,
    owner: &VertexId,
    body: &str,
) -> CacheContext {
    CatalogIndex::new(doc).cache_context(graph, owner, body)
}

/// 정의 껍질이나 동적 SQL은 몸체만으로 소비하는 이름을 고정할 수 없다.
fn wraps_definition_or_dynamic_sql(body: &str) -> bool {
    // 공백의 종류와 개수는 머리의 뜻을 바꾸지 않는다 — `CREATE\nFUNCTION`도 정의문이고, 이를
    // 놓치면 몸체 관계를 모르는 좁은 지문으로 저장해 관계가 바뀐 뒤에도 재사용한다.
    let uppercase = body
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase();
    [
        "CREATE FUNCTION",
        "CREATE PROCEDURE",
        "CREATE TRIGGER",
        "CREATE OR REPLACE FUNCTION",
        "CREATE OR REPLACE PROCEDURE",
        "CREATE OR REPLACE TRIGGER",
        "EXECUTE ",
        "EXECUTE(",
        "EXEC ",
        "EXEC(",
    ]
    .iter()
    .any(|keyword| uppercase.contains(keyword))
}

/// 관계 방문만으로 소비하는 카탈로그 이름을 모두 얻을 수 있는 문장인가.
///
/// 정의문은 몸체를 문자열이나 따로 읽는 텍스트로 품고, 다른 문장은 대상 이름을 방문자에 알리지 않는다.
/// 원문 머리(`CREATE OR ALTER …`, `CREATE /* c */ FUNCTION`, `CREATE DEFINER=…`)를 나열해 거르면
/// 표기 하나만 빠져도 낡은 결과를 재사용하므로, 읽은 문장 종류로 허용할 것만 정한다.
fn footprint_covers(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update { .. }
            | Statement::Delete(_)
            | Statement::Merge { .. }
            | Statement::Copy { .. }
            | Statement::CreateView { .. }
    )
}

/// 문장 어디에든 시퀀스를 쓰는 식이 있는가.
fn uses_sequence(dialect: &str, statements: &[Statement]) -> bool {
    let folding = super::identifiers::Folding::for_dialect(dialect);
    statements.iter().any(|statement| {
        sqlparser::ast::visit_expressions(statement, |expr| {
            if super::sequences::sequence_use(folding, expr, true).is_some() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    })
}

/// 몸체가 참조한 관계 이름을 Binder::parts와 같은 `name` 규칙으로 정규화한다.
/// 같은 규칙이어야 footprint 후보가 Binder가 해석할 후보와 같아진다.
fn relation_names(dialect: &str, statements: &[Statement]) -> BTreeSet<Vec<String>> {
    let mut relation_names = BTreeSet::new();
    for statement in statements {
        let _ = visit_relations(statement, |relation| {
            let parts = relation.0.iter().filter_map(|part| part.as_ident());
            relation_names.insert(parts.map(|ident| name(dialect, ident)).collect::<Vec<_>>());
            ControlFlow::<()>::Continue(())
        });
        // COPY의 테이블 이름은 관계 방문에 나오지 않지만 대상 컬럼 목록이 결과를 정한다.
        if let Statement::Copy {
            source: sqlparser::ast::CopySource::Table { table_name, .. },
            ..
        } = statement
        {
            let parts = table_name.0.iter().filter_map(|part| part.as_ident());
            relation_names.insert(parts.map(|ident| name(dialect, ident)).collect());
        }
    }
    relation_names
}

/// 몸체가 catalog 객체 자신(뷰 등)인 owner kind.
fn owns_catalog_object(kind: VertexKind) -> bool {
    matches!(
        kind,
        VertexKind::Table
            | VertexKind::View
            | VertexKind::MaterializedView
            | VertexKind::Synonym
            | VertexKind::Sequence
            | VertexKind::Type
    )
}

/// 방언 비교 중 가장 느슨한 비교의 키. Oracle·Db2가 접는 ASCII 밖 글자까지 같은 규칙으로 접는다.
fn folded_key(schema: &str, name: &str) -> (String, String) {
    use super::identifiers::upper;
    (upper(schema), upper(name))
}

/// 정렬된 항목을 길이와 함께 해시한다 — 이름에 NUL이 들어도 항목 경계가 섞이지 않는다.
fn digest_items(items: &[String]) -> String {
    let mut hasher = Sha256::new();
    for item in items {
        hasher.update(item.len().to_le_bytes());
        hasher.update(item.as_bytes());
    }
    format!("sha256:{:x}", hasher.finalize())
}

/// 서식 결과를 문자열로 모으지 않고 해시에 흘려 문서 크기만 한 임시 할당을
/// 피한다. 흘린 바이트는 같은 서식의 `format!` 결과와 같다.
fn hash_formatted(hasher: &mut Sha256, arguments: std::fmt::Arguments<'_>) {
    // DigestWriter는 오류를 내지 않고 derive(Debug)는 쓰기 오류만 전파하므로
    // 이 쓰기는 실패할 수 없다.
    std::fmt::Write::write_fmt(&mut DigestWriter(hasher), arguments)
        .expect("hashing formatted output cannot fail");
}

/// `fmt::Write`로 받은 조각을 그대로 해시에 넣는다.
struct DigestWriter<'a>(&'a mut Sha256);

impl std::fmt::Write for DigestWriter<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0.update(text.as_bytes());
        Ok(())
    }
}

fn schema_name_eq(dialect: &str, left: &str, right: &str) -> bool {
    if matches!(dialect, "oracle" | "db2") {
        super::identifiers::upper(left) == super::identifiers::upper(right)
    } else {
        left == right
    }
}

fn name_eq(dialect: &str, left: &str, right: &str) -> bool {
    if matches!(dialect, "oracle" | "db2") {
        super::identifiers::upper(left) == super::identifiers::upper(right)
    } else if matches!(dialect, "sqlite" | "mysql" | "mariadb") {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn object_shape(object: &ObjectDoc) -> String {
    let mut columns: Vec<_> = object
        .columns
        .iter()
        .map(|column| {
            footprint_entry(
                "column",
                &[
                    &column.name,
                    &column.data_type,
                    &column.ordinal.to_string(),
                    &column.nullable.to_string(),
                    &column.pk_position.to_string(),
                ],
            )
        })
        .collect();
    columns.sort();
    format!("{}|{}", object.body.is_some(), columns.join(","))
}

/// 목적지가 없는 단일 SELECT만 읽기 해석기로 보내고 SELECT INTO는 DML로 남긴다.
///
/// 앞에 WITH가 붙은 INSERT·UPDATE·DELETE도 sqlparser에서는 `Statement::Query`다. 그 문장을
/// 읽기 해석기로 보내면 쓰기 대상이 사라지므로 DML 경로에 남긴다.
///
/// 문장 뒤에 `;` 없이 `END`가 오고 그 뒤를 읽지 못하는 몸체(`select id from audit end where end.id = 1` —
/// SQLite·MySQL은 `end`를 별칭으로 받는다)도 그 앞이 한 SELECT면 읽기 해석기로 보낸다. 해석기는 읽은
/// 앞부분의 간선을 남기고 부분 분석으로 표시한다(`enrich_view`).
pub(crate) fn is_select(dialect: &dyn Dialect, body: &str) -> bool {
    super::parse_limits::parse_sql_prefix(dialect, body).is_ok_and(|prefix| {
        let s = prefix.statements;
        s.len() == 1
            && matches!(&s[0], Statement::Query(query) if super::query_dml_statement(query).is_none())
            && !super::is_column_dml_statement(&s[0])
    })
}

/// DML 대상 이름을 WITH의 CTE보다 카탈로그 테이블로 먼저 찾는 방언인가(`cte_target::Rule::Table`).
fn dml_target_ignores_ctes(dialect: &str) -> bool {
    super::cte_target::rule(dialect) == super::cte_target::Rule::Table
}

/// 카탈로그 쪽 스키마·관계·routine 이름을 `name`과 같은 규칙의 키로 만든다.
///
/// SQLite는 식별자를 `sqlite3_stricmp`와 같은 규칙으로 비교하고, 그 규칙은 ASCII 26자만
/// 접는다(<https://www.sqlite.org/c3ref/stricmp.html>, 소스의 `sqlite3UpperToLower`). Unicode
/// 규칙으로 접으면 `ÉTUDIANTS`와 `étudiants`, 켈빈 기호와 `k`처럼 SQLite가 다른 객체로 보는
/// 이름이 한 키가 된다.
fn catalog_key(dialect: &str, value: &str) -> String {
    if dialect == "sqlite" {
        value.to_ascii_lowercase()
    } else {
        value.to_owned()
    }
}

fn database_key(dialect: &str, value: &str) -> String {
    match dialect {
        "sqlite" | "mysql" | "mariadb" | "sqlserver" => value.to_ascii_lowercase(),
        _ => value.to_owned(),
    }
}

fn database_ident_key(dialect: &str, ident: &Ident) -> String {
    if matches!(dialect, "sqlite" | "mysql" | "mariadb" | "sqlserver") {
        ident.value.to_ascii_lowercase()
    } else {
        name_for_dialect(dialect, ident)
    }
}

/// 카탈로그 객체의 컬럼 목록을 모른다고 봐야 하는가.
///
/// SQLite 테이블·뷰는 컬럼이 0개일 수 없다. 컬럼 없는 SQLite 객체는 수집기가 컬럼을 읽지
/// 못한 것(SQLite가 컴파일하지 못한 뷰)이라, 그 위의 `*`가 아무것도 펼치지 않는다고 확정하면
/// 깨진 뷰를 읽는 몸체가 진단 없이 완전 분석이 된다. PostgreSQL처럼 컬럼 없는 테이블을 허용하는
/// 방언에서는 빈 목록도 사실이다.
fn columns_unknown(dialect: &str, object: &ObjectDoc) -> bool {
    dialect == "sqlite" && object.columns.is_empty()
}

/// 컬럼 이름은 방언의 열 비교 규칙으로만 정규화한다. 테이블·스키마·테이블
/// 별칭은 같은 규칙을 공유하지 않으므로 `name`을 그대로 사용해야 한다.
///
/// SQLite 컬럼도 다른 식별자처럼 ASCII 대소문자만 무시한다(`catalog_key`). MySQL·MariaDB
/// 컬럼 이름 규칙은 SQLite와 따로 정해지므로 기존 Unicode 접기를 그대로 둔다.
fn column_key(dialect: &str, value: &str) -> String {
    match dialect {
        "sqlite" => value.to_ascii_lowercase(),
        "mysql" | "mariadb" => value.to_lowercase(),
        _ => value.to_owned(),
    }
}

/// 몸체 식별자를 방언의 비교 규칙으로 정규화한다.
///
/// SQLite는 인용 여부와 무관하게 ASCII 대소문자만 무시한다 — 카탈로그 키(`catalog_key`)와
/// 객체 단위 해석(`vertex_hit`의 ASCII 접기)이 같은 규칙이어야 한 몸체의 객체 간선과 컬럼
/// 간선이 같은 대상을 가리킨다.
pub(super) fn name(dialect: &str, ident: &Ident) -> String {
    if dialect == "sqlite" {
        return ident.value.to_ascii_lowercase();
    }
    if ident.quote_style.is_some() {
        return ident.value.clone();
    }
    super::identifiers::Folding::for_dialect(dialect).fold(&ident.value)
}

/// SQL 식별자의 컬럼 위치를 해석한다. 인용 여부에 따른 PostgreSQL·Oracle의
/// 대소문자 의미는 `name`에 맡기고, MySQL/SQLite의 열 비교만 `column_key`로
/// 접는다.
fn column_name(dialect: &str, ident: &Ident) -> String {
    column_key(dialect, &name(dialect, ident))
}

fn location(item: &impl Spanned) -> Option<SourceLocation> {
    let span = item.span();
    (span.start.line > 0 && span.end.line > 0).then_some(SourceLocation {
        line: span.start.line,
        column: span.start.column,
        end_line: span.end.line,
        end_column: span.end.column,
    })
}

fn ident_location(ident: &Ident) -> Option<SourceLocation> {
    let span = ident.span;
    (span.start.line > 0 && span.end.line > 0).then_some(SourceLocation {
        line: span.start.line,
        column: span.start.column,
        end_line: span.end.line,
        end_column: span.end.column,
    })
}

impl Binder<'_, '_> {
    /// 함수 호출 하나를 해석한다. `arguments`는 호출에 적은 인자들이다.
    fn call(
        &mut self,
        function: &ObjectName,
        arguments: super::builtins::CallArguments,
        source: Option<SourceLocation>,
    ) {
        let parts = self.parts(function);
        let quoted_name = function
            .0
            .last()
            .and_then(|part| part.as_ident())
            .is_some_and(|ident| ident.quote_style.is_some());
        if let ([routine], Some(path)) = (parts.as_slice(), self.search_path) {
            self.call_through_path(function, routine, path, (quoted_name, arguments), source);
            return;
        }
        let default = catalog_key(self.catalog.dialect, self.schema);
        let (schema, routine) = match parts.as_slice() {
            [routine] => (default.clone(), routine.clone()),
            [schema, routine]
                if self
                    .catalog
                    .routines
                    .contains(&(schema.clone(), routine.clone())) =>
            {
                (schema.clone(), routine.clone())
            }
            [pkg, routine]
                if self
                    .catalog
                    .routines
                    .contains(&(default.clone(), format!("{pkg}.{routine}"))) =>
            {
                (default.clone(), format!("{pkg}.{routine}"))
            }
            [schema, routine] => (schema.clone(), routine.clone()),
            [schema, pkg, routine] => (schema.clone(), format!("{pkg}.{routine}")),
            _ => {
                self.note(
                    "SG_CALL_UNRESOLVED",
                    format!("function '{function}' has an unsupported qualified name"),
                    source,
                );
                return;
            }
        };
        let known = self
            .catalog
            .routines
            .contains(&(schema.clone(), routine.clone()));
        let folding = super::identifiers::Folding::for_dialect(self.catalog.dialect);
        // PostgreSQL의 "substring"은 같은 소문자 내장 함수지만 "SUBSTRING"은
        // 다른 식별자다. 인용 이름을 대소문자 무시로 접어 내장 함수로 숨기지 않는다.
        let builtin_spelling = !quoted_name
            || (matches!(self.catalog.dialect, "postgres" | "postgresql")
                && routine == routine.to_ascii_lowercase());
        if !known
            && builtin_spelling
            && super::builtins::is_builtin_name(folding, &routine)
            && (parts.len() == 1
                || super::builtins::is_builtin_schema(
                    folding,
                    matches!(self.catalog.dialect, "sqlserver" | "mssql"),
                    &schema,
                ))
        {
            if folding == super::identifiers::Folding::AsciiLower {
                self.check_builtin(function, &schema, &routine, parts.len(), arguments, source);
            }
            return;
        }
        let hit = if let Some((pkg, member)) = routine.split_once('.') {
            super::resolve_pkg_member(self.graph, &schema, pkg, member, self.catalog.lookup(false))
        } else if known {
            super::resolve_routine(self.graph, &schema, &routine, self.catalog.lookup(false))
        } else {
            super::RoutineHit::None
        };
        let postgres = folding == super::identifiers::Folding::AsciiLower;
        if postgres
            && parts.len() == 1
            && builtin_spelling
            && super::builtins::is_builtin_name(folding, &routine)
        {
            self.record_choice(function, &routine, arguments, hit, source);
        } else if postgres {
            self.record_narrowed(function, &arguments, hit, source);
        } else {
            self.record_call(function, hit, source);
        }
    }

    /// 문서의 routine과 이름이 겹치지 않는 PostgreSQL 내장 함수 호출. 내장 함수도 받지 못하면 대상을 모르는 호출이다.
    fn check_builtin(
        &mut self,
        function: &ObjectName,
        schema: &str,
        routine: &str,
        parts: usize,
        arguments: super::builtins::CallArguments,
        source: Option<SourceLocation>,
    ) {
        let arguments = arguments.seen_through(self.types_shadowed());
        // 한 부분 이름은 `pg_catalog`에서 찾는다.
        let schema = if parts == 1 { "pg_catalog" } else { schema };
        if !super::builtins::system_function_takes(schema, routine, &arguments) {
            self.note(
                "SG_CALL_UNRESOLVED",
                format!(
                    "function '{function}' does not take {} argument(s) as a built-in function and no collected routine matches",
                    arguments.count
                ),
                source,
            );
        }
    }

    /// routine 정의문이 선언한 search_path로 한 부분 함수 이름을 해석한다. 경로의 모든 수집
    /// 스키마에서 후보를 모으므로 스키마마다 다른 오버로드는 모호함으로 남는다.
    fn call_through_path(
        &mut self,
        function: &ObjectName,
        routine: &str,
        path: &super::SearchPath,
        (quoted_name, arguments): (bool, super::builtins::CallArguments),
        source: Option<SourceLocation>,
    ) {
        let known = path.collected().any(|schema| {
            self.catalog.routines.contains(&(
                catalog_key(self.catalog.dialect, schema),
                routine.to_owned(),
            ))
        });
        let builtin_spelling = !quoted_name || routine == routine.to_ascii_lowercase();
        let builtin_name = builtin_spelling
            && super::builtins::is_builtin_name(super::identifiers::Folding::AsciiLower, routine);
        let hit = if known {
            path.routine_hit(
                self.graph,
                self.catalog,
                routine,
                Some(&arguments),
                self.catalog.lookup(false),
            )
        } else if builtin_name {
            // 이름이 문서에 없어도 내장 함수가 받지 못하는 인자 수면 대상을 모르는 호출이다.
            Some(super::RoutineHit::None)
        } else {
            path.collected().next().map(|_| super::RoutineHit::None)
        };
        match hit {
            Some(hit) if builtin_name => {
                self.record_choice(function, routine, arguments, hit, source)
            }
            Some(hit) => self.record_narrowed(function, &arguments, hit, source),
            None => self.note(
                "SG_CALL_UNRESOLVED",
                format!("function '{function}' is not in a collected search_path schema"),
                source,
            ),
        }
    }

    /// 내장 함수와 이름이 같을 수 있는 호출을 인자 수로 가른다. 이름만 같은 사용자 함수를 확정하면
    /// `generate_series(1, 2)`가 한 인자 사용자 함수의 호출이 된다.
    fn record_choice(
        &mut self,
        function: &ObjectName,
        routine: &str,
        arguments: super::builtins::CallArguments,
        hit: super::RoutineHit,
        source: Option<SourceLocation>,
    ) {
        use super::builtins::{choose, Choice};
        let arguments = arguments.seen_through(self.types_shadowed());
        match choose(self.graph, self.catalog, routine, &arguments, [hit]) {
            Choice::Builtin => {}
            Choice::User(hit) => self.record_call(function, hit, source),
            Choice::Undecided(candidates) => self.diagnostics.push(
                Diagnostic::new(
                    "SG_CALL_AMBIGUOUS",
                    format!(
                        "function '{function}' may be the built-in function or one of {} user overload(s); no target guessed",
                        candidates.len()
                    ),
                    source,
                )
                .with_candidates(candidates),
            ),
        }
    }

    /// 이름으로 찾은 routine 가운데 호출의 인자 수를 받을 수 있는 것만 호출 근거나 후보로 남긴다.
    fn record_narrowed(
        &mut self,
        function: &ObjectName,
        arguments: &super::builtins::CallArguments,
        hit: super::RoutineHit,
        source: Option<SourceLocation>,
    ) {
        use super::builtins::{narrow, Narrowed};
        match narrow(self.graph, self.catalog, hit, arguments) {
            Narrowed::Hit(hit) => self.record_call(function, hit, source),
            Narrowed::Rejected => self.note(
                "SG_CALL_UNRESOLVED",
                format!(
                    "no collected overload of function '{function}' takes {} argument(s)",
                    arguments.count
                ),
                source,
            ),
        }
    }

    /// 선언한 경로에서 사용자 타입이 `regclass` 같은 내장 타입 이름을 가릴 수 있는가.
    fn types_shadowed(&self) -> bool {
        // 서버가 출력한 뷰 정의에서 한정하지 않은 `regclass`는 내장 타입이다. 가려진 타입은 스키마까지 적는다.
        self.own_name.is_none() && self.search_path.is_some_and(|path| path.shadows_types())
    }

    /// 해석 결과를 호출 근거나 진단으로 남긴다.
    fn record_call(
        &mut self,
        function: &ObjectName,
        hit: super::RoutineHit,
        source: Option<SourceLocation>,
    ) {
        match hit {
            super::RoutineHit::One(id) => {
                self.calls.entry(id).or_default().insert(source);
            }
            super::RoutineHit::Ambiguous(candidates) => {
                // 확정 간선 없이 후보만 진단에 싣는다 — dead가 불릴 수 있는 오버로드를
                // 후보로 내지 않게 하는 근거이고, query/impact의 확정 의존은 그대로다.
                let message = format!(
                    "function '{function}' has {} matching overloads; no target guessed",
                    candidates.len()
                );
                self.diagnostics.push(
                    Diagnostic::new("SG_CALL_AMBIGUOUS", message, source)
                        .with_candidates(candidates),
                );
            }
            super::RoutineHit::None => self.note(
                "SG_CALL_UNRESOLVED",
                format!("function '{function}' was not resolved in the collected catalog"),
                source,
            ),
        }
    }
    fn note(&mut self, code: &str, message: String, location: Option<SourceLocation>) {
        self.diagnostics.push(Diagnostic {
            code: code.into(),
            message,
            location,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
    }

    /// 이름 해석에 드는 일을 예산에서 뺀다. 예산을 다 썼으면 거짓이고, 그 사실은 한 번만 진단으로 남긴다.
    ///
    /// 다 쓴 뒤에도 관계와 함수 호출은 계속 모은다 — 컬럼 이름만 찾지 않는다.
    fn charge(&mut self, comparisons: usize) -> bool {
        if self.exhausted {
            return false;
        }
        self.comparisons = self.comparisons.saturating_add(comparisons);
        if self.comparisons > MAX_NAME_COMPARISONS {
            self.exhausted = true;
            self.note(
                "SG_SCOPE_LIMIT",
                format!(
                    "column resolution needs more than {MAX_NAME_COMPARISONS} name comparisons; columns after that point were not resolved"
                ),
                None,
            );
        }
        !self.exhausted
    }

    /// 진단이 `before`개였을 때부터 읽은 식에 풀지 못한 이름이 있을 수 있는가. 예산을 다 쓴 뒤에는 이름마다
    /// 진단을 남기지 않으므로 늘 그렇다.
    fn unresolved_since(&self, before: usize) -> bool {
        self.exhausted || self.diagnostics.len() > before
    }

    fn read(&mut self, id: VertexId, role: &str, source: Option<SourceLocation>) {
        self.reads
            .entry(id)
            .or_default()
            .insert((role.to_owned(), source));
    }

    fn query(&mut self, query: &Query, inherited: &Ctes, outer: Option<Rc<Scope>>) -> Relation {
        if self.depth >= 64 {
            self.note(
                "SG_SCOPE_DEPTH",
                "query nesting exceeds the 64-scope analysis limit".into(),
                location(query),
            );
            return Relation {
                unknown: true,
                ..Relation::default()
            };
        }
        self.depth += 1;
        let bound;
        let ctes = match &query.with {
            Some(with) => {
                bound = self.bind_ctes(with, Some(inherited), outer.clone());
                &bound
            }
            None => inherited,
        };
        let (result, scope) = self.set(&query.body, ctes, outer);
        if let Some(order) = &query.order_by {
            self.visit(
                order,
                &scope,
                ctes,
                "ordering",
                &result.columns,
                &scope.named_windows,
            );
        }
        if let Some(limit) = &query.limit_clause {
            self.visit(limit, &scope, ctes, "limit", &[], &scope.named_windows);
        }
        if let Some(fetch) = &query.fetch {
            self.visit(fetch, &scope, ctes, "limit", &[], &scope.named_windows);
        }
        if !query.pipe_operators.is_empty() || query.for_clause.is_some() {
            self.note(
                "SG_QUERY_MODIFIER",
                "query result modifiers are not fully interpreted".into(),
                location(query),
            );
        }
        self.depth -= 1;
        result
    }

    /// `WITH` 절의 CTE를 앞에서부터 해석해 물려받은 CTE에 더한다.
    ///
    /// 비재귀 CTE는 앞선 형제만 보고, RECURSIVE CTE는 자기 자신을 모르는 관계로 먼저
    /// 등록한다. SELECT와 앞에 WITH가 붙은 DML이 같은 규칙을 쓰도록 한 곳에 둔다.
    fn bind_ctes<'p>(
        &mut self,
        with: &sqlparser::ast::With,
        inherited: Option<&'p Ctes<'p>>,
        outer: Option<Rc<Scope>>,
    ) -> Ctes<'p> {
        let mut ctes = Ctes {
            own: BTreeMap::new(),
            outer: inherited,
        };
        // 뒤 형제를 볼 수 있는 WITH에서 이름을 먼저 등록하지 않으면, 앞 CTE가 같은 이름의 실제
        // 테이블을 읽은 것으로 확정된다. 아직 해석하지 않은 형제는 모르는 관계다.
        if with.recursive || self.catalog.dialect == "sqlite" {
            for cte in &with.cte_tables {
                let key = self
                    .catalog
                    .cte_key(&name(self.catalog.dialect, &cte.alias.name));
                ctes.own.insert(
                    key,
                    Relation {
                        unknown: true,
                        ..Relation::default()
                    },
                );
            }
        }
        for cte in &with.cte_tables {
            let key = self
                .catalog
                .cte_key(&name(self.catalog.dialect, &cte.alias.name));
            let mut relation = self.query(&cte.query, &ctes, outer.clone());
            self.alias(&mut relation, &cte.alias);
            ctes.own.insert(key, relation);
        }
        ctes
    }

    fn set(
        &mut self,
        set: &SetExpr,
        ctes: &Ctes,
        outer: Option<Rc<Scope>>,
    ) -> (Relation, Rc<Scope>) {
        match set {
            SetExpr::Select(select) => self.select(select, ctes, outer),
            SetExpr::Query(query) => {
                let result = self.query(query, ctes, outer.clone());
                let scope = Rc::new(Scope {
                    columns: result.columns.clone(),
                    outer,
                    ..Scope::default()
                });
                (result, scope)
            }
            SetExpr::SetOperation { .. } => self.set_operation_chain(set, ctes, outer),
            SetExpr::Values(values) => {
                let scope = Rc::new(Scope {
                    outer,
                    ..Scope::default()
                });
                let mut columns = Vec::new();
                for row in &values.rows {
                    for (i, expr) in row.iter().enumerate() {
                        if i >= columns.len() {
                            columns.push(Column {
                                name: format!("column{}", i + 1),
                                ..Column::default()
                            });
                        }
                        columns[i].sources.extend(self.visit(
                            expr,
                            &scope,
                            ctes,
                            "projection",
                            &[],
                            &BTreeMap::new(),
                        ));
                    }
                }
                (
                    Relation {
                        columns,
                        ..Relation::default()
                    },
                    scope,
                )
            }
            _ => {
                self.note(
                    "SG_SET_UNSUPPORTED",
                    "this query body is not supported for column analysis".into(),
                    None,
                );
                (
                    Relation {
                        unknown: true,
                        ..Relation::default()
                    },
                    Rc::new(Scope {
                        outer,
                        ..Scope::default()
                    }),
                )
            }
        }
    }

    /// 왼쪽으로 깊어지는 집합 연산 사슬을 반복문으로 결합한다.
    ///
    /// sqlparser는 `a UNION b UNION c`를 왼쪽 깊은 트리로 만든다. 왼쪽을 재귀로 내려가면
    /// 사슬 길이만큼 스택을 쓰므로, 왼쪽 등뼈를 모은 뒤 가장 안쪽 연산부터 재귀 때와
    /// 같은 순서(왼쪽 결과 → 오른쪽 결과 → 결합)로 처리한다.
    fn set_operation_chain(
        &mut self,
        set: &SetExpr,
        ctes: &Ctes,
        outer: Option<Rc<Scope>>,
    ) -> (Relation, Rc<Scope>) {
        let mut spine = Vec::new();
        let mut leftmost = set;
        while let SetExpr::SetOperation {
            op, left, right, ..
        } = leftmost
        {
            spine.push((op, right.as_ref()));
            leftmost = left.as_ref();
        }
        let (mut result, _) = self.set(leftmost, ctes, outer.clone());
        for (op, right) in spine.into_iter().rev() {
            let (right, _) = self.set(right, ctes, outer.clone());
            self.combine_set_operation(&mut result, right, op);
        }
        let scope = Rc::new(Scope {
            columns: result.columns.clone(),
            outer,
            ..Scope::default()
        });
        (result, scope)
    }

    /// 집합 연산 한 단계의 오른쪽 결과를 왼쪽 결과에 합친다.
    fn combine_set_operation(
        &mut self,
        left: &mut Relation,
        right: Relation,
        op: &sqlparser::ast::SetOperator,
    ) {
        if left.columns.len() != right.columns.len() {
            self.note(
                "SG_SET_WIDTH",
                "set-operation column counts differ; output lineage is partial".into(),
                None,
            );
            left.unknown = true;
        }
        for (l, r) in left.columns.iter_mut().zip(right.columns) {
            // INTERSECT는 양쪽에 공통인 값을 반환하므로 양쪽 출처를
            // 보존한다. EXCEPT의 오른쪽은 행을 제외하는 읽기 조건이다.
            if matches!(
                op,
                sqlparser::ast::SetOperator::Union | sqlparser::ast::SetOperator::Intersect
            ) {
                l.sources.extend(r.sources);
            }
            l.unknown |= r.unknown;
        }
        left.unknown |= right.unknown;
    }

    fn select(
        &mut self,
        select: &Select,
        ctes: &Ctes,
        outer: Option<Rc<Scope>>,
    ) -> (Relation, Rc<Scope>) {
        let mut scope = Scope {
            outer,
            ..Scope::default()
        };
        for from in &select.from {
            self.join(from, &mut scope, ctes);
        }
        let named_windows = self.named_windows(select);
        scope.named_windows = named_windows.clone();
        let scope = Rc::new(scope);
        self.analyze_named_windows(&named_windows, &scope, ctes);
        let mut columns = Vec::new();
        let mut unexpanded = false;
        for item in &select.projection {
            match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    let alias = match item {
                        SelectItem::ExprWithAlias { alias, .. } => {
                            column_name(self.catalog.dialect, alias)
                        }
                        _ => match expr {
                            Expr::Identifier(id) => column_name(self.catalog.dialect, id),
                            Expr::CompoundIdentifier(ids) => ids
                                .last()
                                .map(|id| column_name(self.catalog.dialect, id))
                                .unwrap_or_default(),
                            _ => expr.to_string(),
                        },
                    };
                    let before = self.diagnostics.len();
                    let sources = self.visit(expr, &scope, ctes, "projection", &[], &named_windows);
                    columns.push(Column {
                        name: alias,
                        sources,
                        unknown: self.unresolved_since(before),
                        location: location(expr),
                    });
                }
                SelectItem::Wildcard(options) => {
                    if scope.relations.is_empty() || scope.relations.iter().any(|r| r.unknown) {
                        self.note(
                            "SG_WILDCARD_UNKNOWN",
                            "wildcard includes an unresolved relation or has no FROM scope".into(),
                            location(item),
                        );
                    }
                    if self.charge_wildcard(scope.columns.len()) {
                        columns.extend(self.wildcard(
                            scope.columns.clone(),
                            options,
                            location(item),
                        ));
                    } else {
                        unexpanded = true;
                    }
                }
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(qualifier),
                    options,
                ) => {
                    let key = self.parts(qualifier);
                    let matches: Vec<_> = scope
                        .relations
                        .iter()
                        .filter(|r| r.aliases.contains(&key))
                        .collect();
                    if matches.len() == 1
                        && !matches[0].unknown
                        && !self.charge_wildcard(matches[0].columns.len())
                    {
                        unexpanded = true;
                    } else if matches.len() == 1 && !matches[0].unknown {
                        columns.extend(self.wildcard(
                            matches[0].columns.clone(),
                            options,
                            location(item),
                        ));
                    } else {
                        self.note(
                            "SG_WILDCARD_UNKNOWN",
                            format!("cannot uniquely expand {qualifier}.*"),
                            location(item),
                        );
                    }
                }
                _ => self.note(
                    "SG_WILDCARD_EXPRESSION",
                    "expression wildcards are not supported".into(),
                    location(item),
                ),
            }
        }
        for predicate in [&select.selection, &select.prewhere].into_iter().flatten() {
            self.visit(predicate, &scope, ctes, "predicate", &[], &named_windows);
        }
        if let Some(having) = &select.having {
            let aliases = if matches!(self.catalog.dialect, "mysql" | "mariadb") {
                columns.as_slice()
            } else {
                &[]
            };
            self.visit(having, &scope, ctes, "predicate", aliases, &named_windows);
        }
        if let Some(qualify) = &select.qualify {
            self.visit(qualify, &scope, ctes, "predicate", &columns, &named_windows);
        }
        if let GroupByExpr::Expressions(exprs, _) = &select.group_by {
            for expr in exprs {
                self.visit(expr, &scope, ctes, "grouping", &columns, &named_windows);
            }
        }
        // PostgreSQL DISTINCT ON의 bare identifier도 ORDER BY와 같은 출력
        // alias 우선 규칙을 따른다. 입력 relation을 먼저 보면 orders.id를
        // 잘못 읽어 amount AS id의 의미가 오염된다.
        self.visit(
            &select.distinct,
            &scope,
            ctes,
            "ordering",
            &columns,
            &named_windows,
        );
        self.visit(
            &select.cluster_by,
            &scope,
            ctes,
            "ordering",
            &[],
            &named_windows,
        );
        self.visit(
            &select.distribute_by,
            &scope,
            ctes,
            "ordering",
            &[],
            &named_windows,
        );
        self.visit(
            &select.sort_by,
            &scope,
            ctes,
            "ordering",
            &[],
            &named_windows,
        );
        if select.connect_by.is_some()
            || !select.lateral_views.is_empty()
            || select.exclude.is_some()
            || select.value_table_mode.is_some()
        {
            self.note(
                "SG_SELECT_MODIFIER",
                "SELECT modifiers are not fully interpreted".into(),
                location(select),
            );
        }
        let unknown = unexpanded || scope.relations.iter().any(|r| r.unknown);
        (
            Relation {
                columns,
                unknown,
                ..Relation::default()
            },
            scope,
        )
    }

    fn named_windows(&mut self, select: &Select) -> NamedWindows {
        let mut windows = NamedWindows::new();
        for definition in &select.named_window {
            let key = name(self.catalog.dialect, &definition.0);
            if windows.insert(key.clone(), definition.1.clone()).is_some() {
                self.note(
                    "SG_WINDOW_DUPLICATE",
                    format!("named window '{key}' is defined more than once"),
                    location(definition),
                );
            }
        }
        windows
    }

    fn analyze_named_windows(&mut self, windows: &NamedWindows, scope: &Rc<Scope>, ctes: &Ctes) {
        for (key, expression) in windows {
            let mut stack = vec![key.clone()];
            self.named_window_expression_sources(expression, windows, scope, ctes, &mut stack);
        }
    }

    fn named_window_expression_sources(
        &mut self,
        expression: &NamedWindowExpr,
        windows: &NamedWindows,
        scope: &Rc<Scope>,
        ctes: &Ctes,
        stack: &mut Vec<String>,
    ) -> Sources {
        match expression {
            NamedWindowExpr::NamedWindow(parent) => {
                self.named_window_sources(parent, windows, scope, ctes, stack)
            }
            NamedWindowExpr::WindowSpec(spec) => {
                let mut sources = Sources::new();
                if let Some(parent) = &spec.window_name {
                    sources.extend(self.named_window_sources(parent, windows, scope, ctes, stack));
                }
                sources.extend(self.visit_with_window_stack(
                    spec,
                    scope,
                    ctes,
                    "window",
                    &[],
                    (windows, stack),
                ));
                sources
            }
        }
    }

    fn named_window_sources(
        &mut self,
        reference: &Ident,
        windows: &NamedWindows,
        scope: &Rc<Scope>,
        ctes: &Ctes,
        stack: &mut Vec<String>,
    ) -> Sources {
        // 깊이만 제한하면 잘못된 정의가 부모 창을 여러 번 참조할 때 지수적으로
        // 재방문할 수 있다. 몸체 전체의 확장 횟수도 제한하고 불완전함을 남긴다.
        if self.window_expansions >= 4096 {
            if self.window_expansions == 4096 {
                self.note(
                    "SG_WINDOW_BUDGET",
                    "named window expansion exceeds the 4096-reference analysis limit".into(),
                    ident_location(reference),
                );
                self.window_expansions += 1;
            }
            return Sources::new();
        }
        self.window_expansions += 1;
        let key = name(self.catalog.dialect, reference);
        if stack.iter().any(|item| item == &key) {
            self.note(
                "SG_WINDOW_CYCLE",
                format!("named window inheritance cycle includes '{key}'"),
                ident_location(reference),
            );
            return Sources::new();
        }
        if stack.len() >= 64 {
            self.note(
                "SG_WINDOW_DEPTH",
                "named window inheritance exceeds the 64-window analysis limit".into(),
                ident_location(reference),
            );
            return Sources::new();
        }
        let Some(expression) = windows.get(&key) else {
            self.note(
                "SG_WINDOW_UNKNOWN",
                format!("named window '{key}' is not defined in this query"),
                ident_location(reference),
            );
            return Sources::new();
        };
        stack.push(key);
        let sources = self.named_window_expression_sources(expression, windows, scope, ctes, stack);
        stack.pop();
        sources
    }

    /// `*`가 복제할 컬럼을 예산에서 뺀다. 거짓이면 펼치지 않고 출력을 모르는 관계로 둔다.
    ///
    /// `SELECT *, *`를 겹치면 컬럼 수가 단계마다 두 배가 되므로 복제하기 전에 센다.
    fn charge_wildcard(&mut self, columns: usize) -> bool {
        self.charge(columns.saturating_mul(COLUMN_COPY_COST))
    }

    fn wildcard(
        &mut self,
        mut columns: Vec<Column>,
        options: &WildcardAdditionalOptions,
        source: Option<SourceLocation>,
    ) -> Vec<Column> {
        if options.to_string().trim().is_empty() {
            for column in &mut columns {
                column.location = source.clone();
                for id in &column.sources {
                    self.read(id.clone(), "projection", source.clone());
                }
            }
            return columns;
        }
        self.note(
            "SG_WILDCARD_MODIFIER",
            "wildcard EXCEPT/REPLACE/RENAME modifiers are not yet resolved; output lineage omitted"
                .into(),
            source,
        );
        Vec::new()
    }

    fn join(&mut self, twj: &TableWithJoins, scope: &mut Scope, ctes: &Ctes) {
        let mut group = Scope {
            outer: scope.outer.clone(),
            ..Scope::default()
        };
        // LATERAL과 ON이 보는 스코프는 앞선 관계 전체다. JOIN마다 새로 복제하지 않고 하나를 늘려 간다.
        let outer = scope.outer.clone();
        let (relations, columns) = (scope.relations.len(), scope.columns.len());
        let mut visible = Rc::new(std::mem::take(scope));
        self.add_factor(&twj.relation, &mut group, ctes, visible.clone());
        if !twj.joins.is_empty() {
            for relation in &group.relations {
                Rc::make_mut(&mut visible).add(relation.clone());
            }
        }
        for join in &twj.joins {
            let mut right = Scope {
                outer: outer.clone(),
                ..Scope::default()
            };
            self.add_factor(&join.relation, &mut right, ctes, visible.clone());
            for relation in &right.relations {
                Rc::make_mut(&mut visible).add(relation.clone());
            }
            let constraint = match &join.join_operator {
                JoinOperator::Join(c)
                | JoinOperator::Inner(c)
                | JoinOperator::Left(c)
                | JoinOperator::Right(c)
                | JoinOperator::LeftOuter(c)
                | JoinOperator::RightOuter(c)
                | JoinOperator::FullOuter(c)
                | JoinOperator::Semi(c)
                | JoinOperator::LeftSemi(c)
                | JoinOperator::RightSemi(c)
                | JoinOperator::Anti(c)
                | JoinOperator::LeftAnti(c)
                | JoinOperator::RightAnti(c)
                | JoinOperator::StraightJoin(c)
                | JoinOperator::AsOf { constraint: c, .. } => Some(c),
                _ => None,
            };
            let keys = match constraint {
                Some(JoinConstraint::Using(names)) => names
                    .iter()
                    .map(|n| self.column_parts(n).join("."))
                    .collect(),
                Some(JoinConstraint::Natural)
                    if self.charge(group.columns.len().saturating_mul(right.columns.len())) =>
                {
                    group
                        .columns
                        .iter()
                        .filter(|l| right.columns.iter().any(|r| r.name == l.name))
                        .map(|c| c.name.clone())
                        .collect()
                }
                _ => Vec::new(),
            };
            let preservation = Self::using_preservation(&join.join_operator);
            let width = group.columns.len() + right.columns.len();
            if keys.is_empty() || !self.charge(width.saturating_mul(2 * keys.len())) {
                group.columns.extend(right.columns);
                group.relations.extend(right.relations);
            } else {
                self.using(&mut group, right, &keys, preservation);
            }
            if let Some(JoinConstraint::On(expr)) = constraint {
                self.visit(expr, &visible, ctes, "join", &[], &BTreeMap::new());
            }
            if let JoinOperator::AsOf {
                match_condition, ..
            } = &join.join_operator
            {
                self.visit(
                    match_condition,
                    &visible,
                    ctes,
                    "join",
                    &[],
                    &BTreeMap::new(),
                );
            }
            if matches!(
                join.join_operator,
                JoinOperator::Semi(_)
                    | JoinOperator::LeftSemi(_)
                    | JoinOperator::RightSemi(_)
                    | JoinOperator::Anti(_)
                    | JoinOperator::LeftAnti(_)
                    | JoinOperator::RightAnti(_)
                    | JoinOperator::CrossApply
                    | JoinOperator::OuterApply
            ) {
                self.note(
                    "SG_JOIN_PROJECTION",
                    "SEMI/ANTI/APPLY output scope is not fully interpreted; output lineage omitted"
                        .into(),
                    None,
                );
            }
        }
        *scope = Rc::unwrap_or_clone(visible);
        scope.relations.truncate(relations);
        scope.columns.truncate(columns);
        scope.columns.extend(group.columns);
        scope.relations.extend(group.relations);
    }

    fn add_factor(
        &mut self,
        factor: &TableFactor,
        group: &mut Scope,
        ctes: &Ctes,
        visible: Rc<Scope>,
    ) {
        if let TableFactor::NestedJoin {
            table_with_joins,
            alias: None,
        } = factor
        {
            self.join(table_with_joins, group, ctes);
        } else {
            group.add(self.factor(factor, ctes, visible));
        }
    }

    fn using(
        &mut self,
        scope: &mut Scope,
        right: Scope,
        keys: &[String],
        preservation: UsingPreservation,
    ) {
        let mut merged = Vec::new();
        for key in keys {
            let left: Vec<_> = scope.columns.iter().filter(|c| &c.name == key).collect();
            let rhs: Vec<_> = right.columns.iter().filter(|c| &c.name == key).collect();
            if left.len() == 1 && rhs.len() == 1 {
                let col = match preservation {
                    UsingPreservation::Left => left[0].clone(),
                    UsingPreservation::Right => rhs[0].clone(),
                    UsingPreservation::Inner | UsingPreservation::Full => {
                        let mut col = left[0].clone();
                        col.sources.extend(rhs[0].sources.clone());
                        col.unknown |= rhs[0].unknown;
                        col
                    }
                };
                let mut reads = left[0].sources.clone();
                reads.extend(rhs[0].sources.clone());
                for id in &reads {
                    self.read(id.clone(), "join", None);
                }
                merged.push(col);
            } else {
                self.note(
                    "SG_USING_AMBIGUOUS",
                    format!("JOIN USING column '{key}' is missing or ambiguous"),
                    None,
                );
            }
        }
        if self.catalog.dialect == "sqlite" {
            for col in &mut scope.columns {
                if let Some(merged) = merged.iter().find(|m| m.name == col.name) {
                    *col = merged.clone();
                }
            }
        } else {
            let mut columns = merged;
            columns.extend(
                std::mem::take(&mut scope.columns)
                    .into_iter()
                    .filter(|c| !keys.contains(&c.name)),
            );
            scope.columns = columns;
        }
        scope.columns.extend(
            right
                .columns
                .iter()
                .filter(|c| !keys.contains(&c.name))
                .cloned(),
        );
        scope.relations.extend(right.relations);
    }

    fn using_preservation(join: &JoinOperator) -> UsingPreservation {
        match join {
            JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => UsingPreservation::Left,
            JoinOperator::Right(_) | JoinOperator::RightOuter(_) => UsingPreservation::Right,
            JoinOperator::FullOuter(_) => UsingPreservation::Full,
            _ => UsingPreservation::Inner,
        }
    }

    fn parts(&self, object: &ObjectName) -> Vec<String> {
        object
            .0
            .iter()
            .filter_map(|p| p.as_ident())
            .map(|id| name(self.catalog.dialect, id))
            .collect()
    }

    fn column_parts(&self, object: &ObjectName) -> Vec<String> {
        let mut parts = self.parts(object);
        if let Some(column) = parts.last_mut() {
            *column = column_key(self.catalog.dialect, column);
        }
        parts
    }

    fn factor(&mut self, factor: &TableFactor, ctes: &Ctes, scope: Rc<Scope>) -> Relation {
        match factor {
            TableFactor::Table {
                name: table,
                alias,
                args,
                sample,
                ..
            } if args.is_none()
                || super::table_function(
                    factor,
                    matches!(self.catalog.dialect, "sqlserver" | "mssql"),
                )
                .is_none() =>
            {
                // 표본 크기도 식이다(`TABLESAMPLE BERNOULLI (s.f(1))`). 읽지 않으면 부르는 함수가 빠진다.
                self.visit(sample, &scope, ctes, "limit", &[], &BTreeMap::new());
                let parts = self.parts(table);
                let cte = match parts.as_slice() {
                    [name] => ctes.get(&self.catalog.cte_key(name)),
                    _ => None,
                };
                let mut result = if let Some(cte) = cte {
                    // 앞 CTE를 두 번 읽는 CTE를 이으면 `*`의 컬럼 수가 두 배씩 는다.
                    if self.charge(cte.columns.len().saturating_mul(COLUMN_COPY_COST)) {
                        cte.clone()
                    } else {
                        Relation {
                            unknown: true,
                            ..Relation::default()
                        }
                    }
                } else if self.local_relations.contains_key(&parts) {
                    self.local_relations[&parts].clone()
                } else {
                    self.table(&parts, location(factor))
                };
                if let Some(alias) = alias {
                    self.alias(&mut result, alias);
                } else {
                    result.aliases = vec![parts.clone()];
                    if let Some(last) = parts.last() {
                        result.aliases.push(vec![last.clone()]);
                    }
                }
                result
            }
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
            } => {
                let outer = if *lateral {
                    Some(scope)
                } else {
                    scope.outer.clone()
                };
                let mut result = self.query(subquery, ctes, outer);
                if let Some(alias) = alias {
                    self.alias(&mut result, alias);
                }
                result
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                let mut nested = Scope {
                    outer: scope.outer.clone(),
                    ..Scope::default()
                };
                self.join(table_with_joins, &mut nested, ctes);
                let mut result = Relation {
                    columns: nested.columns,
                    unknown: nested.relations.iter().any(|r| r.unknown),
                    aliases: nested
                        .relations
                        .into_iter()
                        .flat_map(|r| r.aliases)
                        .collect(),
                };
                // 별칭 없는 괄호 JOIN은 factor 하나로 압축하면 a.x와 b.x가
                // 섞인다. join 호출부에서 별도 경로로 펼친다.
                if let Some(alias) = alias {
                    self.alias(&mut result, alias);
                }
                result
            }
            _ => {
                let mssql = matches!(self.catalog.dialect, "sqlserver" | "mssql");
                if let Some((function, arguments)) = super::table_function(factor, mssql) {
                    self.call(function, arguments, location(factor));
                }
                self.table_function_arguments(factor, ctes, &scope);
                self.note("SG_RELATION_UNSUPPORTED","table function, pivot, or other relation form is not supported for column resolution".into(),location(factor));
                Relation {
                    unknown: true,
                    ..Relation::default()
                }
            }
        }
    }

    /// FROM 절 함수의 인자 식이 부르는 함수와 읽는 컬럼·하위 질의를 모은다.
    ///
    /// 함수가 돌려주는 컬럼은 해석하지 않아도, 인자의 호출은 확실한 의존이다(`generate_series(1, s.f(1))`).
    fn table_function_arguments(&mut self, factor: &TableFactor, ctes: &Ctes, scope: &Rc<Scope>) {
        let windows = BTreeMap::new();
        match factor {
            TableFactor::Table {
                args: Some(arguments),
                sample,
                ..
            } => {
                self.visit(&arguments.args, scope, ctes, "relation", &[], &windows);
                self.visit(sample, scope, ctes, "limit", &[], &windows);
            }
            TableFactor::Function { args, .. } => {
                self.visit(args, scope, ctes, "relation", &[], &windows);
            }
            TableFactor::TableFunction { expr, .. }
            | TableFactor::JsonTable {
                json_expr: expr, ..
            }
            | TableFactor::OpenJsonTable {
                json_expr: expr, ..
            } => {
                self.visit(expr, scope, ctes, "relation", &[], &windows);
            }
            TableFactor::UNNEST { array_exprs, .. } => {
                self.visit(array_exprs, scope, ctes, "relation", &[], &windows);
            }
            _ => {}
        }
    }

    fn table(&mut self, parts: &[String], source: Option<SourceLocation>) -> Relation {
        let default_schema = match (parts, self.search_path) {
            ([table], Some(path)) => {
                let schema = path.relation_schema(table, |schema| {
                    let itself = schema == self.schema && self.own_name == Some(table.as_str());
                    !itself && self.catalog.holds_relation(schema, table)
                });
                let Some(schema) = schema else {
                    self.note(
                        "SG_RELATION_UNRESOLVED",
                        format!("relation '{table}' has no single target on the search_path"),
                        source,
                    );
                    return Relation {
                        unknown: true,
                        ..Relation::default()
                    };
                };
                schema
            }
            _ => self.schema,
        };
        let Some((schema, table)) = self.catalog.relation_key(parts, default_schema) else {
            self.note(
                "SG_CROSS_DATABASE",
                format!(
                    "relation '{}' needs a database/catalog namespace; no local target inferred",
                    parts.join(".")
                ),
                source,
            );
            return Relation {
                unknown: true,
                ..Relation::default()
            };
        };
        // 타입은 관계가 아니다. 같은 이름의 테이블을 모호하게 만들지 않는다.
        let mut matches = self
            .catalog
            .tables
            .get(&(schema.clone(), table.clone()))
            .into_iter()
            .flatten()
            .filter(|(_, object)| object.kind != "type")
            .copied()
            .collect::<Vec<_>>();
        // 시퀀스도 `SELECT last_value FROM q`로 읽지만, Db2처럼 이름 공간이 다른 서버에서 같은 이름의
        // 테이블이 있으면 FROM은 그 테이블을 가리킨다.
        if matches.iter().any(|(_, object)| object.kind != "sequence") {
            matches.retain(|(_, object)| object.kind != "sequence");
        }
        if matches.len() != 1 {
            let hint = if matches.is_empty() {
                super::case_only_hint(
                    self.graph,
                    self.catalog.dialect,
                    &VertexId::object(&schema, &table),
                    self.catalog.lookup(false),
                )
                .map(|hint| format!("; {hint}"))
                .unwrap_or_default()
            } else {
                String::new()
            };
            self.note(
                "SG_RELATION_UNRESOLVED",
                format!("relation '{schema}.{table}' is missing or ambiguous in the catalog{hint}"),
                source,
            );
            return Relation {
                unknown: true,
                ..Relation::default()
            };
        }
        let (actual_schema, object) = matches[0];
        let kind = match object.kind.as_str() {
            "view" => VertexKind::View,
            "materialized-view" => VertexKind::MaterializedView,
            "synonym" => VertexKind::Synonym,
            "sequence" => VertexKind::Sequence,
            _ => VertexKind::Table,
        };
        let Some(id) = super::resolve_object(
            self.graph,
            actual_schema,
            &object.name,
            kind,
            &object.kind,
            self.catalog.lookup(false),
        ) else {
            self.note(
                "SG_RELATION_UNRESOLVED",
                format!(
                    "catalog relation '{actual_schema}.{}' has no matching graph vertex",
                    object.name
                ),
                source,
            );
            return Relation {
                unknown: true,
                ..Relation::default()
            };
        };
        self.read(id, "relation", source);
        let mut columns: Vec<_> = object.columns.iter().collect();
        columns.sort_by_key(|c| c.ordinal);
        let columns = columns
            .into_iter()
            .map(|column| {
                let sources = super::resolve_member(
                    self.graph,
                    actual_schema,
                    &object.name,
                    &column.name,
                    VertexKind::Column,
                    "column",
                    self.catalog.lookup(false),
                )
                .into_iter()
                .collect::<Sources>();
                Column {
                    name: column_key(self.catalog.dialect, &column.name),
                    unknown: sources.is_empty(),
                    sources,
                    location: None,
                }
            })
            .collect();
        Relation {
            columns,
            unknown: columns_unknown(self.catalog.dialect, object),
            ..Relation::default()
        }
    }

    fn alias(&mut self, relation: &mut Relation, alias: &TableAlias) {
        relation.aliases = vec![vec![name(self.catalog.dialect, &alias.name)]];
        if alias.columns.len() > relation.columns.len() {
            relation.unknown = true;
            self.note(
                "SG_ALIAS_WIDTH",
                "column aliases exceed the known output width".into(),
                None,
            );
        }
        for (column, alias) in relation.columns.iter_mut().zip(&alias.columns) {
            column.name = column_name(self.catalog.dialect, &alias.name);
        }
    }

    fn resolve(
        &mut self,
        ids: &[Ident],
        scope: &Scope,
        source: Option<SourceLocation>,
        aliases: &[Column],
    ) -> Sources {
        let parts: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                if index + 1 == ids.len() {
                    column_name(self.catalog.dialect, id)
                } else {
                    name(self.catalog.dialect, id)
                }
            })
            .collect();
        if parts.len() == 2 {
            let pseudo = procedural_symbol_key(&parts[0]);
            if let Some(relation) = self.pseudo_relations.get(&pseudo) {
                let matches: Vec<_> = relation
                    .columns
                    .iter()
                    .filter(|column| column.name == parts[1])
                    .collect();
                return match matches.as_slice() {
                    [column] if !column.unknown => column.sources.clone(),
                    _ => {
                        self.note(
                            "SG_COLUMN_UNRESOLVED",
                            format!(
                                "transition column '{}.{}' is missing or ambiguous",
                                parts[0], parts[1]
                            ),
                            source,
                        );
                        Sources::new()
                    }
                };
            }
        }
        let Some(column) = parts.last() else {
            return Sources::new();
        };
        let qualifier = &parts[..parts.len() - 1];
        let mut current = Some(scope);
        while let Some(scope) = current {
            let visible = if qualifier.is_empty() {
                scope.columns.len()
            } else {
                scope.relations.len()
            };
            if !self.charge(visible) {
                return Sources::new();
            }
            let named: Vec<&Relation> = if qualifier.is_empty() {
                Vec::new()
            } else {
                scope
                    .relations
                    .iter()
                    .filter(|r| r.aliases.iter().any(|a| a == qualifier))
                    .collect()
            };
            // 한정한 이름은 고른 관계의 컬럼과도 하나씩 견준다.
            if !self.charge(named.iter().map(|r| r.columns.len()).sum()) {
                return Sources::new();
            }
            let candidates: Vec<_> = if qualifier.is_empty() {
                scope.columns.iter().filter(|c| &c.name == column).collect()
            } else {
                named
                    .iter()
                    .flat_map(|r| &r.columns)
                    .filter(|c| &c.name == column)
                    .collect()
            };
            let unknown = if qualifier.is_empty() {
                scope.relations.iter().any(|r| r.unknown)
            } else {
                named.iter().any(|r| r.unknown)
            };
            if candidates.len() == 1 && !unknown && !candidates[0].unknown {
                return candidates[0].sources.clone();
            }
            if !candidates.is_empty() || unknown {
                self.note(
                    "SG_COLUMN_AMBIGUOUS",
                    format!(
                        "column '{}' is ambiguous or has unresolved sources",
                        parts.join(".")
                    ),
                    source,
                );
                return Sources::new();
            }
            // 로컬 별칭이 존재하면 컬럼 누락을 외부 동명 별칭으로 덮지 않는다.
            if !named.is_empty() {
                break;
            }
            current = scope.outer.as_deref();
        }
        if qualifier.is_empty() {
            let matched: Vec<_> = aliases.iter().filter(|c| &c.name == column).collect();
            if matched.len() == 1 && !matched[0].unknown {
                return matched[0].sources.clone();
            }
        }
        if ids.len() == 1
            && ids[0].quote_style.is_none()
            && self
                .scalar_symbols
                .contains(&procedural_symbol_key(&ids[0].value))
        {
            return Sources::new();
        }
        self.note(
            "SG_COLUMN_UNRESOLVED",
            format!(
                "column '{}' cannot be resolved in its SQL scope",
                parts.join(".")
            ),
            source,
        );
        Sources::new()
    }

    fn visit<T: Visit>(
        &mut self,
        node: &T,
        scope: &Rc<Scope>,
        ctes: &Ctes,
        role: &str,
        aliases: &[Column],
        windows: &NamedWindows,
    ) -> Sources {
        self.visit_with_window_stack(node, scope, ctes, role, aliases, (windows, &mut Vec::new()))
    }

    fn visit_with_window_stack<T: Visit>(
        &mut self,
        node: &T,
        scope: &Rc<Scope>,
        ctes: &Ctes,
        role: &str,
        aliases: &[Column],
        window_context: (&NamedWindows, &mut Vec<String>),
    ) -> Sources {
        let (windows, window_stack) = window_context;
        let mut visitor = ExprVisitor {
            binder: self,
            scope: scope.clone(),
            ctes,
            role,
            aliases,
            windows,
            window_stack,
            queries: 0,
            expression_depth: 0,
            pseudo_access_roots: 0,
            skip_raise_action: false,
            sources: Sources::new(),
        };
        let _ = node.visit(&mut visitor);
        visitor.sources
    }
}

/// 절차형 DML의 컬럼 효과를 현재 graph의 실제 member 정점에만 투영한다.
///
/// 관계 수준 Reads/Writes는 기존 parser가 유지한다. 이 분석기는 그보다
/// 좁은 대상 컬럼 Writes, RHS/predicate Reads, 값의 DerivesFrom만 추가한다.
/// 해석할 수 없는 target shape·wildcard·control flow는 추측하지 않고
/// `partial` 진단으로 남긴다.
pub(crate) fn apply_dml_column_effects(
    graph: &mut Graph,
    catalog: &CatalogIndex<'_>,
    schema: &str,
    owner: &VertexId,
    statements: &[Statement],
    options: DmlApplyOptions<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    if statements.is_empty() {
        return false;
    }
    let mut analyzer = DmlAnalyzer {
        binder: Binder {
            catalog,
            graph: &*graph,
            schema,
            search_path: options.search_path,
            own_name: None,
            reads: BTreeMap::new(),
            calls: BTreeMap::new(),
            sequences: Vec::new(),
            diagnostics: Vec::new(),
            depth: 0,
            window_expansions: 0,
            comparisons: 0,
            exhausted: false,
            scalar_symbols: options.scalar_symbols.clone(),
            sqlite_trigger: catalog.dialect == "sqlite"
                && graph
                    .vertex(owner)
                    .is_some_and(|vertex| vertex.kind == VertexKind::Trigger),
            pseudo_relations: BTreeMap::new(),
            local_relations: BTreeMap::new(),
        },
        owner,
        diagnostics,
        partial: false,
        effects: Vec::new(),
        allow_local_temps: options.allow_local_temps,
        locations_trusted: options.locations_trusted,
        ctes: Ctes::new(),
    };
    if let Some((transition_table, transition_names)) = options.transition {
        // 소유 테이블 이름은 카탈로그 철자 그대로다. Binder 색인은 `catalog_key`로 접혀 있어
        // (SQLite `"Pedidos"` → `pedidos`) 같은 규칙으로 찾아야 NEW/OLD가 테이블에 닿는다.
        let dialect = analyzer.binder.catalog.dialect;
        let relation = analyzer
            .binder
            .table(&[catalog_key(dialect, transition_table)], None);
        for name in transition_names {
            analyzer
                .binder
                .pseudo_relations
                .insert(procedural_symbol_key(name), relation.clone());
            let normalized = match dialect {
                // SQLite 식별자는 ASCII 대소문자만 접는다(`catalog_key`와 같은 규칙).
                "sqlite" => name.to_ascii_lowercase(),
                _ => super::identifiers::Folding::for_dialect(dialect).fold(name),
            };
            analyzer
                .binder
                .local_relations
                .insert(vec![normalized], relation.clone());
        }
    }
    for statement in statements {
        analyzer.statement(statement);
    }
    analyzer.flush_reads();
    let effects = std::mem::take(&mut analyzer.effects);
    let binder_diagnostics = std::mem::take(&mut analyzer.binder.diagnostics);
    for mut diagnostic in binder_diagnostics {
        if !options.locations_trusted {
            diagnostic.location = None;
        }
        analyzer.note_diagnostic(diagnostic);
    }
    let partial = analyzer.partial;
    drop(analyzer);
    for effect in effects {
        graph.add_edge(Edge {
            from: effect.from.clone(),
            to: effect.to.clone(),
            kind: effect.kind,
            evidence: vec![Evidence {
                layer: EvidenceLayer::BodyParse,
                detail: effect.detail,
            }],
        });
        let key = (effect.from, effect.to, effect.kind);
        catalog.record_dml_origin(owner, key.clone());
        graph.add_origin(
            key,
            Origin {
                body_hash: options.body_hash.to_owned(),
                role: effect.role,
                location: effect.location,
            },
        );
    }
    partial
}

pub(crate) struct DmlApplyOptions<'a> {
    pub(crate) body_hash: &'a str,
    pub(crate) transition: Option<(&'a str, &'a [&'a str])>,
    pub(crate) allow_local_temps: bool,
    pub(crate) locations_trusted: bool,
    pub(crate) scalar_symbols: &'a BTreeSet<String>,
    /// routine 정의문이 선언한 한 부분 이름의 해석 순서.
    pub(crate) search_path: Option<&'a super::SearchPath>,
}

struct DmlEffect {
    from: VertexId,
    to: VertexId,
    kind: EdgeKind,
    detail: String,
    role: String,
    location: Option<SourceLocation>,
}

struct DmlAnalyzer<'a, 'd> {
    binder: Binder<'a, 'd>,
    owner: &'a VertexId,
    diagnostics: &'a mut Vec<Diagnostic>,
    partial: bool,
    effects: Vec<DmlEffect>,
    allow_local_temps: bool,
    locations_trusted: bool,
    /// 지금 분석하는 DML 앞의 `WITH`가 정의한 CTE다. 그 DML의 원천(SELECT·FROM·식)에서만
    /// 보이고, 문장이 끝나면 비운다. 앞에 WITH가 없는 DML에서는 비어 있다.
    ctes: Ctes<'static>,
}

impl DmlAnalyzer<'_, '_> {
    fn statement(&mut self, statement: &Statement) {
        match statement {
            Statement::Insert(insert) => self.insert(insert),
            Statement::Update {
                table,
                assignments,
                from,
                selection,
                ..
            } => self.update(table, assignments, from.as_ref(), selection.as_ref()),
            Statement::Merge {
                table,
                source,
                on,
                clauses,
                ..
            } => self.merge(table, source, on, clauses),
            Statement::CreateTable(create) => {
                if let Some(query) = &create.query {
                    self.ctas(create, query);
                } else if self.allow_local_temps {
                    self.shadow_catalog_table(&create.name);
                }
            }
            Statement::Query(query) => match super::query_dml_statement(query) {
                Some(dml) => self.with_statement(query, dml),
                None if super::query_select_into(query).is_some() => self.select_into(query),
                // 읽기만 하는 질의는 trigger의 `WHEN` 조건뿐이다. 출력은 아무 데도 쓰이지 않는다.
                None => {
                    self.binder.query(query, &Ctes::new(), None);
                }
            },
            Statement::Copy {
                source:
                    CopySource::Table {
                        table_name,
                        columns,
                    },
                to,
                ..
            } => self.copy_table(table_name, columns, *to),
            _ => {}
        }
    }

    /// 질의 없이 만든 임시 테이블이 같은 이름의 카탈로그 테이블을 가리게 한다.
    ///
    /// 컬럼 정의는 추적하지 않으므로 모르는 관계로 둔다. 카탈로그에 없는 이름은 그대로 두어 미해석
    /// 관계 진단을 바꾸지 않는다.
    fn shadow_catalog_table(&mut self, name: &ObjectName) {
        let parts = self.binder.parts(name);
        let collides = match parts.as_slice() {
            [table] => match self.binder.search_path {
                Some(path) => path
                    .collected()
                    .any(|schema| self.binder.catalog.holds_relation(schema, table)),
                None => self
                    .binder
                    .catalog
                    .holds_relation(self.binder.schema, table),
            },
            _ => false,
        };
        if collides {
            self.binder.local_relations.insert(
                parts,
                Relation {
                    unknown: true,
                    ..Relation::default()
                },
            );
        }
    }

    /// `WITH … INSERT|UPDATE|DELETE …`를 그 CTE가 보이는 상태로 분석한다.
    ///
    /// CTE 몸체가 읽는 컬럼은 DELETE에서도 사실이라 먼저 해석한다(DELETE 자체의 컬럼 효과는
    /// WITH가 없는 DELETE처럼 남기지 않는다).
    ///
    /// CTE는 DML의 원천에서만 보인다. 대상이 CTE 이름이면 `cte_target`이 방언과 대소문자
    /// 규칙으로 판정한다 — 실제 테이블이면 평범하게 분석하고, CTE이거나 증명되지 않았으면 대상
    /// 컬럼을 추측하지 않고 객체 단위 적용과 같은 진단으로 부분 분석을 표시한다.
    fn with_statement(&mut self, query: &Query, dml: &Statement) {
        let ctes = match &query.with {
            Some(with) => self.binder.bind_ctes(with, None, None),
            None => Ctes::new(),
        };
        let context = self.binder.catalog.cte_context();
        if let Some((target, candidate, outcome)) = self.dml_target_naming_cte(query, dml) {
            if let Some(message) = context.message(&target, &candidate, outcome) {
                // 객체 단위 적용이 같은 대상의 진단을 이미 남겼으면 다시 쌓지 않는다.
                self.partial = true;
                super::cte_target::push_diagnostic(self.diagnostics, &message);
                return;
            }
        }
        let previous = std::mem::replace(&mut self.ctes, ctes);
        self.statement(dml);
        self.ctes = previous;
    }

    /// UPDATE 대상을 찾을 때 보이는 CTE다.
    ///
    /// PostgreSQL·SQLite의 대상은 같은 이름의 CTE가 있어도 실제 테이블이라 CTE를 빼고 찾는다.
    /// 다른 방언은 `with_statement`가 CTE 이름 대상을 미리 걸렀으므로 문장의 CTE를 그대로 둔다
    /// (MySQL의 `UPDATE t JOIN cte …`처럼 대상 옆의 조인이 CTE를 읽는다).
    fn target_ctes(&self) -> Ctes<'static> {
        if dml_target_ignores_ctes(self.binder.catalog.dialect) {
            Ctes::new()
        } else {
            self.ctes.clone()
        }
    }

    /// INSERT·UPDATE 대상이 한정자 없이 그 문장의 CTE 이름의 후보(`cte_target::name_match`)이면
    /// 대상의 원래 철자와 그 후보, `cte_target` 판정을 돌려준다.
    ///
    /// SQL Server의 `UPDATE b … FROM big b`는 별칭이 가리키는 FROM 관계가 대상이므로 `update`와
    /// 같은 승격 규칙으로 대상을 고른다. CTE 이름은 객체 단위 수집과 같은 원래 철자로 비교한다.
    fn dml_target_naming_cte(
        &self,
        query: &Query,
        dml: &Statement,
    ) -> Option<(
        String,
        super::cte_target::Candidate,
        super::cte_target::Outcome,
    )> {
        let name = match dml {
            Statement::Insert(insert) => match &insert.table {
                TableObject::TableName(name) => name,
                TableObject::TableFunction(_) => return None,
            },
            Statement::Update { table, from, .. } => {
                let from_tables: &[TableWithJoins] = match from {
                    Some(UpdateTableFromKind::BeforeSet(tables))
                    | Some(UpdateTableFromKind::AfterSet(tables)) => tables,
                    None => &[],
                };
                match promoted_update_target(&table.relation, from_tables)
                    .unwrap_or(&table.relation)
                {
                    TableFactor::Table { name, .. } => name,
                    _ => return None,
                }
            }
            _ => return None,
        };
        let [part] = name.0.as_slice() else {
            return None;
        };
        let spelling = part.as_ident()?.value.clone();
        let names: Vec<String> = query
            .with
            .as_ref()?
            .cte_tables
            .iter()
            .map(|cte| cte.alias.name.value.clone())
            .collect();
        let (candidate, outcome) = self.binder.catalog.cte_context().judge(&spelling, &names)?;
        Some((spelling, candidate, outcome))
    }

    /// `COPY t [(cols)] TO|FROM …`의 컬럼 효과를 남긴다.
    ///
    /// 컬럼 목록은 SELECT·INSERT의 컬럼 목록과 같은 근거다 — TO는 그 컬럼을 읽고 FROM은
    /// 그 컬럼에 쓴다. 목록이 없으면 `SELECT *`처럼 카탈로그가 아는 컬럼 전체가 대상이다.
    /// FROM의 적재 값은 외부 데이터라 값 계보(DerivesFrom)는 만들지 않는다.
    fn copy_table(&mut self, name: &ObjectName, names: &[Ident], to: bool) {
        let relation = self.relation_from_name(name, None);
        let columns: Vec<VertexId> = if names.is_empty() {
            self.known_columns(&relation)
        } else {
            names
                .iter()
                .filter_map(|column| {
                    let target =
                        AssignmentTarget::ColumnName(ObjectName(vec![ObjectNamePart::Identifier(
                            column.clone(),
                        )]));
                    self.assignment_target(&relation, &target)
                })
                .collect()
        };
        for column in columns {
            if to {
                self.binder.read(column, "copy", None);
            } else {
                self.write_only(column);
            }
        }
    }

    fn relation_from_name(&mut self, name: &ObjectName, alias: Option<&Ident>) -> Relation {
        let parts = self.binder.parts(name);
        let mut relation = self
            .binder
            .local_relations
            .get(&parts)
            .cloned()
            .unwrap_or_else(|| self.binder.table(&parts, None));
        if let Some(alias) = alias {
            relation.aliases = vec![vec![name_for_dialect(self.binder.catalog.dialect, alias)]];
        } else if relation.aliases.is_empty() {
            relation.aliases = vec![parts.clone()];
            if let Some(last) = parts.last() {
                relation.aliases.push(vec![last.clone()]);
            }
        }
        relation
    }

    fn target_from_insert(&mut self, insert: &sqlparser::ast::Insert) -> Option<Relation> {
        let TableObject::TableName(name) = &insert.table else {
            self.note(
                "SG_DML_TARGET_SHAPE",
                "INSERT target is a table function or generated relation; target columns omitted",
            );
            return None;
        };
        Some(self.relation_from_name(name, insert.table_alias.as_ref()))
    }

    fn insert(&mut self, insert: &sqlparser::ast::Insert) {
        let Some(target) = self.target_from_insert(insert) else {
            return;
        };
        let local_target = match &insert.table {
            TableObject::TableName(name) => {
                let parts = self.binder.parts(name);
                self.binder
                    .local_relations
                    .contains_key(&parts)
                    .then_some(parts)
            }
            TableObject::TableFunction(_) => None,
        }
        .filter(|_| self.allow_local_temps);
        let inserted = self.insert_source(insert, &target, local_target.as_deref());
        if let Some(on) = &insert.on {
            self.upsert(insert, on, &target, local_target.as_deref(), inserted);
        }
    }

    /// INSERT의 원천을 해석하고 대상 컬럼 순서대로 넣는 값을 돌려준다.
    ///
    /// 원천이나 컬럼 목록을 모르면 모든 컬럼의 값을 모르는 것으로 둔다. 목록에 없는 컬럼은 기본값이라 출처가 없다.
    fn insert_source(
        &mut self,
        insert: &sqlparser::ast::Insert,
        target: &Relation,
        local_target: Option<&[String]>,
    ) -> Vec<Column> {
        let unknown = || inserted_row(self.binder.catalog.dialect, target, &insert.columns, None);
        let mut scope = Scope::default();
        scope.add(target.clone());
        let visible = Rc::new(scope.clone());
        if let Some(query) = &insert.source {
            let result = self.binder.query(query, &self.ctes, Some(visible));
            if result.unknown || result.columns.iter().any(|column| column.unknown) {
                self.note(
                    "SG_DML_SOURCE_SHAPE",
                    "INSERT SELECT source shape is unresolved; target lineage omitted",
                );
                return unknown();
            }
            let inserted = inserted_row(
                self.binder.catalog.dialect,
                target,
                &insert.columns,
                Some(&result.columns),
            );
            if let Some(local_target) = local_target {
                self.append_local_columns(local_target, &insert.columns, &result.columns);
                return inserted;
            }
            let target_columns = self.target_columns(target, &insert.columns, result.columns.len());
            let Some(target_columns) = target_columns else {
                return inserted;
            };
            for (target_column, output) in target_columns.into_iter().zip(result.columns) {
                self.value_effect(target_column, &output.sources, output.location);
            }
            return inserted;
        }
        if !insert.assignments.is_empty() {
            let scope = Rc::new(scope);
            let mut inserted = default_row(target);
            for assignment in &insert.assignments {
                let before = self.binder.diagnostics.len();
                let sources = self.binder.visit(
                    &assignment.value,
                    &scope,
                    &self.ctes,
                    "value",
                    &[],
                    &BTreeMap::new(),
                );
                let unknown = self.binder.unresolved_since(before);
                let Some(position) = self
                    .assignment_positions(target, &assignment.target)
                    .and_then(|positions| (positions.len() == 1).then_some(positions[0]))
                else {
                    continue;
                };
                inserted[position].sources = sources.clone();
                inserted[position].unknown = unknown;
                if let Some(local_target) = local_target {
                    self.merge_local_column(local_target, position, &sources, false);
                } else if let Some(target_column) = self.physical_column_at(target, position) {
                    self.value_effect(target_column, &sources, None);
                }
            }
            return inserted;
        }
        if insert.source.is_none() {
            self.note(
                "SG_DML_SOURCE_SHAPE",
                "INSERT has no explicit value source; generated/default target shape is omitted",
            );
        }
        unknown()
    }

    /// `ON CONFLICT DO UPDATE`·`ON DUPLICATE KEY UPDATE`의 대입을 UPDATE와 같은 규칙으로 해석한다.
    ///
    /// 넣으려던 행은 `EXCLUDED`(PostgreSQL·SQLite), `VALUES(컬럼)`이나 행 별칭(MySQL)으로 읽는다. 그 컬럼의 출처는
    /// INSERT 원천의 출처다.
    fn upsert(
        &mut self,
        insert: &sqlparser::ast::Insert,
        on: &OnInsert,
        target: &Relation,
        local_target: Option<&[String]>,
        inserted: Vec<Column>,
    ) {
        let dialect = self.binder.catalog.dialect;
        let mut scope = Scope::default();
        scope.add(target.clone());
        let row = |aliases: Vec<Vec<String>>, columns: Vec<Column>| Relation {
            aliases,
            columns,
            unknown: false,
        };
        // 넣으려던 행의 컬럼은 한정해서만 읽는다. `scope.columns`에 더하면 한정하지 않은 대상 컬럼이 모호해진다.
        match on {
            OnInsert::OnConflict(conflict) => {
                let OnConflictAction::DoUpdate(update) = &conflict.action else {
                    return;
                };
                let aliases = ["excluded", "EXCLUDED"]
                    .map(|spelling| vec![name(dialect, &Ident::new(spelling))]);
                scope.relations.push(row(aliases.to_vec(), inserted));
                let scope = Rc::new(scope);
                for assignment in &update.assignments {
                    self.update_assignment(target, local_target, assignment, &scope);
                }
                if let Some(selection) = &update.selection {
                    self.binder.visit(
                        selection,
                        &scope,
                        &self.ctes,
                        "predicate",
                        &[],
                        &BTreeMap::new(),
                    );
                }
            }
            OnInsert::DuplicateKeyUpdate(assignments) => {
                self.add_insert_select_sources(insert, &mut scope);
                if let Some(alias) = &insert.insert_alias {
                    let columns = match alias.col_aliases.as_deref() {
                        None | Some([]) => inserted.clone(),
                        Some(names) => {
                            let renamed =
                                renamed_row(dialect, target, &insert.columns, names, &inserted);
                            scope.columns.extend(renamed.iter().cloned());
                            renamed
                        }
                    };
                    let aliases = vec![self.binder.parts(&alias.row_alias)];
                    scope.relations.push(row(aliases, columns));
                }
                let values = vec![vec![name(dialect, &Ident::new(INSERTED_ROW))]];
                scope.relations.push(row(values, inserted));
                let scope = Rc::new(scope);
                for assignment in assignments {
                    let assignment = with_inserted_row_references(dialect, assignment);
                    self.update_assignment(target, local_target, &assignment, &scope);
                }
            }
            _ => self.note(
                "SG_DML_TARGET_SHAPE",
                "INSERT conflict action is not supported; its column effects are omitted",
            ),
        }
    }

    /// MySQL의 `INSERT … SELECT … ON DUPLICATE KEY UPDATE`는 SELECT의 FROM 관계도 읽는다.
    fn add_insert_select_sources(&mut self, insert: &sqlparser::ast::Insert, scope: &mut Scope) {
        let Some(query) = &insert.source else {
            return;
        };
        let SetExpr::Select(select) = query.body.as_ref() else {
            return;
        };
        let (before, exhausted) = (self.binder.diagnostics.len(), self.binder.exhausted);
        let bound;
        let ctes = match &query.with {
            Some(with) => {
                bound = self.binder.bind_ctes(with, Some(&self.ctes), None);
                &bound
            }
            None => &self.ctes,
        };
        for from in &select.from {
            self.binder.join(from, scope, ctes);
        }
        // 원천을 해석할 때 같은 진단을 이미 남겼다.
        if self.binder.exhausted == exhausted {
            self.binder.diagnostics.truncate(before);
        }
    }

    fn update(
        &mut self,
        table: &TableWithJoins,
        assignments: &[sqlparser::ast::Assignment],
        from: Option<&UpdateTableFromKind>,
        selection: Option<&Expr>,
    ) {
        let from_tables: &[TableWithJoins] = from
            .map(|from| match from {
                UpdateTableFromKind::BeforeSet(tables) | UpdateTableFromKind::AfterSet(tables) => {
                    tables.as_slice()
                }
            })
            .unwrap_or(&[]);
        let promoted = promoted_update_target(&table.relation, from_tables);
        let target_factor = promoted.cloned().unwrap_or_else(|| table.relation.clone());
        let mut scope = Scope::default();
        let target_table = TableWithJoins {
            relation: target_factor.clone(),
            joins: if promoted.is_none() {
                table.joins.clone()
            } else {
                Vec::new()
            },
        };
        let target_ctes = self.target_ctes();
        self.binder.join(&target_table, &mut scope, &target_ctes);
        let local_target = match &target_factor {
            TableFactor::Table { name, .. } => {
                let parts = self.binder.parts(name);
                self.binder
                    .local_relations
                    .contains_key(&parts)
                    .then_some(parts)
            }
            _ => None,
        }
        .filter(|_| self.allow_local_temps);
        if from.is_some() {
            for from_table in from_tables {
                if same_update_target(&target_factor, &from_table.relation)
                    && from_table.joins.is_empty()
                {
                    continue;
                }
                if same_update_target(&target_factor, &from_table.relation) {
                    self.add_update_sources(&from_table.joins, &mut scope);
                } else {
                    self.binder.join(from_table, &mut scope, &self.ctes);
                }
            }
        }
        let target = scope.relations.first().cloned();
        let scope = Rc::new(scope);
        for assignment in assignments {
            let Some(target) = target.as_ref() else {
                self.note(
                    "SG_DML_TARGET_SHAPE",
                    "UPDATE target relation is unresolved",
                );
                break;
            };
            self.update_assignment(target, local_target.as_deref(), assignment, &scope);
        }
        if let Some(selection) = selection {
            self.binder.visit(
                selection,
                &scope,
                &self.ctes,
                "predicate",
                &[],
                &BTreeMap::new(),
            );
        }
    }

    fn update_assignment(
        &mut self,
        target: &Relation,
        local_target: Option<&[String]>,
        assignment: &sqlparser::ast::Assignment,
        scope: &Rc<Scope>,
    ) {
        let Some(positions) = self.assignment_positions(target, &assignment.target) else {
            return;
        };
        let outputs = if positions.len() == 1 {
            let diagnostics_before = self.binder.diagnostics.len();
            let sources = self.binder.visit(
                &assignment.value,
                scope,
                &self.ctes,
                "value",
                &[],
                &BTreeMap::new(),
            );
            Some(vec![Column {
                sources,
                unknown: self.binder.unresolved_since(diagnostics_before),
                location: location(&assignment.value),
                ..Column::default()
            }])
        } else {
            self.tuple_assignment_outputs(&assignment.value, scope)
        };
        let Some(outputs) = outputs else {
            return;
        };
        if outputs.len() != positions.len() {
            self.note(
                "SG_DML_TARGET_SHAPE",
                format!(
                    "tuple assignment width differs (target {}, source {})",
                    positions.len(),
                    outputs.len()
                ),
            );
            return;
        }
        for (position, output) in positions.into_iter().zip(outputs) {
            if let Some(local_target) = local_target {
                self.merge_local_column(local_target, position, &output.sources, output.unknown);
            } else if let Some(target_column) = self.physical_column_at(target, position) {
                self.value_effect(target_column, &output.sources, output.location);
            } else {
                self.note(
                    "SG_DML_TARGET_SHAPE",
                    "assignment target is not a collected physical column",
                );
            }
        }
    }

    fn tuple_assignment_outputs(&mut self, value: &Expr, scope: &Rc<Scope>) -> Option<Vec<Column>> {
        match value {
            Expr::Subquery(query) => {
                let result = self.binder.query(query, &self.ctes, Some(scope.clone()));
                (!result.unknown).then_some(result.columns)
            }
            Expr::Tuple(expressions) => Some(
                expressions
                    .iter()
                    .map(|expression| {
                        let diagnostics_before = self.binder.diagnostics.len();
                        let sources = self.binder.visit(
                            expression,
                            scope,
                            &self.ctes,
                            "value",
                            &[],
                            &BTreeMap::new(),
                        );
                        Column {
                            sources,
                            unknown: self.binder.unresolved_since(diagnostics_before),
                            location: location(expression),
                            ..Column::default()
                        }
                    })
                    .collect(),
            ),
            _ => {
                self.note(
                    "SG_DML_SOURCE_SHAPE",
                    "tuple assignment source is not a positional query or tuple",
                );
                None
            }
        }
    }

    fn add_update_sources(&mut self, joins: &[sqlparser::ast::Join], scope: &mut Scope) {
        // `Binder::join`처럼 조인마다 복제하지 않고 스코프 하나를 늘려 간다.
        let mut visible = Rc::new(std::mem::take(scope));
        for join in joins {
            let right = self
                .binder
                .factor(&join.relation, &self.ctes, visible.clone());
            Rc::make_mut(&mut visible).add(right);
            match &join.join_operator {
                sqlparser::ast::JoinOperator::Join(constraint)
                | sqlparser::ast::JoinOperator::Inner(constraint)
                | sqlparser::ast::JoinOperator::Left(constraint)
                | sqlparser::ast::JoinOperator::Right(constraint)
                | sqlparser::ast::JoinOperator::LeftOuter(constraint)
                | sqlparser::ast::JoinOperator::RightOuter(constraint)
                | sqlparser::ast::JoinOperator::FullOuter(constraint)
                | sqlparser::ast::JoinOperator::StraightJoin(constraint) => {
                    self.visit_update_join_constraint(constraint, &visible)
                }
                _ => {}
            }
        }
        *scope = Rc::unwrap_or_clone(visible);
    }

    fn visit_update_join_constraint(
        &mut self,
        constraint: &sqlparser::ast::JoinConstraint,
        scope: &Rc<Scope>,
    ) {
        match constraint {
            sqlparser::ast::JoinConstraint::On(expression) => {
                self.binder
                    .visit(expression, scope, &self.ctes, "join", &[], &BTreeMap::new());
            }
            sqlparser::ast::JoinConstraint::Using(columns) => {
                for column in columns {
                    let ids: Vec<_> = column
                        .0
                        .iter()
                        .filter_map(|part| part.as_ident().cloned())
                        .collect();
                    let sources = self.binder.resolve(&ids, scope, None, &[]);
                    for source in sources {
                        self.binder.read(source, "join", None);
                    }
                }
            }
            sqlparser::ast::JoinConstraint::Natural => {
                for left in &scope.columns {
                    if scope.relations.iter().any(|relation| {
                        relation.columns.iter().any(|right| right.name == left.name)
                    }) {
                        for source in &left.sources {
                            self.binder.read(source.clone(), "join", None);
                        }
                    }
                }
            }
            sqlparser::ast::JoinConstraint::None => {}
        }
    }

    fn merge(
        &mut self,
        table: &TableFactor,
        source: &TableFactor,
        on: &Expr,
        clauses: &[sqlparser::ast::MergeClause],
    ) {
        let mut scope = Scope::default();
        let visible = Rc::new(scope.clone());
        self.binder
            .add_factor(table, &mut scope, &Ctes::new(), visible);
        let visible = Rc::new(scope.clone());
        self.binder
            .add_factor(source, &mut scope, &Ctes::new(), visible);
        let target = scope.relations.first().cloned();
        let scope = Rc::new(scope);
        self.binder
            .visit(on, &scope, &Ctes::new(), "predicate", &[], &BTreeMap::new());
        for clause in clauses {
            if let Some(predicate) = &clause.predicate {
                self.binder.visit(
                    predicate,
                    &scope,
                    &Ctes::new(),
                    "predicate",
                    &[],
                    &BTreeMap::new(),
                );
            }
            let Some(target) = target.as_ref() else {
                self.note("SG_DML_TARGET_SHAPE", "MERGE target relation is unresolved");
                continue;
            };
            match &clause.action {
                MergeAction::Update { assignments } => {
                    for assignment in assignments {
                        let Some(target_column) =
                            self.assignment_target(target, &assignment.target)
                        else {
                            continue;
                        };
                        let sources = self.binder.visit(
                            &assignment.value,
                            &scope,
                            &Ctes::new(),
                            "value",
                            &[],
                            &BTreeMap::new(),
                        );
                        self.value_effect(target_column, &sources, None);
                    }
                }
                MergeAction::Insert(insert) => match &insert.kind {
                    MergeInsertKind::Values(values) if values.rows.len() == 1 => {
                        let target_columns =
                            self.target_columns(target, &insert.columns, values.rows[0].len());
                        let Some(target_columns) = target_columns else {
                            continue;
                        };
                        for (target_column, value) in
                            target_columns.into_iter().zip(&values.rows[0])
                        {
                            let sources = self.binder.visit(
                                value,
                                &scope,
                                &Ctes::new(),
                                "value",
                                &[],
                                &BTreeMap::new(),
                            );
                            self.value_effect(target_column, &sources, None);
                        }
                    }
                    MergeInsertKind::Values(_) => self.note(
                        "SG_DML_SOURCE_SHAPE",
                        "MERGE INSERT with multiple VALUES rows is not mapped",
                    ),
                    MergeInsertKind::Row => self.note(
                        "SG_DML_TARGET_SHAPE",
                        "MERGE INSERT ROW has an implicit target shape; lineage omitted",
                    ),
                },
                MergeAction::Delete => {}
            }
        }
    }

    fn ctas(&mut self, create: &sqlparser::ast::CreateTable, query: &Query) {
        let result = self.binder.query(query, &Ctes::new(), None);
        if result.unknown || result.columns.iter().any(|column| column.unknown) {
            self.note(
                "SG_DML_SOURCE_SHAPE",
                "CTAS source shape is unresolved; target lineage omitted",
            );
            return;
        }
        let parts = self.binder.parts(&create.name);
        let mut local = result.clone();
        if !create.columns.is_empty() {
            if create.columns.len() != local.columns.len() {
                self.note(
                    "SG_DML_TARGET_SHAPE",
                    "CTAS column list width differs from projection",
                );
                return;
            }
            for (column, definition) in local.columns.iter_mut().zip(&create.columns) {
                column.name = column_name(self.binder.catalog.dialect, &definition.name);
            }
        }
        if create.temporary {
            if !self.allow_local_temps {
                self.note(
                    "SG_DML_TEMP_STATE",
                    "temporary relation crosses unknown control flow or state change; lineage omitted",
                );
                return;
            }
            self.binder.local_relations.insert(parts, local);
            return;
        }
        let target = self.relation_from_name(&create.name, None);
        if target.unknown || target.columns.iter().any(|column| column.unknown) {
            self.binder.local_relations.insert(parts, local);
            self.note(
                "SG_DML_TARGET_SHAPE",
                "CTAS target is not a collected relation; target lineage omitted",
            );
            return;
        }
        let target_names: Vec<_> = create
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect();
        let target_columns = if target_names.is_empty() {
            self.positional_target_columns(&target, result.columns.len())
        } else {
            self.target_columns(&target, &target_names, result.columns.len())
        };
        let Some(target_columns) = target_columns else {
            return;
        };
        for (target_column, output) in target_columns.into_iter().zip(result.columns) {
            self.value_effect(target_column, &output.sources, output.location);
        }
    }

    fn select_into(&mut self, query: &Query) {
        let Some(into) = super::query_select_into(query) else {
            return;
        };
        let result = self.binder.query(query, &Ctes::new(), None);
        if result.unknown || result.columns.iter().any(|column| column.unknown) {
            self.note(
                "SG_DML_SOURCE_SHAPE",
                "SELECT INTO source shape is unresolved; target lineage omitted",
            );
            return;
        }
        let parts = self.binder.parts(&into.name);
        // `#`은 SQL Server에서만 임시 테이블을 뜻한다. PostgreSQL의 `"#t"`는 실제 테이블이다.
        let mssql = matches!(self.binder.catalog.dialect, "sqlserver" | "mssql");
        let local =
            into.temporary || (mssql && parts.last().is_some_and(|key| key.starts_with('#')));
        if local {
            if !self.allow_local_temps {
                self.note(
                    "SG_DML_TEMP_STATE",
                    "temporary SELECT INTO crosses an unknown state change; lineage omitted",
                );
                return;
            }
            self.binder.local_relations.insert(parts, result);
            return;
        }
        let target = self.relation_from_name(&into.name, None);
        let Some(target_columns) = self.positional_target_columns(&target, result.columns.len())
        else {
            return;
        };
        for (target_column, output) in target_columns.into_iter().zip(result.columns) {
            self.value_effect(target_column, &output.sources, output.location);
        }
    }

    fn append_local_columns(&mut self, key: &[String], names: &[Ident], outputs: &[Column]) {
        let Some(mut local) = self.binder.local_relations.get(key).cloned() else {
            self.note(
                "SG_DML_TEMP_STATE",
                "temporary INSERT target is not in local state",
            );
            return;
        };
        if !names.is_empty() && names.len() != outputs.len() {
            self.note(
                "SG_DML_TARGET_SHAPE",
                format!(
                    "temporary target column width differs (target {}, source {})",
                    names.len(),
                    outputs.len()
                ),
            );
            return;
        }
        let positions: Vec<usize> = if names.is_empty() {
            (0..local.columns.len()).collect()
        } else {
            let mut positions = Vec::with_capacity(names.len());
            for name in names {
                let wanted = column_name(self.binder.catalog.dialect, name);
                let Some(position) = local
                    .columns
                    .iter()
                    .position(|column| column.name == wanted)
                else {
                    self.note(
                        "SG_DML_TARGET_SHAPE",
                        format!("temporary target column '{}' is missing", name),
                    );
                    return;
                };
                positions.push(position);
            }
            positions
        };
        if positions.len() != outputs.len() {
            self.note(
                "SG_DML_TARGET_SHAPE",
                "temporary target column shape is ambiguous or width differs",
            );
            return;
        }
        for (position, output) in positions.into_iter().zip(outputs) {
            local.columns[position]
                .sources
                .extend(output.sources.clone());
            local.columns[position].unknown |= output.unknown;
        }
        self.binder.local_relations.insert(key.to_vec(), local);
    }

    fn merge_local_column(
        &mut self,
        key: &[String],
        position: usize,
        sources: &Sources,
        unknown: bool,
    ) {
        let Some(mut local) = self.binder.local_relations.get(key).cloned() else {
            self.note(
                "SG_DML_TEMP_STATE",
                "temporary UPDATE target is not in local state",
            );
            return;
        };
        let Some(column) = local.columns.get_mut(position) else {
            self.note(
                "SG_DML_TARGET_SHAPE",
                "temporary target column is no longer addressable",
            );
            return;
        };
        column.sources.extend(sources.clone());
        column.unknown |= unknown;
        self.binder.local_relations.insert(key.to_vec(), local);
    }

    fn target_columns(
        &mut self,
        target: &Relation,
        names: &[Ident],
        width: usize,
    ) -> Option<Vec<VertexId>> {
        if names.is_empty() {
            self.note(
                "SG_DML_TARGET_SHAPE",
                "INSERT target columns are implicit; insertable catalog shape is unknown",
            );
            return None;
        }
        if names.len() != width {
            self.note(
                "SG_DML_TARGET_SHAPE",
                format!(
                    "target column shape is ambiguous or width differs (target {}, source {})",
                    names.len(),
                    width
                ),
            );
            return None;
        }
        let mut columns = Vec::with_capacity(names.len());
        for name in names {
            let assignment_target =
                AssignmentTarget::ColumnName(ObjectName(vec![ObjectNamePart::Identifier(
                    name.clone(),
                )]));
            columns.push(self.assignment_target(target, &assignment_target)?);
        }
        Some(columns)
    }

    fn positional_target_columns(
        &mut self,
        target: &Relation,
        width: usize,
    ) -> Option<Vec<VertexId>> {
        let columns = self.known_columns(target);
        if columns.len() != width {
            self.note(
                "SG_DML_TARGET_SHAPE",
                format!(
                    "target column shape is ambiguous or width differs (target {}, source {})",
                    columns.len(),
                    width
                ),
            );
            return None;
        }
        Some(columns)
    }

    fn known_columns(&self, relation: &Relation) -> Vec<VertexId> {
        relation
            .columns
            .iter()
            .filter(|column| !column.unknown && column.sources.len() == 1)
            .filter_map(|column| column.sources.iter().next().cloned())
            .collect()
    }

    fn assignment_target(
        &mut self,
        relation: &Relation,
        target: &AssignmentTarget,
    ) -> Option<VertexId> {
        let positions = self.assignment_positions(relation, target)?;
        if positions.len() != 1 {
            self.note(
                "SG_DML_TARGET_SHAPE",
                "tuple target requires positional assignment",
            );
            return None;
        }
        self.physical_column_at(relation, positions[0])
    }

    fn assignment_positions(
        &mut self,
        relation: &Relation,
        target: &AssignmentTarget,
    ) -> Option<Vec<usize>> {
        let names: Vec<&ObjectName> = match target {
            AssignmentTarget::ColumnName(name) => vec![name],
            AssignmentTarget::Tuple(names) => names.iter().collect(),
        };
        let mut positions = Vec::with_capacity(names.len());
        for name in names {
            let parts = self.binder.column_parts(name);
            let Some(column_name) = parts.last() else {
                self.note("SG_DML_TARGET_SHAPE", "empty assignment target");
                return None;
            };
            if parts.len() > 1
                && !relation
                    .aliases
                    .iter()
                    .any(|alias| alias == &parts[..parts.len() - 1])
            {
                self.note(
                    "SG_DML_TARGET_SHAPE",
                    format!(
                        "assignment target qualifier '{}' is not the target relation",
                        name
                    ),
                );
                return None;
            }
            let matches: Vec<_> = relation
                .columns
                .iter()
                .enumerate()
                .filter(|(_, column)| &column.name == column_name)
                .map(|(position, _)| position)
                .collect();
            match matches.as_slice() {
                [position] => positions.push(*position),
                _ => {
                    self.note(
                        "SG_DML_TARGET_SHAPE",
                        format!(
                            "assignment target column '{}' is missing or ambiguous",
                            name
                        ),
                    );
                    return None;
                }
            }
        }
        Some(positions)
    }

    fn physical_column_at(&self, relation: &Relation, position: usize) -> Option<VertexId> {
        relation
            .columns
            .get(position)
            .filter(|column| !column.unknown && column.sources.len() == 1)
            .and_then(|column| column.sources.iter().next().cloned())
    }

    fn write_only(&mut self, target: VertexId) {
        self.edge(target, EdgeKind::Writes, "write", None);
    }

    fn value_effect(
        &mut self,
        target: VertexId,
        sources: &Sources,
        location: Option<SourceLocation>,
    ) {
        self.write_only(target.clone());
        for source in sources {
            if source == &target {
                self.note(
                    "SG_TEMPORAL_SELF_LINEAGE",
                    format!("{target} reads its previous value; self DerivesFrom edge omitted"),
                );
                continue;
            }
            self.edge_with_location(
                target.clone(),
                source.clone(),
                EdgeKind::DerivesFrom,
                "value",
                location.clone(),
            );
        }
    }

    fn flush_reads(&mut self) {
        let reads = std::mem::take(&mut self.binder.reads);
        for (source, origins) in reads {
            if self
                .binder
                .graph
                .vertex(&source)
                .is_some_and(|vertex| vertex.kind == VertexKind::Column)
            {
                for (role, location) in origins {
                    self.edge_with_location(
                        self.owner.clone(),
                        source.clone(),
                        EdgeKind::Reads,
                        &role,
                        location,
                    );
                }
            }
        }
    }

    fn edge(
        &mut self,
        target: VertexId,
        kind: EdgeKind,
        role: &str,
        location: Option<SourceLocation>,
    ) {
        self.edge_with_location(self.owner.clone(), target, kind, role, location);
    }

    fn edge_with_location(
        &mut self,
        from: VertexId,
        to: VertexId,
        kind: EdgeKind,
        role: &str,
        location: Option<SourceLocation>,
    ) {
        if self.binder.graph.vertex(&from).is_none() || self.binder.graph.vertex(&to).is_none() {
            self.note(
                "SG_DML_GHOST_VERTEX",
                format!("DML effect endpoint {from}->{to} is absent from the graph"),
            );
            return;
        }
        let detail = format!("{} {kind:?} {} ({role})", self.owner, to);
        self.effects.push(DmlEffect {
            from,
            to,
            kind,
            detail,
            role: Origin::dml_owner_role(self.owner, role),
            location: self.locations_trusted.then_some(location).flatten(),
        });
    }

    fn note(&mut self, code: &str, message: impl Into<String>) {
        self.partial = true;
        self.diagnostics.push(Diagnostic {
            code: code.into(),
            message: message.into(),
            location: None,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
    }

    fn note_diagnostic(&mut self, diagnostic: Diagnostic) {
        self.partial = true;
        self.diagnostics.push(diagnostic);
    }
}

/// MySQL `VALUES(컬럼)`을 넣으려던 행의 컬럼 읽기로 바꿔 쓸 때의 관계 이름이다. 예약어라 사용자 별칭과 겹치지 않는다.
const INSERTED_ROW: &str = "values";

/// 대상의 컬럼마다 기본값을 넣는 행이다.
fn default_row(target: &Relation) -> Vec<Column> {
    target
        .columns
        .iter()
        .map(|column| Column {
            name: column.name.clone(),
            ..Column::default()
        })
        .collect()
}

/// INSERT가 값을 넣는 대상 컬럼의 위치를 목록 순서대로 돌려준다. 목록이 없으면 대상의 모든 컬럼이다.
fn inserted_positions(dialect: &str, target: &Relation, names: &[Ident]) -> Option<Vec<usize>> {
    if target.unknown {
        return None;
    }
    if names.is_empty() {
        return Some((0..target.columns.len()).collect());
    }
    names
        .iter()
        .map(|ident| {
            let wanted = column_name(dialect, ident);
            target
                .columns
                .iter()
                .position(|column| column.name == wanted)
        })
        .collect()
}

/// INSERT가 넣는 행을 대상 컬럼 순서로 만든다. 값과 컬럼의 짝을 모르면 모든 컬럼을 모르는 값으로 둔다.
fn inserted_row(
    dialect: &str,
    target: &Relation,
    names: &[Ident],
    outputs: Option<&[Column]>,
) -> Vec<Column> {
    let mut row = default_row(target);
    let positions = inserted_positions(dialect, target, names);
    match (positions, outputs) {
        (Some(positions), Some(outputs)) if positions.len() == outputs.len() => {
            for (position, output) in positions.into_iter().zip(outputs) {
                row[position].sources = output.sources.clone();
                row[position].unknown = output.unknown;
            }
        }
        _ => row.iter_mut().for_each(|column| column.unknown = true),
    }
    row
}

/// MySQL 행 별칭의 컬럼 이름(`AS n(x, y)`)을 INSERT 컬럼 순서대로 붙인 행이다.
fn renamed_row(
    dialect: &str,
    target: &Relation,
    names: &[Ident],
    aliases: &[Ident],
    inserted: &[Column],
) -> Vec<Column> {
    let positions = inserted_positions(dialect, target, names)
        .filter(|positions| positions.len() == aliases.len());
    aliases
        .iter()
        .enumerate()
        .map(|(index, alias)| Column {
            name: column_name(dialect, alias),
            ..match &positions {
                Some(positions) => inserted[positions[index]].clone(),
                None => Column {
                    unknown: true,
                    ..Column::default()
                },
            }
        })
        .collect()
}

/// `VALUES(컬럼)`을 넣으려던 행의 컬럼 읽기로 바꾼 대입이다.
fn with_inserted_row_references(dialect: &str, assignment: &Assignment) -> Assignment {
    let mut assignment = assignment.clone();
    let _ = visit_expressions_mut(&mut assignment.value, |expr: &mut Expr| {
        if let Some(column) = inserted_column(dialect, expr) {
            let row = Ident::with_span(column.span, INSERTED_ROW);
            *expr = Expr::CompoundIdentifier(vec![row, column]);
        }
        ControlFlow::<()>::Continue(())
    });
    assignment
}

/// `VALUES(컬럼)`·MariaDB `VALUE(컬럼)`이 읽는 컬럼이다. 한정한 이름이면 마지막 부분이다.
fn inserted_column(dialect: &str, expr: &Expr) -> Option<Ident> {
    let Expr::Function(function) = expr else {
        return None;
    };
    let [ObjectNamePart::Identifier(name)] = function.name.0.as_slice() else {
        return None;
    };
    let FunctionArguments::List(list) = &function.args else {
        return None;
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))] = list.args.as_slice() else {
        return None;
    };
    let reads_row = name.value.eq_ignore_ascii_case("VALUES")
        || dialect == "mariadb" && name.value.eq_ignore_ascii_case("VALUE");
    if name.quote_style.is_some() || !reads_row {
        return None;
    }
    match argument {
        Expr::Identifier(column) => Some(column.clone()),
        Expr::CompoundIdentifier(parts) => parts.last().cloned(),
        _ => None,
    }
}

fn name_for_dialect(dialect: &str, ident: &Ident) -> String {
    super::identifiers::Folding::for_dialect(dialect).ident(ident)
}

fn same_update_target(left: &TableFactor, right: &TableFactor) -> bool {
    let (
        TableFactor::Table {
            name: left_name,
            alias: left_alias,
            args: left_args,
            ..
        },
        TableFactor::Table {
            name: right_name,
            alias: right_alias,
            args: right_args,
            ..
        },
    ) = (left, right)
    else {
        return false;
    };
    if left_args.is_some() || right_args.is_some() {
        return false;
    }
    left_name == right_name
        && left_alias.as_ref().map(|alias| &alias.name)
            == right_alias.as_ref().map(|alias| &alias.name)
}

/// SQL Server의 `UPDATE alias ... FROM physical alias`에서 별칭이 가리키는
/// 물리 관계가 하나뿐일 때만 대상 관계로 승격한다.
fn promoted_update_target<'a>(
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
        [factor] => Some(*factor),
        _ => None,
    }
}

struct ExprVisitor<'a, 'b, 'c, 'd> {
    binder: &'a mut Binder<'b, 'd>,
    scope: Rc<Scope>,
    ctes: &'c Ctes<'c>,
    role: &'c str,
    aliases: &'c [Column],
    windows: &'c NamedWindows,
    window_stack: &'c mut Vec<String>,
    queries: usize,
    expression_depth: usize,
    pseudo_access_roots: usize,
    skip_raise_action: bool,
    sources: Sources,
}

impl ExprVisitor<'_, '_, '_, '_> {
    /// `q.NEXTVAL`의 `q`가 FROM 별칭이고 그 관계에 이 이름의 컬럼이 있을 수 있는가.
    ///
    /// 컬럼을 다 알지 못하는 관계도 참이다. 컬럼 해석이 미해결 진단을 남겨, 시퀀스 사용이라고 확정하지 않는다.
    fn names_relation_column(&self, expr: &Expr) -> bool {
        let Expr::CompoundIdentifier(ids) = expr else {
            return false;
        };
        let Some((column, owner)) = ids.split_last() else {
            return false;
        };
        let dialect = self.binder.catalog.dialect;
        let owner: Vec<String> = owner.iter().map(|id| name(dialect, id)).collect();
        let column = column_name(dialect, column);
        let mut current = Some(self.scope.as_ref());
        while let Some(scope) = current {
            let mut named = scope
                .relations
                .iter()
                .filter(|relation| relation.aliases.contains(&owner))
                .peekable();
            if named.peek().is_some() {
                return named.any(|relation| {
                    relation.unknown || relation.columns.iter().any(|known| known.name == column)
                });
            }
            current = scope.outer.as_deref();
        }
        false
    }
}

impl Visitor for ExprVisitor<'_, '_, '_, '_> {
    type Break = ();
    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if self.queries == 0 {
            let result = self
                .binder
                .query(query, self.ctes, Some(self.scope.clone()));
            self.sources
                .extend(result.columns.into_iter().flat_map(|c| c.sources));
        }
        self.queries += 1;
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }
    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.queries != 0 {
            return ControlFlow::Continue(());
        }
        let root_expression = self.expression_depth == 0;
        self.expression_depth += 1;
        // raise_action은 수식자 없는 첫 Identifier 인자만 허용한다. 바로 다음
        // Expr인 이 키워드만 건너뛰며 이후 메시지 식은 정상적으로 방문한다.
        if std::mem::take(&mut self.skip_raise_action) {
            return ControlFlow::Continue(());
        }
        if let Some((pseudo, field)) = pseudo_field_access(expr) {
            self.pseudo_access_roots += 1;
            let ids = [Ident::new(pseudo), field.clone()];
            let sources = self.binder.resolve(&ids, &self.scope, location(expr), &[]);
            for id in &sources {
                self.binder.read(id.clone(), self.role, location(expr));
            }
            self.sources.extend(sources);
            return ControlFlow::Continue(());
        }
        // 시퀀스 식은 함수 호출도 컬럼 읽기도 아니다. routine·trigger에서는 객체 단위 수집이 간선을 남긴다.
        if let Some(used) = super::sequences::sequence_use(
            super::identifiers::Folding::for_dialect(self.binder.catalog.dialect),
            expr,
            self.binder.types_shadowed(),
        ) {
            if !self.names_relation_column(expr) {
                self.binder.sequences.push(used);
                // 같은 인자 수를 받는 사용자 `nextval`이 있으면 그 후보를 진단에 싣는다.
                if let (Expr::Function(function), false) =
                    (expr, super::sequences::is_rewritten(expr))
                {
                    self.binder.call(
                        &function.name,
                        super::call_arguments(function),
                        location(expr),
                    );
                }
                return ControlFlow::Continue(());
            }
        }
        if let Expr::Function(function) = expr {
            if self.binder.sqlite_trigger && super::sqlite::raise_action(function).is_some() {
                self.skip_raise_action = true;
            } else {
                self.binder.call(
                    &function.name,
                    super::call_arguments(function),
                    location(expr),
                );
            }
            if let Some(over) = &function.over {
                let sources = match over {
                    WindowType::NamedWindow(reference) => self.binder.named_window_sources(
                        reference,
                        self.windows,
                        &self.scope,
                        self.ctes,
                        self.window_stack,
                    ),
                    WindowType::WindowSpec(spec) => spec
                        .window_name
                        .as_ref()
                        .map(|reference| {
                            self.binder.named_window_sources(
                                reference,
                                self.windows,
                                &self.scope,
                                self.ctes,
                                self.window_stack,
                            )
                        })
                        .unwrap_or_default(),
                };
                for id in &sources {
                    self.binder.read(id.clone(), self.role, location(expr));
                }
                self.sources.extend(sources);
            }
        }
        let ids = match expr {
            Expr::Identifier(_) if self.pseudo_access_roots > 0 => return ControlFlow::Continue(()),
            Expr::Identifier(id) => std::slice::from_ref(id),
            Expr::CompoundIdentifier(ids) => ids.as_slice(),
            _ => return ControlFlow::Continue(()),
        };
        let aliases = if root_expression || self.role == "predicate" {
            self.aliases
        } else {
            &[]
        };
        let projected: Vec<_> = if root_expression && self.role == "ordering" && ids.len() == 1 {
            aliases
                .iter()
                .filter(|c| {
                    c.name == column_name(self.binder.catalog.dialect, &ids[0]) && !c.unknown
                })
                .collect()
        } else {
            Vec::new()
        };
        let sources = if projected.len() == 1 {
            projected[0].sources.clone()
        } else {
            self.binder
                .resolve(ids, &self.scope, location(expr), aliases)
        };
        for id in &sources {
            self.binder.read(id.clone(), self.role, location(expr));
        }
        self.sources.extend(sources);
        ControlFlow::Continue(())
    }
    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.queries == 0 {
            if pseudo_field_access(expr).is_some() {
                self.pseudo_access_roots -= 1;
            }
            self.expression_depth -= 1;
        }
        ControlFlow::Continue(())
    }
}

fn pseudo_field_access(expr: &Expr) -> Option<(&str, &Ident)> {
    let Expr::CompoundFieldAccess { root, access_chain } = expr else {
        return None;
    };
    let Expr::Value(value) = root.as_ref() else {
        return None;
    };
    let Value::Placeholder(pseudo) = &value.value else {
        return None;
    };
    let [AccessExpr::Dot(Expr::Identifier(field))] = access_chain.as_slice() else {
        return None;
    };
    let pseudo = pseudo.trim_start_matches(':');
    (pseudo.eq_ignore_ascii_case("new") || pseudo.eq_ignore_ascii_case("old"))
        .then_some((pseudo, field))
}

fn procedural_symbol_key(value: &str) -> String {
    value
        .trim()
        .trim_start_matches(['@', ':'])
        .to_ascii_lowercase()
}

/// 뷰의 읽기 의존성과 출력 값의 계보를 실제 reader 정점에만 연결한다.
pub(crate) fn enrich_view(
    graph: &mut Graph,
    catalog: &CatalogIndex<'_>,
    schema: &str,
    object: &ObjectDoc,
    owner: &VertexId,
    dialect: &dyn Dialect,
    search_path: Option<&super::SearchPath>,
) -> Vec<String> {
    let Some(body) = object.body.as_ref().filter(|s| !s.trim().is_empty()) else {
        graph.set_analysis(
            owner.clone(),
            ObjectAnalysis {
                source: None,
                state: AnalysisState::Unsupported,
                scope: "column-dependencies-and-lineage".into(),
                body_hash: None,
                diagnostics: vec![Diagnostic {
                    code: "SG_BODY_UNAVAILABLE".into(),
                    message: "view definition was not collected".into(),
                    location: None,
                    candidates: Vec::new(),
                    omitted_candidates: 0,
                }],
            },
        );
        return vec![format!(
            "view {owner}: definition unavailable; dependencies were not analyzed"
        )];
    };
    let hash = body_hash(body);
    let parsed = super::parse_limits::parse_sql_prefix(dialect, body);
    let mut binder = Binder {
        catalog,
        graph,
        schema,
        search_path,
        own_name: Some(&object.name),
        reads: BTreeMap::new(),
        calls: BTreeMap::new(),
        sequences: Vec::new(),
        diagnostics: Vec::new(),
        depth: 0,
        window_expansions: 0,
        comparisons: 0,
        exhausted: false,
        scalar_symbols: BTreeSet::new(),
        sqlite_trigger: false,
        pseudo_relations: BTreeMap::new(),
        local_relations: BTreeMap::new(),
    };
    let mut outputs = Vec::new();
    // 문장 뒤에 `;` 없이 온 `END`부터 읽지 못한 정의(`… from audit end where end.id = 1`)는 앞부분의
    // 간선을 남기되 뒤 절을 분석하지 않았다고 표시한다. 이전에는 그 뒤를 소리 없이 버리고 `complete`일
    // 수 있었고, `END`부터 다시 읽게 된 뒤로는 파싱 실패로 간선을 모두 잃었다.
    let parsed = parsed.map(|prefix| {
        if let Some(unparsed) = &prefix.unparsed {
            binder.note(
                "SG_BODY_PARTIAL",
                format!(
                    "SQL text from a bare END onward was not parsed; the clauses after it were not analyzed ({})",
                    unparsed.error
                ),
                None,
            );
        }
        prefix.statements
    });
    match parsed {
        Ok(statements) if statements.len() == 1 => {
            for statement in &statements {
                let query = match statement {
                    Statement::Query(q) | Statement::CreateView { query: q, .. } => q,
                    _ => {
                        binder.note(
                            "SG_VIEW_STATEMENT",
                            "view body is not a SELECT query".into(),
                            None,
                        );
                        continue;
                    }
                };
                outputs = binder.query(query, &Ctes::new(), None).columns;
            }
        }
        Ok(_) => binder.note(
            "SG_VIEW_STATEMENT",
            "a view definition must contain exactly one query".into(),
            None,
        ),
        Err(error) => binder.note(
            "SG_PARSE_ERROR",
            format!("view SQL parse failed: {error}"),
            None,
        ),
    }
    if dialect.is::<sqlparser::dialect::MySqlDialect>() {
        for message in super::mysql_text::normalize(body).limitations() {
            binder.note("SG_BODY_PARTIAL", message, None);
        }
    }
    let used_sequences = std::mem::take(&mut binder.sequences);
    let mut sequence_targets = BTreeSet::new();
    for used in used_sequences {
        match used {
            super::sequences::SequenceUse::Named(qualifier, name) => {
                let hit = |schema: &str| {
                    super::resolve_sequence(binder.graph, schema, &name, catalog.lookup(false))
                };
                let namespace = super::Namespace {
                    schema,
                    search_path,
                };
                let Some(owner_schema) = qualifier
                    .or_else(|| namespace.relation_schema(&name, |schema| hit(schema).is_some()))
                else {
                    // 둘 이상의 스키마가 담은 이름은 아래에서 후보와 함께 알린다.
                    continue;
                };
                match hit(&owner_schema) {
                    Some(id) => {
                        sequence_targets.insert(id);
                    }
                    None => binder.note(
                        "SG_SEQUENCE_UNRESOLVED",
                        format!("sequence '{owner_schema}.{name}' is missing from the catalog"),
                        None,
                    ),
                }
            }
            super::sequences::SequenceUse::Dynamic => binder.note(
                "SG_SEQUENCE_UNRESOLVED",
                "a sequence name is decided at run time".into(),
                None,
            ),
            super::sequences::SequenceUse::Session => {}
        }
    }
    if let Some(path) = search_path {
        let undecided = path.undecided(binder.graph, owner, catalog.lookup(false));
        binder.diagnostics.extend(undecided);
    }
    let diagnostics = binder.diagnostics;
    let reads = binder.reads;
    let calls = binder.calls;
    for target in sequence_targets {
        graph.add_edge(super::body_edge(
            owner,
            target.clone(),
            EdgeKind::UsesSequence,
        ));
        graph.add_origin(
            (owner.clone(), target, EdgeKind::UsesSequence),
            Origin {
                body_hash: hash.clone(),
                role: "sequence".into(),
                location: None,
            },
        );
    }
    for (to, locations) in calls {
        graph.add_edge(Edge {
            from: owner.clone(),
            to: to.clone(),
            kind: EdgeKind::Calls,
            evidence: vec![Evidence {
                layer: EvidenceLayer::BodyParse,
                detail: format!("view {owner} calls {to}"),
            }],
        });
        for location in locations {
            graph.add_origin(
                (owner.clone(), to.clone(), EdgeKind::Calls),
                Origin {
                    body_hash: hash.clone(),
                    role: "call".into(),
                    location,
                },
            );
        }
    }
    for (to, origins) in reads {
        graph.add_edge(Edge {
            from: owner.clone(),
            to: to.clone(),
            kind: EdgeKind::Reads,
            evidence: vec![Evidence {
                layer: EvidenceLayer::BodyParse,
                detail: format!("view {owner} reads {to}"),
            }],
        });
        for (role, location) in origins {
            graph.add_origin(
                (owner.clone(), to.clone(), EdgeKind::Reads),
                Origin {
                    body_hash: hash.clone(),
                    role,
                    location,
                },
            );
        }
    }
    let mut columns: Vec<_> = object.columns.iter().collect();
    columns.sort_by_key(|c| c.ordinal);
    let width_matches = columns.len() == outputs.len();
    let mut diagnostics = diagnostics;
    if !columns.is_empty() && !width_matches {
        diagnostics.push(Diagnostic {
            code: "SG_OUTPUT_WIDTH".into(),
            message: "catalog output width differs from parsed projection; output lineage omitted"
                .into(),
            location: None,
            candidates: Vec::new(),
            omitted_candidates: 0,
        });
    }
    let output_shape_known = !diagnostics.iter().any(|d| {
        matches!(
            d.code.as_str(),
            "SG_WILDCARD_UNKNOWN"
                | "SG_WILDCARD_MODIFIER"
                | "SG_WILDCARD_EXPRESSION"
                | "SG_SELECT_MODIFIER"
                | "SG_SET_WIDTH"
                | "SG_ALIAS_WIDTH"
                | "SG_SCOPE_DEPTH"
                | "SG_VIEW_STATEMENT"
                | "SG_JOIN_PROJECTION"
        ) || d.code.starts_with("SG_WINDOW_")
    });
    if width_matches && output_shape_known {
        for (column, output) in columns.into_iter().zip(outputs) {
            let Some(from) = super::resolve_member(
                graph,
                schema,
                &object.name,
                &column.name,
                VertexKind::Column,
                "column",
                catalog.lookup(false),
            ) else {
                continue;
            };
            for to in output.sources {
                graph.add_edge(Edge {
                    from: from.clone(),
                    to: to.clone(),
                    kind: EdgeKind::DerivesFrom,
                    evidence: vec![Evidence {
                        layer: EvidenceLayer::BodyParse,
                        detail: format!("{from} derives its value from {to}"),
                    }],
                });
                graph.add_origin(
                    (from.clone(), to, EdgeKind::DerivesFrom),
                    Origin {
                        body_hash: hash.clone(),
                        role: "value".into(),
                        location: output.location.clone(),
                    },
                );
            }
        }
    }
    let state = if diagnostics.is_empty() {
        AnalysisState::Complete
    } else if diagnostics.iter().any(|d| d.code == "SG_PARSE_ERROR") {
        AnalysisState::Unsupported
    } else {
        AnalysisState::Partial
    };
    let notes = diagnostics
        .iter()
        .map(|d| format!("view {owner}: {}: {}", d.code, d.message))
        .collect();
    graph.set_analysis(
        owner.clone(),
        ObjectAnalysis {
            source: None,
            state,
            scope: if object.columns.is_empty() {
                "column-dependencies"
            } else {
                "column-dependencies-and-lineage"
            }
            .into(),
            body_hash: Some(hash),
            diagnostics,
        },
    );
    notes
}
