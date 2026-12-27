//! 두 catalog document의 카탈로그 델타 — `diff` 명령의 document 경로.
//!
//! usage는 비교하지 않는다 — 카운트·시각은 관측 부속물이라 항상 달라
//! 모든 객체가 "changed"로 나온다. 델타는 스키마 구조만이다.

use std::collections::BTreeMap;

use schemagraph_core::{VertexId, VertexKind};
use serde::Serialize;

use crate::document::{
    CatalogDependency, CatalogDocument, ColumnDoc, ConstraintDoc, IndexDoc, ObjectDoc, RoutineDoc,
    TriggerDoc,
};

/// document diff 보고. `kind`는 "document" — graph diff와 구분하는 태그다.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentDiff {
    pub kind: &'static str,
    /// 방언이 다르면 같은 이름 비교가 어긋날 수 있어 둘 다 실는다.
    pub dialects: [String; 2],
    pub summary: DiffSummary,
    pub schemas: NameDelta,
    pub objects: ObjectDelta,
    pub routines: RoutineDelta,
    /// 델타 자체의 한계 + 방언 불일치 경고. 입력 문서의 limitations는
    /// 스캔 시점의 관측 한계라 델타로 섞지 않는다.
    pub limitations: Vec<String>,
    #[serde(skip_serializing_if = "DependencyDelta::is_empty")]
    pub dependencies: DependencyDelta,
}

/// 새 카탈로그 증거의 추가·제거도 스냅샷 diff에서 누락하지 않는다.
#[derive(Debug, Serialize)]
pub struct DependencyDelta {
    pub added: Vec<crate::document::CatalogDependency>,
    pub removed: Vec<crate::document::CatalogDependency>,
}

