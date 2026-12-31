//! 카탈로그 차이를 그래프의 실제 id로 해석해 순수 검토 분석으로 전달한다.

use anyhow::{bail, Context, Result};
use schemagraph_analysis::review::{Change, Snapshot};
use schemagraph_core::{Graph, VertexId, VertexKind};
use schemagraph_source::{
    self as source,
    dependencies::ReferenceIndex,
    diff::{DocumentDiff, DocumentItem, IdentifiedItem},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;

#[path = "review_policy.rs"]
pub(crate) mod review_policy;

fn root_id(graph: &Graph, id: &str, kind: Option<&str>) -> Option<VertexId> {
    let expected = match kind {
        Some("function") => Some(VertexKind::Function),
        Some("procedure") => Some(VertexKind::Procedure),
        Some("package") => Some(VertexKind::Package),
        _ => None,
    };
    let base = VertexId::from_raw(id);
    if graph
        .vertex(&base)
        .is_some_and(|v| expected.is_none_or(|kind| v.kind == kind))
    {
        return Some(base);
    }
    let suffix = kind?;
    let renamed = VertexId::from_raw(&format!("{id}@{suffix}"));
    graph
        .vertex(&renamed)
        .filter(|v| expected.is_none_or(|kind| v.kind == kind))
        .map(|v| v.id.clone())
}

struct Changes<'a> {
    before: &'a Graph,
    after: &'a Graph,
    /// 두 문서의 항목 색인. 변경마다 소유 객체의 정체를 지문에 적는 데 쓴다.
    old: Structures<'a>,
    new: Structures<'a>,
    /// 두 그래프의 이름 색인. 변경 행이 많아도 행마다 스키마나 컬럼 전체를 훑지 않게 그래프마다 하나를 쓴다.
    before_references: ReferenceIndex<'a>,
    after_references: ReferenceIndex<'a>,
    items: Vec<Change>,
    /// `Change`의 before/after가 비어도 구조 변경의 실제 대상을 fingerprint에
    /// 포함하기 위한 diff subset이다. usage·captured_at은 이 값에 넣지 않는다.
    details: BTreeMap<Change, Value>,
    notes: Vec<String>,
}

/// 변경 대상의 정점 id. 이름이 같은 다른 객체가 생기거나 사라지면 같은 객체의 id가 문서마다 다르다.
#[derive(Clone, Copy)]
struct Target<'a> {
    before: Option<&'a str>,
    after: Option<&'a str>,
}

impl<'a> Target<'a> {
    fn added(id: &'a str) -> Self {
        Self {
            before: None,
            after: Some(id),
        }
    }

    fn removed(id: &'a str) -> Self {
        Self {
            before: Some(id),
            after: None,
        }
    }

    fn changed(old_id: Option<&'a str>, id: &'a str) -> Self {
        Self {
            before: Some(old_id.unwrap_or(id)),
            after: Some(id),
        }
    }
}

impl<'a> Changes<'a> {
    /// 두 스냅샷의 (문서, 그래프)로 빈 변경 목록을 만든다. 색인은 처음 찾을 때 채운다.
    fn new(
        (old, before): (&'a source::CatalogDocument, &'a Graph),
        (new, after): (&'a source::CatalogDocument, &'a Graph),
        notes: Vec<String>,
    ) -> Self {
        Self {
            before,
            after,
            old: Structures::new(old),
            new: Structures::new(new),
            before_references: ReferenceIndex::new(before),
            after_references: ReferenceIndex::new(after),
            items: Vec::new(),
            details: BTreeMap::new(),
            notes,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "변경 기록의 선택적 상세 필드를 한 지점에서 직렬화한다"
    )]
    fn add_detailed(
        &mut self,
        target: Target<'_>,
        member: Option<&str>,
        object_kind: Option<&str>,
        kind: &str,
        before: Option<String>,
        after: Option<String>,
        detail: Value,
    ) {
        let resolve = |graph, references: &mut ReferenceIndex<'_>, id: Option<&str>| match member {
            Some(name) => references.member(&root_id(graph, id?, None)?, name),
            None => root_id(graph, id?, object_kind),
        };
        let resolved = resolve(self.before, &mut self.before_references, target.before)
            .map(|id| (id, Snapshot::Before))
            .or_else(|| {
                resolve(self.after, &mut self.after_references, target.after)
                    .map(|id| (id, Snapshot::After))
            });
        match resolved {
            Some((id, snapshot)) => {
                let change = Change {
                    id,
                    kind: kind.into(),
                    before,
                    after,
                    snapshot,
                };
                self.record(change, target, detail);
            }
            None => self.notes.push(format!(
                "changed object '{}' could not be resolved to a graph vertex",
                target.after.or(target.before).unwrap_or_default()
            )),
        }
    }

    /// 변경 하나와 그 지문 재료를 싣는다.
    ///
    /// 종류가 그대로인 변경도 소유 객체의 종류를 적는다. 적지 않으면 함수 `x`의 변경을 승인한 기준선이 이름과
    /// 몸체가 같은 프로시저 `x`의 변경까지 덮는다.
    fn record(&mut self, change: Change, target: Target<'_>, detail: Value) {
        let owner = json!({
            "before": target.before.map(|id| self.old.owner(id)),
            "after": target.after.map(|id| self.new.owner(id)),
        });
        self.details
            .insert(change.clone(), json!({"owner": owner, "change": detail}));
        self.items.push(change);
    }

    fn collect(&mut self, diff: &DocumentDiff) -> Result<()> {
        let (old, new) = (self.old.document, self.new.document);
        for (schemas, kind, added) in [
            (&diff.schemas.added, "schema-added", true),
            (&diff.schemas.removed, "schema-removed", false),
        ] {
            for schema in schemas {
                let id = VertexId::schema(schema);
                let target = if added {
                    Target::added(id.as_str())
                } else {
                    Target::removed(id.as_str())
                };
                self.add_detailed(
                    target,
                    None,
                    None,
                    kind,
                    None,
                    None,
                    json!({"schema":schema}),
                );
            }
        }
        for item in diff.objects.added.iter().chain(&diff.routines.added) {
            let detail = self.new.detail(self.after, &item.id);
            self.add_detailed(
                Target::added(&item.id),
                None,
                Some(&item.kind),
                "object-added",
                None,
                Some(item.kind.clone()),
                detail,
            );
        }
        for item in diff.objects.removed.iter().chain(&diff.routines.removed) {
            let detail = self.old.detail(self.before, &item.id);
            self.add_detailed(
                Target::removed(&item.id),
                None,
                Some(&item.kind),
                "object-removed",
                Some(item.kind.clone()),
                None,
                detail,
            );
        }
        for object in &diff.objects.changed {
            let target = Target::changed(object.old_id.as_deref(), &object.id);
            if let Some(kind) = &object.kind {
                self.add_detailed(
                    target,
                    None,
                    None,
                    "object-kind-changed",
                    Some(kind.old.clone()),
                    Some(kind.new.clone()),
                    serde_json::to_value(kind)?,
                );
            }
            for col in &object.columns.added {
                let kind = if !col.nullable && col.default.is_none() {
                    "required-column-added"
                } else {
                    "column-added"
                };
                self.add_detailed(
                    target,
                    Some(&col.name),
                    None,
                    kind,
                    None,
                    Some(col.data_type.clone()),
                    serde_json::to_value(col)?,
                );
            }
            for col in &object.columns.removed {
                self.add_detailed(
                    target,
                    Some(&col.name),
                    None,
                    "column-removed",
                    Some(col.data_type.clone()),
                    None,
                    serde_json::to_value(col)?,
                );
            }
            for col in &object.columns.changed {
                if col.old.data_type != col.new.data_type {
                    self.add_detailed(
                        target,
                        Some(&col.name),
                        None,
                        "column-type-changed",
                        Some(col.old.data_type.clone()),
                        Some(col.new.data_type.clone()),
                        json!({"old": &col.old, "new": &col.new}),
                    );
                }
                if col.old.nullable != col.new.nullable {
                    self.add_detailed(
                        target,
                        Some(&col.name),
                        None,
                        "column-nullability-changed",
                        Some(col.old.nullable.to_string()),
                        Some(col.new.nullable.to_string()),
                        json!({"old": &col.old, "new": &col.new}),
                    );
                }
                if col.old.default != col.new.default {
                    self.add_detailed(
                        target,
                        Some(&col.name),
                        None,
                        "column-default-changed",
                        col.old.default.clone(),
                        col.new.default.clone(),
                        json!({"old": &col.old, "new": &col.new}),
                    );
                }
                if col.old.pk_position != col.new.pk_position || col.old.ordinal != col.new.ordinal
                {
                    self.add_detailed(
                        target,
                        Some(&col.name),
                        None,
                        "column-position-or-key-changed",
                        None,
                        None,
                        json!({"old": &col.old, "new": &col.new}),
                    );
                }
            }
            if !object.constraints.added.is_empty()
                || !object.constraints.removed.is_empty()
                || !object.constraints.changed.is_empty()
            {
                self.add_detailed(
                    target,
                    None,
                    None,
                    "constraints-changed",
                    None,
                    None,
                    json!({
                        "added": &object.constraints.added,
                        "removed": &object.constraints.removed,
                        "changed": &object.constraints.changed,
                    }),
                );
            }
            if !object.indexes.removed.is_empty() || !object.indexes.changed.is_empty() {
                self.add_detailed(
                    target,
                    None,
                    None,
                    "indexes-changed",
                    None,
                    None,
                    indexes_detail(&object.indexes),
                );
            } else if !object.indexes.added.is_empty() {
                let kind = if object.indexes.added.iter().any(|index| index.unique) {
                    "unique-index-added"
                } else {
                    "index-added"
                };
                self.add_detailed(
                    target,
                    None,
                    None,
                    kind,
                    None,
                    None,
                    indexes_detail(&object.indexes),
                );
            }
            if !object.triggers.added.is_empty()
                || !object.triggers.removed.is_empty()
                || !object.triggers.changed.is_empty()
            {
                self.add_detailed(
                    target,
                    None,
                    None,
                    "triggers-changed",
                    None,
                    None,
                    json!({
                        "added": &object.triggers.added,
                        "removed": &object.triggers.removed,
                        "changed": &object.triggers.changed,
                    }),
                );
            }
            if object.body_changed {
                // 테이블 DDL은 몸체 분석 대상이 아니라 그래프에 해시가 없다. 원문 해시가 없으면 서로 다른
                // DDL 변경이 같은 fingerprint가 되어 한 번의 승인이 다음 변경까지 덮는다.
                let detail = raw_bodies(&self.old, &self.new, target);
                self.definition_with_detail(target, None, detail);
            }
        }
        for routine in &diff.routines.changed {
            if routine.body_changed || routine.language.is_some() || routine.kind.is_some() {
                let target = Target::changed(routine.old_id.as_deref(), &routine.id);
                let detail = json!({
                    "kind": &routine.kind,
                    "language": &routine.language,
                    "bodyChanged": routine.body_changed,
                    "rawBody": raw_bodies(&self.old, &self.new, target),
                });
                self.definition_with_detail(
                    target,
                    routine.kind.as_ref().map(|k| k.old.as_str()),
                    detail,
                );
            }
        }
        // 변경이 속한 정점과 스냅샷 → 소유 객체의 (이전 id, 새 id), 추가된 행, 사라진 행.
        type Rows = ((Option<String>, Option<String>), Vec<Value>, Vec<Value>);
        let mut dependency_details: BTreeMap<(VertexId, Snapshot), Rows> = BTreeMap::new();
        // 의존 행이 바뀌지 않았으면 두 문서를 다시 짝짓지 않는다.
        let changed = !diff.dependencies.added.is_empty() || !diff.dependencies.removed.is_empty();
        let old_ids = if changed {
            source::diff::corresponding_ids(old, new)
        } else {
            BTreeMap::new()
        };
        let new_ids: BTreeMap<&String, &String> =
            old_ids.iter().map(|(new, old)| (old, new)).collect();
        for (added, dependencies) in [
            (true, &diff.dependencies.added),
            (false, &diff.dependencies.removed),
        ] {
            for dependency in dependencies {
                let member = dependency.source.member.as_deref();
                // 행이 실제로 있는 문서에서 원천을 먼저 확정한다. 시그니처를 생략한 참조는 오버로드가 달라진
                // 다른 문서에서 다른 함수로 풀리거나 모호하다. 그 뒤 diff의 대응으로 이전 정점을 찾는다.
                let owners = if added {
                    self.after_references
                        .resolve_object(new, &dependency.source)
                        .map(|id| {
                            let old = old_ids.get(id.as_str()).filter(|old| {
                                let kind =
                                    |graph: &Graph, id: &VertexId| graph.vertex(id).map(|v| v.kind);
                                // 같은 id를 다른 종류의 객체가 이어받았으면 새 객체로 본다.
                                kind(self.before, &VertexId::from_raw(old)) == kind(self.after, &id)
                            });
                            (old.cloned(), Some(id.as_str().to_owned()))
                        })
                } else {
                    self.before_references
                        .resolve_object(old, &dependency.source)
                        .map(|id| {
                            let id = id.as_str().to_owned();
                            let new = new_ids.get(&id).map(|new| (*new).clone());
                            (Some(id), new)
                        })
                };
                let vertex = |references: &mut ReferenceIndex<'_>, id: &Option<String>| {
                    let id = VertexId::from_raw(id.as_ref()?);
                    match member {
                        Some(member) => references.member(&id, member),
                        None => Some(id),
                    }
                };
                let target = owners.and_then(|owners| {
                    vertex(&mut self.before_references, &owners.0)
                        .map(|id| (id, Snapshot::Before))
                        .or_else(|| {
                            vertex(&mut self.after_references, &owners.1)
                                .map(|id| (id, Snapshot::After))
                        })
                        .map(|key| (key, owners))
                });
                if let Some((key, owners)) = target {
                    let rows = dependency_details
                        .entry(key)
                        .or_insert_with(|| (owners, Vec::new(), Vec::new()));
                    let values = if added { &mut rows.1 } else { &mut rows.2 };
                    let (structures, references) = if added {
                        (&self.new, &mut self.after_references)
                    } else {
                        (&self.old, &mut self.before_references)
                    };
                    values.push(dependency_detail(dependency, structures, references)?);
                } else {
                    self.notes.push(format!("changed catalog dependency source '{}.{}' could not be resolved to a graph vertex",dependency.source.schema,dependency.source.name));
                }
            }
        }
        for ((id, snapshot), (owners, mut added, mut removed)) in dependency_details {
            sort_json_values(&mut added);
            sort_json_values(&mut removed);
            let change = Change {
                id,
                kind: "catalog-dependencies-changed".into(),
                before: None,
                after: None,
                snapshot,
            };
            let target = Target {
                before: owners.0.as_deref(),
                after: owners.1.as_deref(),
            };
            self.record(change, target, json!({"added": added, "removed": removed}));
        }
        Ok(())
    }

    fn definition_with_detail(&mut self, target: Target<'_>, kind: Option<&str>, detail: Value) {
        let hash = |graph: &Graph, id: Option<&str>| {
            id.and_then(|id| root_id(graph, id, kind))
                .and_then(|id| graph.analysis().get(&id))
                .and_then(|a| a.body_hash.clone())
        };
        self.add_detailed(
            target,
            None,
            kind,
            "definition-changed",
            hash(self.before, target.before),
            hash(self.after, target.after),
            detail,
        );
    }
}