impl DependencyDelta {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

#[derive(Debug, Serialize)]
pub struct DiffSummary {
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
}

#[derive(Debug, Serialize)]
pub struct NameDelta {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ObjectDelta {
    pub added: Vec<IdKind>,
    pub removed: Vec<IdKind>,
    pub changed: Vec<ObjectChange>,
}

#[derive(Debug, Serialize)]
pub struct IdKind {
    /// 그 객체가 있는 쪽 문서의 정점 id다(추가는 새 문서, 삭제는 이전 문서).
    pub id: String,
    pub kind: String,
}

#[derive(Debug, Serialize)]
pub struct FieldChange {
    pub old: String,
    pub new: String,
}

/// 이름으로 대응되는 컬렉션의 델타 — 같은 이름인데 정의가 다르면
/// old/new 전체를 실어 소비자가 필드 비교를 다시 안 해도 되게 한다.
#[derive(Debug, Serialize)]
pub struct CollectionDelta<T> {
    pub added: Vec<T>,
    pub removed: Vec<T>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<PairChange<T>>,
}

impl<T> CollectionDelta<T> {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

#[derive(Debug, Serialize)]
pub struct PairChange<T> {
    pub name: String,
    pub old: T,
    pub new: T,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectChange {
    /// 새 문서에서의 정점 id.
    pub id: String,
    /// 이전 문서에서의 정점 id. 이름이 같은 다른 객체가 생기거나 사라져 `S.Q@sequence`와 `S.Q`처럼 달라졌을
    /// 때만 싣는다.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<FieldChange>,
    #[serde(skip_serializing_if = "CollectionDelta::is_empty")]
    pub columns: CollectionDelta<ColumnDoc>,
    #[serde(skip_serializing_if = "CollectionDelta::is_empty")]
    pub constraints: CollectionDelta<ConstraintDoc>,
    #[serde(skip_serializing_if = "CollectionDelta::is_empty")]
    pub indexes: CollectionDelta<IndexDoc>,
    #[serde(skip_serializing_if = "CollectionDelta::is_empty")]
    pub triggers: CollectionDelta<TriggerDoc>,
    /// 몸체는 길 수 있어 바뀐 사실만 싣는다 — 원문은 문서에 있다.
    #[serde(skip_serializing_if = "is_false")]
    pub body_changed: bool,
}

#[derive(Debug, Serialize)]
pub struct RoutineDelta {
    pub added: Vec<IdKind>,
    pub removed: Vec<IdKind>,
    pub changed: Vec<RoutineChange>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineChange {
    /// 새 문서에서의 graph routine id.
    pub id: String,
    /// 이전 문서에서의 id. 달라졌을 때만 싣는다([`ObjectChange::old_id`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<FieldChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<FieldChange>,
    #[serde(skip_serializing_if = "is_false")]
    pub body_changed: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// 이름으로 대응되는 컬렉션을 비교한다.
fn collect<T: Clone>(
    old: &[T],
    new: &[T],
    name: impl Fn(&T) -> &str,
    same: impl Fn(&T, &T) -> bool,
) -> CollectionDelta<T> {
    collect_keyed(old, new, |item| (name(item), ""), same)
}

/// (이름, 종류)로 대응되는 컬렉션을 비교한다. 변경 항목에는 이름만 싣는다.
///
/// 식별자가 같은 항목이 여럿이면 하나로 덮지 않고 모두 짝지어 비교한다. 하나만 남기면 다른 항목의 변경이
/// 0건으로 사라진다. 어느 것이 어느 것인지는 이름으로 알 수 없으므로 같은 정의끼리 먼저 짝짓는다.
fn collect_keyed<T: Clone>(
    old: &[T],
    new: &[T],
    key: impl Fn(&T) -> (&str, &str),
    same: impl Fn(&T, &T) -> bool,
) -> CollectionDelta<T> {
    let group = |items: &[T]| {
        let mut groups: BTreeMap<(String, String), Vec<T>> = BTreeMap::new();
        for item in items {
            let (name, kind) = key(item);
            groups
                .entry((name.to_owned(), kind.to_owned()))
                .or_default()
                .push(item.clone());
        }
        groups
    };
    let mut old_by = group(old);
    let mut delta = CollectionDelta {
        added: Vec::new(),
        removed: Vec::new(),
        changed: Vec::new(),
    };
    for (identity, mut after) in group(new) {
        let mut before = old_by.remove(&identity).unwrap_or_default();
        after.retain(|item| match before.iter().position(|old| same(old, item)) {
            Some(index) => {
                before.remove(index);
                false
            }
            None => true,
        });
        let paired = before.len().min(after.len());
        delta.added.extend(after.split_off(paired));
        delta.removed.extend(before.split_off(paired));
        delta
            .changed
            .extend(before.into_iter().zip(after).map(|(old, new)| PairChange {
                name: identity.0.clone(),
                old,
                new,
            }));
    }
    delta.removed.extend(old_by.into_values().flatten());
    delta
}

/// 문서 항목 하나와 그 문서에서의 정점 id.
type Identified<'a, T> = (String, &'a T);

/// 두 문서의 항목을 짝지은 결과.
struct Pairing<'a, T> {
    pairs: Vec<(Identified<'a, T>, Identified<'a, T>)>,
    added: Vec<Identified<'a, T>>,
    removed: Vec<Identified<'a, T>>,
}

/// 식별자(스키마·이름·종류)가 같은 항목끼리 먼저 짝짓고, 남은 항목만 정점 id로 짝짓는다.
///
/// 정점 id는 같은 이름의 다른 객체가 있느냐에 따라 바뀐다. id만 비교하면 테이블 `S.Q`를 지웠을 때 그대로인
/// 시퀀스가 `S.Q@sequence`에서 `S.Q`로 옮겨 삭제와 종류 변경으로 보고된다. id로 다시 짝짓는 것은 같은
/// 자리의 객체가 다른 종류로 바뀐 경우를 추가·삭제가 아닌 변경으로 남기기 위해서다.
fn pair<'a, T, K: Ord>(
    old: Vec<(K, Identified<'a, T>)>,
    new: Vec<(K, Identified<'a, T>)>,
) -> Pairing<'a, T> {
    let mut old_by: BTreeMap<K, std::collections::VecDeque<Identified<'a, T>>> = BTreeMap::new();
    for (key, item) in old {
        old_by.entry(key).or_default().push_back(item);
    }
    let mut pairs = Vec::new();
    let mut unmatched = Vec::new();
    for (key, item) in new {
        match old_by.get_mut(&key).and_then(|items| items.pop_front()) {
            Some(before) => pairs.push((before, item)),
            None => unmatched.push(item),
        }
    }
    let mut left: BTreeMap<String, Vec<&'a T>> = BTreeMap::new();
    for (id, item) in old_by.into_values().flatten() {
        left.entry(id).or_default().push(item);
    }
    let mut added = Vec::new();
    for (id, item) in unmatched {
        match left.get_mut(&id).and_then(Vec::pop) {
            Some(before) => pairs.push(((id.clone(), before), (id, item))),
            None => added.push((id, item)),
        }
    }
    let mut removed: Vec<_> = left
        .into_iter()
        .flat_map(|(id, items)| items.into_iter().map(move |item| (id.clone(), item)))
        .collect();
    pairs.sort_by(|a, b| a.1 .0.cmp(&b.1 .0));
    added.sort_by(|a, b| a.0.cmp(&b.0));
    removed.sort_by(|a, b| a.0.cmp(&b.0));
    Pairing {
        pairs,
        added,
        removed,
    }
}

/// 객체의 식별자 — 스키마, 이름, 종류.
type ObjectKey<'a> = (&'a str, &'a str, &'a str);

/// 문서의 객체를 식별자와 정점 id로 적는다.
fn identified_objects(doc: &CatalogDocument) -> Vec<(ObjectKey<'_>, Identified<'_, ObjectDoc>)> {
    doc.schemas
        .iter()
        .flat_map(|schema| {
            let ids = crate::names::object_ids(schema);
            ids.into_iter().zip(&schema.objects).map(|(id, object)| {
                (
                    (
                        schema.name.as_str(),
                        object.name.as_str(),
                        object.kind.as_str(),
                    ),
                    (id.as_str().to_owned(), object),
                )
            })
        })
        .collect()
}

/// 정점 id로 가리킨 문서 항목.
#[derive(Debug, Clone, Copy)]
pub enum DocumentItem<'a> {
    Object(&'a ObjectDoc),
    Routine(&'a RoutineDoc),
}

/// 정점 id 하나가 가리키는 문서 항목과 그 스키마.
#[derive(Debug, Clone)]
pub struct IdentifiedItem<'a> {
    pub id: String,
    pub schema: &'a str,
    pub item: DocumentItem<'a>,
}

/// 문서의 객체와 routine을 diff가 보고하는 정점 id와 함께 적는다.
///
/// 이름이 같은 MySQL 함수와 프로시저 중 어느 쪽이 기본 id를 갖는지는 문서의 배열 순서가 아니라 reader가
/// 정한다. diff의 id로 항목을 되찾는 쪽이 그 규칙을 따로 흉내 내면 다른 routine의 내용을 읽는다.
pub fn identified_items(doc: &CatalogDocument) -> Vec<IdentifiedItem<'_>> {
    let mut objects = identified_objects(doc).into_iter();
    let mut routines = identified_routines(doc).into_iter();
    let mut items = Vec::new();
    // 스키마마다 객체 다음에 routine을 둔다. 식별자가 겹친 문서에서 그래프가 먼저 넣은 쪽이 먼저 온다.
    for schema in &doc.schemas {
        let identified = |id, item| IdentifiedItem {
            id,
            schema: &schema.name,
            item,
        };
        items.extend(
            objects
                .by_ref()
                .take(schema.objects.len())
                .map(|(_, (id, object))| identified(id, DocumentItem::Object(object))),
        );
        items.extend(
            routines
                .by_ref()
                .take(schema.routines.len())
                .map(|(_, (id, routine))| identified(id, DocumentItem::Routine(routine))),
        );
    }
    items
}

/// 두 문서에 모두 있는 객체와 routine의 새 id → 이전 id. diff가 변경으로 짝짓는 대응과 같다.
///
/// 이름만으로 두 문서를 따로 풀면 오버로드가 사라지거나 생길 때 다른 대상으로 이어진다.
pub fn corresponding_ids(old: &CatalogDocument, new: &CatalogDocument) -> BTreeMap<String, String> {
    let objects = pair(identified_objects(old), identified_objects(new)).pairs;
    let routines = pair(identified_routines(old), identified_routines(new)).pairs;
    let objects = objects.into_iter().map(|((old, _), (new, _))| (new, old));
    let routines = routines.into_iter().map(|((old, _), (new, _))| (new, old));
    objects.chain(routines).collect()
}

/// 두 id가 다르면 이전 id다.
fn moved_id(old: &str, new: &str) -> Option<String> {
    (old != new).then(|| old.to_owned())
}

/// routine의 graph 정규 id — document_to_graph와 같은 규칙이어야 diff
/// 산출물의 id가 그래프 id와 통한다.
fn routine_id(schema: &str, r: &RoutineDoc) -> String {
    VertexId::routine(
        schema,
        r.member_of.as_deref(),
        &r.name,
        r.signature.as_deref(),
    )
    .as_str()
    .to_owned()
}

/// 비교에 쓰는 시그니처. 비었거나 공백뿐인 문자열은 시그니처를 싣지 않은 것과 같다 — 정점 id와 중복 판정도 그렇게 본다.
///
/// 구별하면 그대로인 프로시저가 짝을 잃고, 같은 이름의 지워진 함수와 id로 짝지어져 삭제로 보고된다.
pub fn normalized_signature(routine: &RoutineDoc) -> Option<&str> {
    schemagraph_core::normalized_signature(routine.signature.as_deref())
}

/// routine의 식별자 — 스키마, 소속 패키지, 이름, 시그니처, 종류.
type RoutineKey<'a> = (&'a str, Option<&'a str>, &'a str, Option<&'a str>, &'a str);

/// 같은 이름의 테이블·함수·프로시저를 reader가 실제로 분리한 id로 비교한다.
///
/// 분리 판정에는 정점만 필요하다. 전체 그래프를 만들면 문서마다 카탈로그 의존성 행을 다시
/// 해석하므로 정점 그래프만 만든다.
fn identified_routines(doc: &CatalogDocument) -> Vec<(RoutineKey<'_>, Identified<'_, RoutineDoc>)> {
    use schemagraph_core::{VertexId, VertexKind};
    let graph = crate::graph::document_vertices(doc);
    let mut result = Vec::new();
    for schema in &doc.schemas {
        for routine in &schema.routines {
            let base = routine_id(&schema.name, routine);
            let (kind, suffix) = match routine.kind.as_str() {
                "procedure" => (VertexKind::Procedure, "procedure"),
                "package" => (VertexKind::Package, "package"),
                "query" => (VertexKind::Query, "query"),
                _ => (VertexKind::Function, "function"),
            };
            let renamed = format!("{base}@{suffix}");
            let id = [&base, &renamed].into_iter().find(|id| {
                graph
                    .vertex(&VertexId::from_raw(id))
                    .is_some_and(|v| v.kind == kind)
            });
            // 중복·충돌로 reader가 만들지 못한 정점은 입력 id를 유지한다. 분석 단계가 미해결로 보고한다.
            let key = (
                schema.name.as_str(),
                routine.member_of.as_deref(),
                routine.name.as_str(),
                normalized_signature(routine),
                routine.kind.as_str(),
            );
            result.push((key, (id.unwrap_or(&base).clone(), routine)));
        }
    }
    result
}

fn routine_change(
    (old_id, old): &Identified<'_, RoutineDoc>,
    (new_id, new): &Identified<'_, RoutineDoc>,
) -> Option<RoutineChange> {
    let change = RoutineChange {
        id: new_id.clone(),
        old_id: moved_id(old_id, new_id),
        kind: (old.kind != new.kind).then(|| FieldChange {
            old: old.kind.clone(),
            new: new.kind.clone(),
        }),
        language: (old.language != new.language).then(|| FieldChange {
            old: old.language.clone().unwrap_or_default(),
            new: new.language.clone().unwrap_or_default(),
        }),
        body_changed: old.body != new.body,
    };
    (change.kind.is_some() || change.language.is_some() || change.body_changed).then_some(change)
}

/// 두 catalog document를 스키마·객체·routine 기준으로 비교한다.
/// usage는 관측 부속물이라 비교하지 않는다(모듈 문서 참조).
pub fn diff_documents(old: &CatalogDocument, new: &CatalogDocument) -> DocumentDiff {
    let mut limitations = Vec::new();
    if old.dialect != new.dialect {
        limitations.push(format!(
            "dialects differ ({} → {}); the same name can mean different objects",
            old.dialect, new.dialect
        ));
    }

    let old_schemas: BTreeMap<&str, _> = old.schemas.iter().map(|s| (s.name.as_str(), s)).collect();
    let new_schemas: BTreeMap<&str, _> = new.schemas.iter().map(|s| (s.name.as_str(), s)).collect();

    let schemas = NameDelta {
        added: new_schemas
            .keys()
            .filter(|n| !old_schemas.contains_key(*n))
            .map(|n| (*n).to_owned())
            .collect(),
        removed: old_schemas
            .keys()
            .filter(|n| !new_schemas.contains_key(*n))
            .map(|n| (*n).to_owned())
            .collect(),
    };

    // 객체·routine은 스키마를 넘나들어 옮길 수 있으므로 전체를 id로 평평하게
    // 비교한다 — 스키마 간 이동은 removed+added로 자연스럽게 나온다.
    let mut objects = ObjectDelta {
        added: Vec::new(),
        removed: Vec::new(),
        changed: Vec::new(),
    };
    let mut routines = RoutineDelta {
        added: Vec::new(),
        removed: Vec::new(),
        changed: Vec::new(),
    };

    let paired = pair(identified_objects(old), identified_objects(new));
    objects.changed.extend(
        paired
            .pairs
            .iter()
            .filter_map(|(before, after)| object_change(before, after)),
    );
    let object_id = |(id, object): Identified<'_, ObjectDoc>| IdKind {
        id,
        kind: object.kind.clone(),
    };
    objects
        .added
        .extend(paired.added.into_iter().map(object_id));
    objects
        .removed
        .extend(paired.removed.into_iter().map(object_id));

    let paired = pair(identified_routines(old), identified_routines(new));
    routines.changed.extend(
        paired
            .pairs
            .iter()
            .filter_map(|(before, after)| routine_change(before, after)),
    );
    let routine_id = |(id, routine): Identified<'_, RoutineDoc>| IdKind {
        id,
        kind: routine.kind.clone(),
    };
    routines
        .added
        .extend(paired.added.into_iter().map(routine_id));
    routines
        .removed
        .extend(paired.removed.into_iter().map(routine_id));

    let old_dependencies: std::collections::BTreeSet<_> = old.dependencies.iter().collect();
    let new_dependencies: std::collections::BTreeSet<_> = new.dependencies.iter().collect();
    // 서명을 생략한 행과 인자 없음을 적은 행이 같은 정점으로 풀리면 표기만 다른 같은 의존이다. 거꾸로 적힌 행이
    // 같아도 `f(integer)`가 `f(text)`로 바뀌었으면 대상이 다르다. 객체 구성까지 그대로일 때만 풀어 보지 않는다.
    let same_members = objects.added.is_empty()
        && objects.removed.is_empty()
        && objects.changed.is_empty()
        && routines.added.is_empty()
        && routines.removed.is_empty()
        && routines.changed.is_empty();
    let dependencies = if old_dependencies == new_dependencies && same_members {
        DependencyDelta {
            added: Vec::new(),
            removed: Vec::new(),
        }
    } else {
        let before = resolved_dependencies(old, &old_dependencies);
        let after = resolved_dependencies(new, &new_dependencies);
        DependencyDelta {
            added: unmatched(&after, &before),
            removed: unmatched(&before, &after),
        }
    };
    let summary = DiffSummary {
        added: schemas.added.len()
            + objects.added.len()
            + routines.added.len()
            + dependencies.added.len(),
        removed: schemas.removed.len()
            + objects.removed.len()
            + routines.removed.len()
            + dependencies.removed.len(),
        changed: objects.changed.len() + routines.changed.len(),
    };

    DocumentDiff {
        kind: "document",
        dialects: [old.dialect.clone(), new.dialect.clone()],
        summary,
        schemas,
        objects,
        routines,
        limitations,
        dependencies,
    }
}