/// 의존 행과 그 행이 있는 문서에서 푼 대상의 정체.
///
/// 행은 대상의 시그니처나 종류를 생략할 수 있다. 원문만 담으면 `f(integer)`를 가리킨 행의 승인이 다른 문서에서
/// `f(text)`를 가리키는 같은 철자의 행까지 덮는다. 풀리지 않은 대상은 null이고 비교는 불완전하다고 보고된다.
fn dependency_detail(
    dependency: &source::document::CatalogDependency,
    structures: &Structures<'_>,
    references: &mut ReferenceIndex<'_>,
) -> Result<Value> {
    let target = &dependency.target;
    let resolved = references
        .resolve_object(structures.document, target)
        .filter(|id| match &target.member {
            Some(member) => references.member(id, member).is_some(),
            None => true,
        })
        .map(|id| json!({"object": structures.owner(id.as_str()), "member": target.member}));
    let mut row = dependency.clone();
    for end in [&mut row.source, &mut row.target] {
        end.signature =
            schemagraph_core::normalized_signature(end.signature.as_deref()).map(str::to_owned);
    }
    Ok(json!({"row": serde_json::to_value(row)?, "target": resolved}))
}

fn index_detail(index: &source::document::IndexDoc) -> Value {
    json!({
        "name": index.name,
        "unique": index.unique,
        "columns": index.columns,
        "definitionComplete": index.definition_complete,
        "predicate": index.predicate,
        "hasPredicate": index.has_predicate,
    })
}

fn text_hash(text: Option<&String>) -> Option<String> {
    let text = text?;
    let digest = Sha256::digest(text.as_bytes());
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// 변경 전후 문서 원문의 몸체 해시. 없는 몸체는 null이라 "없음 → 있음"도 구분된다.
fn raw_bodies(before: &Structures<'_>, after: &Structures<'_>, target: Target<'_>) -> Value {
    json!({
        "before": target.before.and_then(|id| before.raw_body_hash(id)),
        "after": target.after.and_then(|id| after.raw_body_hash(id)),
    })
}

fn sort_json_values(values: &mut [Value]) {
    values.sort_by_key(|value| {
        serde_json::to_string(value).expect("JSON detail values are serializable")
    });
}

fn trigger_detail(trigger: &source::document::TriggerDoc) -> Value {
    json!({
        "name": trigger.name,
        "bodyHash": text_hash(trigger.body.as_ref()),
    })
}

fn body_hash(graph: &Graph, id: &str, kind: Option<&str>) -> Option<String> {
    root_id(graph, id, kind)
        .and_then(|id| graph.analysis().get(&id))
        .and_then(|analysis| analysis.body_hash.clone())
}

/// 문서의 object·routine을 review가 쓰는 정점 id로 찾는 색인.
///
/// 추가·삭제 항목마다 문서 전체를 훑으면 변경 수 × 객체 수가 된다. 빈 기준선과의 첫 비교나
/// 스키마 추가처럼 객체가 한꺼번에 바뀌는 review가 이차 시간이 된다. 처음 찾을 때 문서를 한 번만
/// 훑어 id → 항목 맵을 만들고, 그 뒤로는 조회만 한다.
struct Structures<'a> {
    document: &'a source::CatalogDocument,
    entries: OnceCell<BTreeMap<String, IdentifiedItem<'a>>>,
}