/// 해석한 대상으로 비교하는 의존 행의 키. 양 끝의 서명과 종류를 그 문서에서 풀린 정점의 것으로 바꾼 것이다.
type ResolvedDependency = (CatalogDependency, [Option<(String, VertexKind)>; 2]);

/// 의존 행마다 비교 키와 원래 행을 돌려준다.
///
/// 하나로 풀리지 않는 끝은 적힌 서명을 그대로 쓴다. 그래서 오버로드가 있을 때의 생략(어느 것인지 모름)과 빈
/// 서명(인자 없는 것)은 여전히 다르다.
fn resolved_dependencies<'a>(
    doc: &CatalogDocument,
    rows: &std::collections::BTreeSet<&'a CatalogDependency>,
) -> Vec<(ResolvedDependency, &'a CatalogDependency)> {
    let graph = crate::graph::document_vertices(doc);
    let mut references = crate::dependencies::ReferenceIndex::new(&graph);
    rows.iter()
        .map(|&row| {
            let mut key = row.clone();
            let targets = [&mut key.source, &mut key.target].map(|end| {
                let id = references.resolve_object(doc, end)?;
                let kind = graph.vertex(&id)?.kind;
                end.signature = None;
                end.kind = None;
                // `@kind`는 같은 이름의 다른 객체가 있을 때만 붙는다. 종류는 따로 비교한다.
                let id = id.as_str();
                let base = id.split_once('@').map_or(id, |(base, _)| base);
                Some((base.to_owned(), kind))
            });
            ((key, targets), row)
        })
        .collect()
}

/// `rows` 가운데 `other`에 같은 키가 없는 원래 행들.
fn unmatched(
    rows: &[(ResolvedDependency, &CatalogDependency)],
    other: &[(ResolvedDependency, &CatalogDependency)],
) -> Vec<CatalogDependency> {
    let known: std::collections::BTreeSet<_> = other.iter().map(|(key, _)| key).collect();
    rows.iter()
        .filter(|(key, _)| !known.contains(key))
        .map(|(_, row)| (*row).clone())
        .collect()
}

/// 짝지은 두 객체가 구조적으로 다른가 — 다르면 변경 내용을 만든다.
fn object_change(
    (old_id, old): &Identified<'_, ObjectDoc>,
    (id, new): &Identified<'_, ObjectDoc>,
) -> Option<ObjectChange> {
    let kind = (old.kind != new.kind).then(|| FieldChange {
        old: old.kind.clone(),
        new: new.kind.clone(),
    });
    let columns = collect(&old.columns, &new.columns, |c| &c.name, |a, b| a == b);
    let constraints = collect_keyed(
        &old.constraints,
        &new.constraints,
        ConstraintDoc::identity,
        |a, b| a == b,
    );
    let indexes = collect(
        &old.indexes,
        &new.indexes,
        |i| &i.name,
        |a, b| {
            a.name == b.name
                && a.unique == b.unique
                && a.columns == b.columns
                && a.definition_complete == b.definition_complete
                && a.predicate == b.predicate
                && a.has_predicate == b.has_predicate
        },
    );
    let triggers = collect(&old.triggers, &new.triggers, |t| &t.name, |a, b| a == b);
    let body_changed = old.body != new.body;

    if kind.is_none()
        && columns.is_empty()
        && constraints.is_empty()
        && indexes.is_empty()
        && triggers.is_empty()
        && !body_changed
    {
        return None;
    }
    Some(ObjectChange {
        id: id.clone(),
        old_id: moved_id(old_id, id),
        kind,
        columns,
        constraints,
        indexes,
        triggers,
        body_changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{IndexDoc, SchemaDoc, UsageDoc};

    fn doc(objects: Vec<ObjectDoc>, routines: Vec<RoutineDoc>) -> CatalogDocument {
        CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: 1,
            dialect: "sqlite".into(),
            reader: "test".into(),
            limitations: vec![],
            schemas: vec![SchemaDoc {
                name: "main".into(),
                objects,
                routines,
            }],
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

    fn col(name: &str, data_type: &str) -> ColumnDoc {
        ColumnDoc {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
            default: None,
            ordinal: 1,
            pk_position: 0,
        }
    }

    #[test]
    fn 컬럼_추가와_타입_변경을_잡는다() {
        let old = doc(
            vec![table("t", vec![col("a", "INTEGER"), col("b", "TEXT")])],
            vec![],
        );
        let new = doc(
            vec![table(
                "t",
                vec![
                    col("a", "INTEGER"),
                    col("b", "BLOB"), // 타입 변경
                    col("c", "REAL"), // 추가
                ],
            )],
            vec![],
        );
        let d = diff_documents(&old, &new);
        assert_eq!(d.objects.changed.len(), 1);
        let delta = &d.objects.changed[0].columns;
        assert_eq!(delta.added.len(), 1);
        assert_eq!(delta.changed.len(), 1);
        assert_eq!(delta.changed[0].name, "b");
        assert_eq!(delta.changed[0].old.data_type, "TEXT");
        assert_eq!(delta.changed[0].new.data_type, "BLOB");
    }

    #[test]
    fn routine은_시그니처_id로_대응한다() {
        let r = |body: &str| RoutineDoc {
            source: None,
            name: "f".into(),
            kind: "function".into(),
            language: Some("sql".into()),
            body: Some(body.into()),
            signature: Some("int".into()),
            usage: None,
            member_of: None,
        };
        let old = doc(vec![], vec![r("select 1")]);
        let new = doc(vec![], vec![r("select 2")]);
        let d = diff_documents(&old, &new);
        assert_eq!(d.routines.changed.len(), 1);
        assert_eq!(d.routines.changed[0].id, "main.f(int)");
        assert!(d.routines.changed[0].body_changed);
        // usage만 다르면 changed가 아니다 — 관측 부속물은 델타가 아니다.
        let mut with_usage = r("select 1");
        with_usage.usage = Some(crate::document::UsageDoc {
            since: None,
            reads: 5,
            writes: 0,
            scans: None,
            total_ms: None,
            self_ms: None,
        });
        let d2 = diff_documents(&old, &doc(vec![], vec![with_usage]));
        assert!(d2.routines.changed.is_empty());
    }

    #[test]
    fn index_usage만_바뀌면_document_diff에서_제외한다() {
        let mut old_table = table("t", vec![]);
        old_table.indexes = vec![IndexDoc {
            has_predicate: None,
            definition_complete: None,
            predicate: None,
            name: "t_idx".into(),
            unique: true,
            columns: vec!["id".into()],
            usage: None,
        }];
        let mut new_table = old_table.clone();
        new_table.indexes[0].usage = Some(UsageDoc {
            since: None,
            reads: 4,
            writes: 0,
            scans: None,
            total_ms: None,
            self_ms: None,
        });
        let d = diff_documents(
            &doc(vec![old_table.clone()], vec![]),
            &doc(vec![new_table.clone()], vec![]),
        );
        assert_eq!(d.summary.changed, 0);
        assert!(d.objects.changed.is_empty());

        let mut structurally_changed = new_table;
        structurally_changed.indexes[0].unique = false;
        structurally_changed.indexes[0].columns = vec!["other_id".into()];
        let d = diff_documents(
            &doc(vec![old_table], vec![]),
            &doc(vec![structurally_changed], vec![]),
        );
        assert_eq!(d.objects.changed.len(), 1);
        assert_eq!(d.objects.changed[0].indexes.changed.len(), 1);
    }

    #[test]
    fn routine_member_of_이동은_graph_id_add_remove로_보고한다() {
        let routine = |member_of: &str| RoutineDoc {
            source: None,
            name: "touch".into(),
            kind: "procedure".into(),
            language: Some("plsql".into()),
            body: Some("BEGIN NULL; END;".into()),
            signature: None,
            usage: None,
            member_of: Some(member_of.into()),
        };
        let old = doc(vec![], vec![routine("old_ops")]);
        let new = doc(vec![], vec![routine("new_ops")]);
        let d = diff_documents(&old, &new);
        assert_eq!(d.routines.changed.len(), 0);
        assert_eq!(d.routines.added[0].id, "main.new_ops.touch");
        assert_eq!(d.routines.removed[0].id, "main.old_ops.touch");
    }

    #[test]
    fn 같은_이름의_다른_패키지_멤버는_동일_문서에서_충돌하지_않는다() {
        let routine = |parent: &str, name: &str| RoutineDoc {
            source: None,
            name: name.into(),
            kind: "procedure".into(),
            language: Some("plsql".into()),
            body: Some("BEGIN NULL; END;".into()),
            signature: None,
            usage: None,
            member_of: Some(parent.into()),
        };
        let old = doc(
            vec![],
            vec![routine("ops_a", "touch"), routine("ops_b", "touch")],
        );
        let d = diff_documents(&old, &old.clone());
        assert_eq!(d.summary.added, 0);
        assert_eq!(d.summary.removed, 0);
        assert_eq!(d.summary.changed, 0);
    }

    fn routine(name: &str, kind: &str, member_of: Option<&str>) -> RoutineDoc {
        RoutineDoc {
            source: None,
            name: name.into(),
            kind: kind.into(),
            language: Some("plsql".into()),
            body: None,
            signature: None,
            usage: None,
            member_of: member_of.map(str::to_owned),
        }
    }

    #[test]
    fn 이름이_충돌한_routine은_reader가_분리한_id로_보고한다() {
        // 테이블·함수·프로시저가 같은 이름을 쓰고, 패키지 멤버 id가 같은 이름 객체의
        // 컬럼 id와 겹친다. 정점은 `@kind`로 분리되므로 diff id도 그 정점을 가리켜야 한다.
        let new = doc(
            vec![
                table("f", vec![]),
                table("ops", vec![col("touch", "INTEGER")]),
            ],
            vec![
                routine("f", "function", None),
                routine("f", "procedure", None),
                routine("ops", "package", None),
                routine("touch", "procedure", Some("ops")),
            ],
        );
        let d = diff_documents(&doc(vec![], vec![]), &new);
        let ids: Vec<_> = d
            .routines
            .added
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "main.f@function",
                "main.f@procedure",
                "main.ops.touch@procedure",
                "main.ops@package"
            ]
        );
    }

    #[test]
    fn routine_id_대응은_카탈로그_의존성을_다시_해석하지_않는다() {
        let mut document = doc(
            vec![table("t", vec![col("a", "INTEGER")]), table("u", vec![])],
            vec![routine("f", "function", None)],
        );
        let reference = |name: &str, member: Option<&str>| crate::document::CatalogObjectRef {
            schema: "main".into(),
            name: name.into(),
            kind: Some("table".into()),
            member: member.map(str::to_owned),
            signature: None,
            database: None,
        };
        document.dependencies = vec![crate::document::CatalogDependency {
            source: reference("u", None),
            target: reference("t", Some("a")),
            catalog: "pg_depend".into(),
            dependency_type: "n".into(),
        }];
        crate::dependencies::work::take_scanned();
        let d = diff_documents(&document, &document);
        assert_eq!(d.summary.changed, 0);
        // routine id의 `@kind` 분리 판정에는 정점만 필요하다 — 의존성 행 해석은 낭비다.
        assert_eq!(crate::dependencies::work::take_scanned(), 0);
    }

    #[test]
    fn 식별자가_같은_항목은_덮지_않고_모두_비교한다() {
        let key = |column: &str, parent: &str| ConstraintDoc {
            name: "k".into(),
            kind: "fk".into(),
            columns: vec![column.into()],
            referenced: Some(crate::document::ReferencedDoc {
                schema: None,
                table: parent.into(),
                columns: vec!["id".into()],
            }),
        };
        let with = |keys: Vec<ConstraintDoc>| {
            let mut object = table("c", vec![]);
            object.constraints = keys;
            doc(vec![object], vec![])
        };
        let old = with(vec![key("u", "p"), key("x", "q")]);
        // 순서만 다르면 변경이 아니다.
        let same = diff_documents(&old, &with(vec![key("x", "q"), key("u", "p")]));
        assert_eq!(same.summary.changed, 0);
        // 어느 자리의 키가 바뀌어도 바뀐 키만 이전 정의와 짝을 이룬다.
        for keys in [
            vec![key("u", "r"), key("x", "q")],
            vec![key("x", "q"), key("u", "r")],
        ] {
            let d = diff_documents(&old, &with(keys));
            let delta = &d.objects.changed[0].constraints;
            assert_eq!(delta.changed.len(), 1);
            assert_eq!(delta.changed[0].old, key("u", "p"));
            assert_eq!(delta.changed[0].new, key("u", "r"));
            assert!(delta.added.is_empty() && delta.removed.is_empty());
        }
        let d = diff_documents(&old, &with(vec![key("x", "q")]));
        assert_eq!(d.objects.changed[0].constraints.removed, [key("u", "p")]);
    }

    #[test]
    fn 같은_이름의_객체가_사라져_id가_옮겨진_항목은_변경이_아니다() {
        let with_table = |routines: Vec<RoutineDoc>| doc(vec![table("f", vec![])], routines);
        let function = || routine("f", "function", None);
        let d = diff_documents(
            &with_table(vec![function()]),
            &doc(vec![], vec![function()]),
        );
        assert_eq!(d.objects.removed[0].id, "main.f");
        assert!(d.routines.added.is_empty() && d.routines.removed.is_empty());
        assert!(d.routines.changed.is_empty());

        // 옮겨지면서 바뀐 항목은 양쪽 id를 함께 싣는다.
        let mut edited = function();
        edited.body = Some("BEGIN NULL; END;".into());
        let d = diff_documents(&with_table(vec![function()]), &doc(vec![], vec![edited]));
        assert_eq!(d.routines.changed[0].id, "main.f");
        assert_eq!(
            d.routines.changed[0].old_id.as_deref(),
            Some("main.f@function")
        );

        // 같은 자리의 객체가 다른 종류로 바뀐 것은 여전히 종류 변경이다.
        let mut view = table("f", vec![]);
        view.kind = "view".into();
        let d = diff_documents(&with_table(vec![]), &doc(vec![view], vec![]));
        assert_eq!(d.objects.changed.len(), 1);
        assert!(d.objects.changed[0].kind.is_some());
        assert!(d.objects.added.is_empty() && d.objects.removed.is_empty());
    }
}