impl<'a> Structures<'a> {
    /// 아직 훑지 않은 색인. 추가·삭제 항목이 없으면 문서를 훑지 않는다.
    fn new(document: &'a source::CatalogDocument) -> Self {
        Self {
            document,
            entries: OnceCell::new(),
        }
    }

    fn identified(&self, id: &str) -> Option<&IdentifiedItem<'a>> {
        self.entries
            .get_or_init(|| structure_entries(self.document))
            .get(id)
    }

    fn entry(&self, id: &str) -> Option<DocumentItem<'a>> {
        self.identified(id).map(|identified| identified.item)
    }

    /// 변경이 속한 객체나 routine의 정체. 충돌로 붙은 `@kind`가 아닌 카탈로그의 이름과 종류를 적는다.
    fn owner(&self, id: &str) -> Value {
        match self.identified(id).map(|found| (found.schema, found.item)) {
            Some((schema, DocumentItem::Object(object))) => json!({
                "schema": schema,
                "name": object.name,
                "kind": object.kind,
            }),
            Some((schema, DocumentItem::Routine(routine))) => json!({
                "schema": schema,
                "name": routine.name,
                "kind": routine.kind,
                "memberOf": routine.member_of,
                "signature": source::diff::normalized_signature(routine),
                "language": routine.language,
            }),
            None => Value::Null,
        }
    }

    /// 문서에 실린 몸체 원문의 해시. 분석하지 않는 몸체(테이블 DDL)도 담는다.
    fn raw_body_hash(&self, id: &str) -> Option<String> {
        text_hash(match self.entry(id)? {
            DocumentItem::Object(object) => object.body.as_ref(),
            DocumentItem::Routine(routine) => routine.body.as_ref(),
        })
    }

    /// 실제 object/routine 구조를 fingerprint에 넣되 usage와 시각적 관측값은 제외한다.
    fn detail(&self, graph: &Graph, id: &str) -> Value {
        match self.entry(id) {
            Some(DocumentItem::Object(object)) => json!({
                "id": id,
                "kind": object.kind,
                "bodyHash": body_hash(graph, id, None),
                "rawBodyHash": text_hash(object.body.as_ref()),
                "columns": &object.columns,
                "constraints": &object.constraints,
                "indexes": object.indexes.iter().map(index_detail).collect::<Vec<_>>(),
                "triggers": object.triggers.iter().map(trigger_detail).collect::<Vec<_>>(),
            }),
            Some(DocumentItem::Routine(routine)) => json!({
                "id": id,
                "kind": routine.kind,
                "language": routine.language,
                "signature": source::diff::normalized_signature(routine),
                "memberOf": routine.member_of,
                "source": routine.source,
                "bodyHash": body_hash(graph, id, Some(&routine.kind)),
                "rawBodyHash": text_hash(routine.body.as_ref()),
            }),
            None => json!({"id": id}),
        }
    }
}

/// 문서의 객체와 routine을 diff가 보고하는 정점 id에 잇는다.
///
/// 식별자가 같은 중복 기록만 id를 나눠 갖는다. 그때는 문서에서 먼저 나온 기록을 쓴다.
fn structure_entries(document: &source::CatalogDocument) -> BTreeMap<String, IdentifiedItem<'_>> {
    let mut entries = BTreeMap::new();
    for item in source::diff::identified_items(document) {
        #[cfg(test)]
        work::visited(1);
        entries.entry(item.id.clone()).or_insert(item);
    }
    entries
}

fn indexes_detail(indexes: &source::diff::CollectionDelta<source::document::IndexDoc>) -> Value {
    json!({
        "added": indexes.added.iter().map(index_detail).collect::<Vec<_>>(),
        "removed": indexes.removed.iter().map(index_detail).collect::<Vec<_>>(),
        "changed": indexes.changed.iter().map(|change| json!({
            "name": change.name,
            "old": index_detail(&change.old),
            "new": index_detail(&change.new),
        })).collect::<Vec<_>>(),
    })
}

/// CLI와 CI는 같은 보고서의 건수와 불완전 상태로 종료 코드를 정한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewOutputFormat {
    Json,
    Markdown,
    Sarif,
    Agent,
}

pub(crate) struct ReviewOptions<'a> {
    pub before: &'a Path,
    pub after: &'a Path,
    pub strict: bool,
    pub require_complete: bool,
    pub max_changes: usize,
    pub max_impacted: usize,
    pub budget: schemagraph_analysis::budget::Budget,
    pub format: ReviewOutputFormat,
    pub policy: Option<&'a Path>,
    pub baseline: Option<&'a Path>,
    pub as_of: Option<&'a str>,
    pub write_baseline: Option<&'a Path>,
}

/// 정책·기준선·SARIF를 포함한 review 진입점.
pub(crate) fn run_with_options(options: ReviewOptions<'_>) -> Result<i32> {
    let ReviewOptions {
        before: before_path,
        after: after_path,
        strict,
        require_complete,
        max_changes,
        max_impacted,
        budget,
        format,
        policy: policy_path,
        baseline: baseline_path,
        as_of,
        write_baseline: write_baseline_path,
    } = options;
    let cancel = super::cancellation::install()?;
    if let Some(output) = write_baseline_path {
        if let Ok(output) = std::fs::canonicalize(output) {
            for input in [
                Some(before_path),
                Some(after_path),
                policy_path,
                baseline_path,
            ]
            .into_iter()
            .flatten()
            {
                if std::fs::canonicalize(input)? == output {
                    bail!("baseline output must not overwrite a review input; choose a separate output path");
                }
            }
        }
    }
    let old =
        super::load_document(before_path).context("review requires a before catalog document")?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(130);
    }
    let new =
        super::load_document(after_path).context("review requires an after catalog document")?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(130);
    }
    let before = super::analyze_document(&old, false);
    if cancel.load(Ordering::Relaxed) {
        return Ok(130);
    }
    let after = super::analyze_document(&new, false);
    if cancel.load(Ordering::Relaxed) {
        return Ok(130);
    }
    let diff = source::diff::diff_documents(&old, &new);
    let mut notes = source::context::comparison_notes(&old, &new);
    for (label, document, graph) in [("before", &old, &before), ("after", &new, &after)] {
        let mut references = ReferenceIndex::new(graph);
        let missing = document
            .dependencies
            .iter()
            .filter(|dependency| {
                references.resolve(document, &dependency.source).is_none()
                    || references.resolve(document, &dependency.target).is_none()
            })
            .count();
        if missing > 0 {
            notes.push(format!("{label} snapshot has {missing} catalog dependency records with uncollected or ambiguous endpoints"));
        }
    }
    let mut changes = Changes::new((&old, &before), (&new, &after), notes);
    changes.collect(&diff)?;
    let all_changes = changes.items.clone();
    let details = changes.details.clone();
    let comparison_notes = changes.notes.clone();
    let mut report = schemagraph_analysis::review::review_with_cancellation(
        &before,
        &after,
        all_changes.clone(),
        comparison_notes,
        max_changes,
        max_impacted,
        budget,
        Some(cancel),
    );
    if cancel.load(Ordering::Relaxed) {
        return Ok(130);
    }
    let duplicates =
        source::codec::duplicate_identities(&old) + source::codec::duplicate_identities(&new);
    if duplicates > 0 {
        // 식별자가 같은 항목은 어느 것이 바뀌었는지 이름으로 가릴 수 없다. 변경 0건을 완전한 비교로 내지 않는다.
        report.complete = false;
        report.limitations.push(format!(
            "across both snapshots, {duplicates} catalog records share an identity with another record; changes among them may be missing or misattributed"
        ));
        report.limitations.sort();
    }
    let policy = policy_path.map(review_policy::load_policy).transpose()?;
    let baseline = baseline_path
        .map(review_policy::load_baseline)
        .transpose()?;
    let needs_evaluation = policy.is_some()
        || baseline.is_some()
        || write_baseline_path.is_some()
        || format == ReviewOutputFormat::Sarif;
    let mut evaluation = if needs_evaluation {
        Some(review_policy::evaluate(
            &all_changes,
            &details,
            &old,
            &new,
            policy.as_ref(),
            baseline.as_ref(),
            as_of,
            &report,
        )?)
    } else {
        None
    };
    if let Some(evaluation) = &mut evaluation {
        let visible = report
            .findings
            .iter()
            .map(|finding| {
                review_policy::fingerprint(
                    &finding.change,
                    details.get(&finding.change),
                    &old,
                    &new,
                )
            })
            .collect();
        evaluation.retain_findings(&visible);
    }
    if let Some(path) = write_baseline_path {
        if report_has_safety_gap(&report) {
            bail!("cannot write a review baseline for an incomplete or incomparable report");
        }
        let evaluation = evaluation
            .as_ref()
            .context("writing a baseline requires review evaluation")?;
        review_policy::write_baseline(path, evaluation.all_fingerprints.iter().cloned())?;
    }
    match format {
        ReviewOutputFormat::Markdown => match &evaluation {
            Some(evaluation) => print!(
                "{}",
                schemagraph_export::review::to_markdown_with_policy(
                    &report,
                    &serde_json::to_value(evaluation)?,
                )
            ),
            None => print!("{}", schemagraph_export::review::to_markdown(&report)),
        },
        ReviewOutputFormat::Agent => {
            let policy = evaluation.as_ref().map(serde_json::to_value).transpose()?;
            print!(
                "{}",
                schemagraph_export::agent::review(&report, policy.as_ref())
            );
        }
        ReviewOutputFormat::Json => {
            let value = match &evaluation {
                Some(evaluation) => schemagraph_export::review::to_value_with_policy(
                    &report,
                    serde_json::to_value(evaluation)?,
                ),
                None => schemagraph_export::review::to_value(&report),
            };
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        ReviewOutputFormat::Sarif => {
            let evaluation = evaluation
                .as_ref()
                .context("SARIF output requires review evaluation")?;
            let annotations = evaluation
                .findings
                .iter()
                .map(|finding| schemagraph_export::sarif::FindingAnnotation {
                    id: finding.id.clone(),
                    kind: finding.change.clone(),
                    fingerprint: finding.fingerprint.clone(),
                    level: finding.severity.sarif_level().into(),
                    baseline_state: match finding.baseline_state {
                        review_policy::BaselineState::New => "new".into(),
                        review_policy::BaselineState::Existing => "unchanged".into(),
                    },
                    before: finding.before.clone(),
                    after: finding.after.clone(),
                    suppression: finding.waiver.as_ref().map(|waiver| {
                        schemagraph_export::sarif::Suppression {
                            kind: "external".into(),
                            justification: format!(
                                "{} (expires {})",
                                waiver.reason, waiver.expires
                            ),
                        }
                    }),
                })
                .collect::<Vec<_>>();
            let policy = serde_json::to_value(evaluation)?;
            let value =
                schemagraph_export::sarif::to_value_with_policy(&report, &annotations, &policy);
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
    }

    let suppression_safety_gap = (baseline.is_some()
        || policy
            .as_ref()
            .is_some_and(review_policy::Policy::has_waivers))
        && report_has_safety_gap(&report);
    let review_required = evaluation
        .as_ref()
        .map(|evaluation| evaluation.strict_unsuppressed_review_required)
        .unwrap_or(report.review_required);
    if suppression_safety_gap
        || (strict && !report.comparison_notes.is_empty())
        || (require_complete && (report.analysis_partial || report.truncated || !report.complete))
    {
        Ok(2)
    } else if (strict
        && policy_path.is_some()
        && evaluation
            .as_ref()
            .is_some_and(|evaluation| evaluation.failed))
        || (strict && policy_path.is_none() && review_required > 0)
    {
        Ok(1)
    } else {
        Ok(0)
    }
}

fn report_has_safety_gap(report: &schemagraph_analysis::review::ReviewReport) -> bool {
    !report.comparison_notes.is_empty()
        || report.analysis_partial
        || report.truncated
        || !report.complete
}

/// 테스트가 구조 상세 작업량을 시간 대신 횟수로 확인하게 한다.
///
/// 이차 시간 회귀는 작은 입력에서 시간으로 잡히지 않고, 큰 입력의 시간 단언은 공유
/// 기계에서 불안정하다. 테스트마다 스레드가 따로라 thread_local이면 서로 섞이지 않는다.
#[cfg(test)]
mod work {
    use std::cell::Cell;

    thread_local! {
        static VISITED: Cell<usize> = const { Cell::new(0) };
    }

    /// 구조 상세를 찾으며 들여다본 문서 항목(object·routine) 수를 더한다.
    pub(super) fn visited(count: usize) {
        VISITED.with(|visited| visited.set(visited.get() + count));
    }

    /// 지금까지 센 문서 항목 방문 수를 돌려주고 0으로 되돌린다.
    pub(super) fn take_visited() -> usize {
        VISITED.with(Cell::take)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 테이블 `tables`개와 signature 있는 함수 `functions`개를 담은 스키마 하나.
    fn bulk_document(tables: usize, functions: usize) -> source::CatalogDocument {
        let objects: Vec<_> = (0..tables)
            .map(|t| json!({"name":format!("t{t}"),"kind":"table","columns":[{"name":"id","data_type":"integer","nullable":false,"ordinal":1,"pk_position":1}],"constraints":[],"indexes":[],"triggers":[]}))
            .collect();
        let routines: Vec<_> = (0..functions)
            .map(|f| json!({"name":format!("f{f}"),"kind":"function","signature":"integer","language":"sql","body":"SELECT 1"}))
            .collect();
        serde_json::from_value(json!({
            "version":1,"reader":"test","dialect":"postgres","limitations":[],
            "schemas":[{"name":"app","objects":objects,"routines":routines}]
        }))
        .unwrap()
    }

    #[test]
    fn structure_details_follow_the_graph_vertex_ids() {
        // 같은 id의 객체와 routine, `@kind` 분리 id, overload, 패키지 멤버, 알 수 없는 kind,
        // 같은 이름의 스키마 두 개, escape가 필요한 이름을 한 문서에 섞는다.
        let document: source::CatalogDocument = serde_json::from_value(json!({
            "version": 1, "reader": "test", "dialect": "oracle", "limitations": [],
            "schemas": [
                {"name": "s", "objects": [
                    {"name": "f", "kind": "table", "columns": [{"name":"id","data_type":"integer","nullable":false,"ordinal":1,"pk_position":1}], "constraints": [], "indexes": [{"name":"f_idx","unique":true,"columns":["id"]}], "triggers": [{"name":"f_trg","body":"BEGIN NULL; END;"}]},
                    {"name": "v", "kind": "view", "columns": [], "constraints": [], "indexes": [], "triggers": [], "body": "SELECT 1"},
                    {"name": "a.b", "kind": "table", "columns": [], "constraints": [], "indexes": [], "triggers": []}
                ], "routines": [
                    {"name": "f", "kind": "function", "language": "sql", "body": "SELECT 1"},
                    {"name": "f", "kind": "function", "signature": "integer", "language": "sql", "body": "SELECT 2"},
                    {"name": "f", "kind": "procedure", "language": "plsql", "body": "BEGIN NULL; END;"},
                    {"name": "pkg", "kind": "package", "language": "plsql"},
                    {"name": "m", "kind": "procedure", "member_of": "pkg", "language": "plsql", "body": "BEGIN NULL; END;"},
                    {"name": "agg", "kind": "aggregate", "language": "sql"},
                    {"name": "dup", "kind": "function", "language": "sql", "body": "SELECT 3"},
                    {"name": "dup", "kind": "function", "language": "plpgsql", "body": "SELECT 4"}
                ]},
                {"name": "s", "objects": [
                    {"name": "late", "kind": "table", "columns": [], "constraints": [], "indexes": [], "triggers": []},
                    {"name": "dup", "kind": "table", "columns": [], "constraints": [], "indexes": [], "triggers": []}
                ], "routines": [
                    {"name": "f", "kind": "function", "language": "plpgsql", "body": "SELECT 5"}
                ]},
                {"name": "o", "objects": [
                    {"name": "f", "kind": "table", "columns": [], "constraints": [], "indexes": [], "triggers": []}
                ], "routines": []}
            ]
        }))
        .unwrap();
        let graph = super::super::analyze_document(&document, false);
        let structures = Structures::new(&document);
        // 색인의 id는 모두 그래프의 정점이고, 정점의 종류가 항목의 종류와 같다.
        for (id, IdentifiedItem { item, .. }) in structure_entries(&document) {
            let vertex = graph.vertex(&VertexId::from_raw(&id)).unwrap();
            let kind = match item {
                DocumentItem::Object(object) => match object.kind.as_str() {
                    "view" => VertexKind::View,
                    _ => VertexKind::Table,
                },
                DocumentItem::Routine(routine) => match routine.kind.as_str() {
                    "procedure" => VertexKind::Procedure,
                    "package" => VertexKind::Package,
                    _ => VertexKind::Function,
                },
            };
            assert_eq!(vertex.kind, kind, "{id}");
        }
        for id in ["s.nope", "", "s.f@table", "o.f@function", "s.agg@aggregate"] {
            assert_eq!(structures.detail(&graph, id), json!({"id": id}));
        }
        // 객체가 같은 id의 routine보다, 앞 스키마의 항목이 뒤 스키마의 항목보다 먼저다.
        assert_eq!(structures.detail(&graph, "s.f")["kind"], "table");
        assert_eq!(structures.detail(&graph, "s.f@function")["language"], "sql");
        assert_eq!(structures.detail(&graph, "s.dup")["language"], "sql");
        assert_eq!(structures.detail(&graph, "s.agg")["kind"], "aggregate");
        assert_eq!(
            structures.detail(&graph, "s.f@procedure")["language"],
            "plsql"
        );
    }

    #[test]
    fn bulk_added_and_removed_structure_details_visit_each_document_entry_once() {
        let (empty, full) = (bulk_document(0, 0), bulk_document(200, 50));
        for (old, new) in [(&empty, &full), (&full, &empty)] {
            let before = super::super::analyze_document(old, false);
            let after = super::super::analyze_document(new, false);
            let mut changes = Changes::new((old, &before), (new, &after), vec![]);
            work::take_visited();
            changes
                .collect(&source::diff::diff_documents(old, new))
                .unwrap();
            let visited = work::take_visited();
            assert_eq!(changes.items.len(), 250, "{:?}", changes.notes);
            assert!(changes
                .items
                .iter()
                .all(|change| changes.details[change]["change"]["kind"].is_string()));
            // 항목마다 문서를 처음부터 훑으면 변경 수 × 객체 수가 된다.
            assert!(
                visited <= 250,
                "visited {visited} document entries for 250 changes"
            );
        }
    }
    #[test]
    fn catalog_dependency_changes_preserve_overloaded_source_identity() {
        let old:source::CatalogDocument=serde_json::from_value(serde_json::json!({"version":1,"reader":"test","dialect":"postgres","limitations":[],"schemas":[{"name":"app","objects":[{"name":"t","kind":"table","columns":[],"constraints":[],"indexes":[],"triggers":[]}],"routines":[{"name":"f","kind":"function","signature":"integer","language":"sql","body":"SELECT 1"}]}]})).unwrap();
        let mut new = old.clone();
        new.dependencies.push(serde_json::from_value(serde_json::json!({"source":{"schema":"app","name":"f","signature":"integer","kind":"function"},"target":{"schema":"app","name":"t","kind":"table"},"catalog":"pg_depend","dependency_type":"n"})).unwrap());
        let before = super::super::analyze_document(&old, false);
        let after = super::super::analyze_document(&new, false);
        let mut changes = Changes::new((&old, &before), (&new, &after), vec![]);
        changes
            .collect(&source::diff::diff_documents(&old, &new))
            .unwrap();
        assert!(changes.notes.is_empty(), "{:?}", changes.notes);
        assert!(changes
            .items
            .iter()
            .any(|change| change.id.as_str() == "app.f(integer)"
                && change.kind == "catalog-dependencies-changed"));
    }

    #[test]
    fn structural_change_details_make_none_before_after_fingerprints_specific() {
        let old: source::CatalogDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reader": "test",
            "dialect": "sqlite",
            "limitations": [],
            "schemas": [{"name":"app","objects":[{"name":"users","kind":"table","columns":[{"name":"id","data_type":"integer","nullable":false,"ordinal":1,"pk_position":1},{"name":"name","data_type":"text","nullable":true,"ordinal":2,"pk_position":0}],"constraints":[{"name":"users_unique","kind":"unique","columns":["id"]}],"indexes":[{"name":"users_idx","unique":false,"columns":["id"],"usage":{"since":"2026-01-01","reads":1,"writes":2}}],"triggers":[{"name":"users_trigger","body":"BEGIN SELECT 1; END"}]}],"routines":[]}]
        }))
        .unwrap();
        let new: source::CatalogDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reader": "test",
            "dialect": "sqlite",
            "limitations": [],
            "schemas": [{"name":"app","objects":[{"name":"users","kind":"table","columns":[{"name":"id","data_type":"integer","nullable":false,"ordinal":1,"pk_position":1},{"name":"name","data_type":"text","nullable":true,"ordinal":2,"pk_position":0}],"constraints":[{"name":"users_unique","kind":"unique","columns":["name"]}],"indexes":[{"name":"users_idx","unique":false,"columns":["name"],"usage":{"since":"2026-02-01","reads":999,"writes":888}}],"triggers":[{"name":"users_trigger","body":"BEGIN SELECT 2; END"}]}],"routines":[]}]
        }))
        .unwrap();
        let before = super::super::analyze_document(&old, false);
        let after = super::super::analyze_document(&new, false);
        let mut changes = Changes::new((&old, &before), (&new, &after), vec![]);
        changes
            .collect(&source::diff::diff_documents(&old, &new))
            .unwrap();
        let change = changes
            .items
            .iter()
            .find(|change| change.kind == "indexes-changed")
            .unwrap();
        assert!(change.before.is_none() && change.after.is_none());
        let detail = &changes.details.get(change).unwrap()["change"];
        assert!(detail["changed"][0]["old"].get("usage").is_none());
        assert!(detail["changed"][0]["new"].get("usage").is_none());
        let first = review_policy::fingerprint(change, Some(detail), &old, &new);
        let mut changed_detail = detail.clone();
        changed_detail["changed"][0]["new"]["columns"] = serde_json::json!(["email"]);
        let second = review_policy::fingerprint(change, Some(&changed_detail), &old, &new);
        assert_ne!(first, second);
        for kind in ["constraints-changed", "triggers-changed"] {
            let structural = changes.items.iter().find(|item| item.kind == kind).unwrap();
            let structural_detail = &changes.details.get(structural).unwrap()["change"];
            assert!(structural_detail.get("usage").is_none());
        }
    }

    #[test]
    fn a_foreign_key_that_shares_its_name_is_reviewed_on_its_own() {
        // MariaDB는 한 테이블에서 UNIQUE와 FK가 같은 이름을 쓸 수 있다.
        let document = |foreign_key: Option<&str>| -> source::CatalogDocument {
            let mut constraints =
                vec![serde_json::json!({"name":"dup","kind":"unique","columns":["a"]})];
            constraints.extend(foreign_key.map(|table| {
                serde_json::json!({"name":"dup","kind":"fk","columns":["a"],
                    "referenced":{"table":table,"columns":["id"]}})
            }));
            let table = |name: &str, column: &str, constraints: serde_json::Value| {
                serde_json::json!({"name":name,"kind":"table","columns":[{"name":column,
                    "data_type":"int","nullable":false,"ordinal":1,"pk_position":0}],
                    "constraints":constraints,"indexes":[],"triggers":[]})
            };
            serde_json::from_value(serde_json::json!({
                "version":1, "reader":"test", "dialect":"mysql", "limitations":[],
                "schemas":[{"name":"app","routines":[],"objects":[
                    table("p", "id", serde_json::json!([])),
                    table("q", "id", serde_json::json!([])),
                    table("t", "a", constraints.into())
                ]}]
            }))
            .unwrap()
        };
        let review = |old: &source::CatalogDocument, new: &source::CatalogDocument| {
            let before = super::super::analyze_document(old, false);
            let after = super::super::analyze_document(new, false);
            let mut changes = Changes::new((old, &before), (new, &after), vec![]);
            changes
                .collect(&source::diff::diff_documents(old, new))
                .unwrap();
            let change = changes
                .items
                .iter()
                .find(|change| change.kind == "constraints-changed")
                .map(|change| changes.details[change]["change"].clone());
            change.unwrap_or_default()
        };
        let dropped = review(&document(Some("p")), &document(None));
        assert_eq!(dropped["removed"][0]["kind"], "fk", "{dropped}");
        assert_eq!(dropped["changed"], serde_json::json!([]));
        let retargeted = review(&document(Some("p")), &document(Some("q")));
        assert_eq!(retargeted["changed"][0]["name"], "dup", "{retargeted}");
        assert_eq!(retargeted["changed"][0]["old"]["referenced"]["table"], "p");
        assert_eq!(retargeted["changed"][0]["new"]["referenced"]["table"], "q");
        assert!(review(&document(Some("p")), &document(Some("p"))).is_null());
    }

    #[test]
    fn dependency_fingerprint_keeps_all_sources_and_change_directions() {
        let mut old: source::CatalogDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reader": "test",
            "dialect": "postgres",
            "limitations": [],
            "schemas": [{"name":"app","objects":[
                {"name":"t","kind":"table","columns":[],"constraints":[],"indexes":[],"triggers":[]},
                {"name":"u","kind":"table","columns":[],"constraints":[],"indexes":[],"triggers":[]},
                {"name":"v","kind":"table","columns":[],"constraints":[],"indexes":[],"triggers":[]}
            ],"routines":[{"name":"f","kind":"function","signature":"integer","language":"sql","body":"SELECT 1"}]}]
        }))
        .unwrap();
        let dependency = |target: &str| {
            serde_json::from_value(serde_json::json!({
                "source":{"schema":"app","name":"f","signature":"integer","kind":"function"},
                "target":{"schema":"app","name":target,"kind":"table"},
                "catalog":"pg_depend","dependency_type":"n"
            }))
            .unwrap()
        };
        old.dependencies = vec![dependency("t"), dependency("u")];
        let mut new = old.clone();
        new.dependencies = vec![dependency("t"), dependency("v")];
        let before = super::super::analyze_document(&old, false);
        let after = super::super::analyze_document(&new, false);
        let mut changes = Changes::new((&old, &before), (&new, &after), vec![]);
        changes
            .collect(&source::diff::diff_documents(&old, &new))
            .unwrap();
        let change = changes
            .items
            .iter()
            .find(|change| change.kind == "catalog-dependencies-changed")
            .unwrap();
        let detail = &changes.details.get(change).unwrap()["change"];
        assert_eq!(detail["added"].as_array().unwrap().len(), 1);
        assert_eq!(detail["removed"].as_array().unwrap().len(), 1);
        let forward = review_policy::fingerprint(change, Some(detail), &old, &new);
        let reverse = json!({
            "added": detail["removed"].clone(),
            "removed": detail["added"].clone(),
        });
        assert_ne!(
            forward,
            review_policy::fingerprint(change, Some(&reverse), &old, &new)
        );
    }

    #[test]
    fn added_objects_and_routines_use_structure_details_without_usage() {
        let old: source::CatalogDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reader": "test",
            "dialect": "sqlite",
            "limitations": [],
            "schemas": [{"name":"app","objects":[],"routines":[]}]
        }))
        .unwrap();
        let new: source::CatalogDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reader": "test",
            "dialect": "sqlite",
            "limitations": [],
            "schemas": [{"name":"app","objects":[{"name":"users","kind":"table","columns":[{"name":"id","data_type":"integer","nullable":false,"ordinal":1,"pk_position":1}],"constraints":[],"indexes":[{"name":"users_idx","unique":false,"columns":["id"],"usage":{"since":"2026-01-01","reads":4,"writes":5}}],"triggers":[]}],"routines":[{"name":"f","kind":"function","signature":"integer","language":"sql","body":"SELECT 1"}]}]
        }))
        .unwrap();
        let before = super::super::analyze_document(&old, false);
        let after = super::super::analyze_document(&new, false);
        let mut changes = Changes::new((&old, &before), (&new, &after), vec![]);
        changes
            .collect(&source::diff::diff_documents(&old, &new))
            .unwrap();
        let object = changes
            .items
            .iter()
            .find(|change| change.id.as_str() == "app.users")
            .unwrap();
        let object_detail = &changes.details.get(object).unwrap()["change"];
        assert_eq!(object_detail["columns"].as_array().unwrap().len(), 1);
        assert!(object_detail["indexes"][0].get("usage").is_none());
        let routine = changes
            .items
            .iter()
            .find(|change| change.id.as_str() == "app.f(integer)")
            .unwrap();
        assert!(changes.details.get(routine).unwrap()["change"]["bodyHash"].is_string());
    }

    #[test]
    fn routine_definition_detail_preserves_kind_and_language_changes() {
        let old: source::CatalogDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reader": "test",
            "dialect": "sqlite",
            "limitations": [],
            "schemas": [{"name":"app","objects":[],"routines":[{"name":"f","kind":"function","signature":"integer","language":"sql","body":"SELECT 1"}]}]
        }))
        .unwrap();
        let new: source::CatalogDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reader": "test",
            "dialect": "sqlite",
            "limitations": [],
            "schemas": [{"name":"app","objects":[],"routines":[{"name":"f","kind":"function","signature":"integer","language":"plpgsql","body":"SELECT 1"}]}]
        }))
        .unwrap();
        let before = super::super::analyze_document(&old, false);
        let after = super::super::analyze_document(&new, false);
        let mut changes = Changes::new((&old, &before), (&new, &after), vec![]);
        changes
            .collect(&source::diff::diff_documents(&old, &new))
            .unwrap();
        let change = changes
            .items
            .iter()
            .find(|change| change.kind == "definition-changed")
            .unwrap();
        let detail = &changes.details.get(change).unwrap()["change"];
        assert_eq!(detail["language"]["old"], "sql");
        assert_eq!(detail["language"]["new"], "plpgsql");
    }
}
