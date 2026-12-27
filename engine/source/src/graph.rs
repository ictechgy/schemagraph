//! CatalogDocument → Graph 변환.
//!
//! 여기서 하는 일은 오직 카탈로그 사실의 그래프화다. 이름 해석(스키마 미상
//! 참조 등)은 정직하게 처리하고, 못 보는 것은 limitations로 넘긴다 —
//! 추측으로 간선을 만들지 않는다.

use schemagraph_core::{
    ColumnMetadata, Edge, EdgeKind, Evidence, EvidenceLayer, ForeignKeyMetadata, Graph,
    IndexMetadata, SchemaMetadata, Usage, Vertex, VertexId, VertexKind,
};
use std::collections::BTreeMap;

use crate::document::*;
use crate::names::{constraint_suffix, object_ids, object_kind, CatalogNames, Found, NamedObject};

/// document를 그래프로 바꾼다. document의 limitations를 그대로 계승한다.
pub fn document_to_graph(doc: &CatalogDocument) -> Graph {
    let mut g = Graph::new();
    for l in &doc.limitations {
        g.add_limitation(l.clone());
    }
    build_schemas(&mut g, doc);
    // 같은 테이블 쌍·컬럼 쌍의 FK가 여럿이면 같은 키의 간선이 반복되므로, 모든 스키마의
    // FK 간선을 모아 add_edges로 근거를 키마다 한 번에 합친다.
    let names = CatalogNames::new(doc);
    let mut declared = Vec::new();
    for schema in &doc.schemas {
        collect_foreign_key_edges(&mut g, &names, schema, &mut declared);
        collect_type_edges(&mut g, &names, schema, &mut declared);
    }
    g.add_edges(declared);
    attach_schema_metadata(&mut g, &names, doc);
    crate::dependencies::apply(&mut g, doc);
    g
}

/// document의 정점과 소유(Contains)·발화(Fires) 간선만 만든다.
///
/// routine id의 `@kind` 분리처럼 reader가 부여한 정점 id만 필요한 호출자(document diff)가
/// FK 간선·스키마 메타데이터·카탈로그 의존성 해석까지 다시 하지 않게 한다. 정점은 스키마를
/// 만드는 단계에서만 생기므로 정점 집합은 [`document_to_graph`]와 같다.
pub(crate) fn document_vertices(doc: &CatalogDocument) -> Graph {
    let mut g = Graph::new();
    build_schemas(&mut g, doc);
    g
}

/// 문서의 스키마마다 정점과 소유 간선을 만든다. 패키지 색인은 문서 전체가 공유한다.
fn build_schemas(g: &mut Graph, doc: &CatalogDocument) {
    let mut packages = PackageIndex::default();
    for schema in &doc.schemas {
        build_schema(g, schema, &mut packages);
    }
}

/// 새 reader가 명시한 메타데이터만 실제 graph 정점으로 정규화한다.
fn attach_schema_metadata(graph: &mut Graph, names: &CatalogNames<'_>, doc: &CatalogDocument) {
    if doc.context.is_none()
        && !doc.schemas.iter().any(|schema| {
            schema
                .objects
                .iter()
                .flat_map(|object| &object.indexes)
                .any(|index| index.definition_complete.is_some() || index.predicate.is_some())
                || schema
                    .objects
                    .iter()
                    .any(|object| object.columns.iter().any(|column| column.pk_position > 0))
        })
    {
        return;
    }
    let mut metadata = SchemaMetadata::default();
    for schema in &doc.schemas {
        for (object, table) in schema.objects.iter().zip(object_ids(schema)) {
            let primary_key = declared_primary_key(object);
            for column in &object.columns {
                if let Some(id) = member_id(graph, &table, &column.name, VertexKind::Column) {
                    metadata.columns.insert(
                        id,
                        ColumnMetadata {
                            data_type: column.data_type.clone(),
                            nullable: column.nullable,
                            ordinal: column.ordinal,
                            pk_position: pk_position(names, column, primary_key),
                        },
                    );
                }
            }
            for index in &object.indexes {
                let Some(index_id) = member_id(graph, &table, &index.name, VertexKind::Index)
                else {
                    continue;
                };
                let columns = index
                    .columns
                    .iter()
                    .filter_map(|name| names.column(graph, &table, name))
                    .collect::<Vec<_>>();
                let complete = index.definition_complete == Some(true)
                    && columns.len() == index.columns.len()
                    && columns.iter().all(|column| {
                        graph
                            .vertex(column)
                            .is_some_and(|vertex| vertex.kind == VertexKind::Column)
                    });
                metadata.indexes.insert(
                    index_id,
                    IndexMetadata {
                        table: table.clone(),
                        columns,
                        unique: index.unique,
                        has_predicate: index.has_predicate == Some(true)
                            || index.predicate.is_some(),
                        complete,
                    },
                );
            }
            for constraint in object
                .constraints
                .iter()
                .filter(|constraint| constraint.kind == "fk")
            {
                let Some(constraint_id) = constraint_id(graph, object, &table, constraint) else {
                    continue;
                };
                let resolved = resolve_foreign_key(graph, names, &schema.name, &table, constraint);
                let columns = resolved.local.into_iter().flatten().collect::<Vec<_>>();
                let expected_targets = resolved.remote.len();
                let target_columns = resolved
                    .remote
                    .into_iter()
                    .filter_map(|(_, id)| id)
                    .collect::<Vec<_>>();
                let target_table = match resolved.target {
                    Some(Found::One(target)) => Some(target.id.clone()),
                    _ => None,
                };
                let complete = doc
                    .context
                    .as_ref()
                    .is_some_and(|context| context.catalog_complete)
                    && !columns.is_empty()
                    && columns.len() == constraint.columns.len()
                    && columns.iter().all(|column| {
                        graph
                            .vertex(column)
                            .is_some_and(|vertex| vertex.kind == VertexKind::Column)
                    })
                    && target_table.is_some()
                    && target_columns.len() == expected_targets
                    && target_columns.len() == columns.len()
                    && target_columns.iter().all(|column| {
                        graph
                            .vertex(column)
                            .is_some_and(|vertex| vertex.kind == VertexKind::Column)
                    });
                metadata.foreign_keys.insert(
                    constraint_id,
                    ForeignKeyMetadata {
                        table: table.clone(),
                        columns,
                        target_table,
                        target_columns,
                        complete,
                    },
                );
            }
        }
    }
    metadata.catalog_complete = doc
        .context
        .as_ref()
        .is_some_and(|context| context.catalog_complete);
    graph.set_schema_metadata(metadata);
}

/// 이름을 실제 정점에 맞춰 본 FK 하나. 간선과 메타데이터가 같은 해석을 쓴다.
struct ResolvedForeignKey<'n, 'a> {
    /// 참조 정보가 없는 제약이면 None이다.
    target: Option<Found<&'n NamedObject<'a>>>,
    /// 제약 컬럼 순서대로, 찾지 못한 컬럼은 None이다.
    local: Vec<Option<VertexId>>,
    /// 대상 컬럼 이름과 정점. `local`과 같은 순서로 짝을 이룬다.
    remote: Vec<(String, Option<VertexId>)>,
}

fn resolve_foreign_key<'n, 'a>(
    graph: &Graph,
    names: &'n CatalogNames<'a>,
    schema: &str,
    table: &VertexId,
    constraint: &ConstraintDoc,
) -> ResolvedForeignKey<'n, 'a> {
    let local = constraint
        .columns
        .iter()
        .map(|name| names.column(graph, table, name))
        .collect();
    let Some(reference) = &constraint.referenced else {
        return ResolvedForeignKey {
            target: None,
            local,
            remote: Vec::new(),
        };
    };
    // 대상 스키마를 적지 않은 행은 같은 스키마를 가리킨다 — SQLite FK는 다른 스키마를 가리킬 수 없다.
    let target_schema = reference.schema.as_deref().unwrap_or(schema);
    let target = names.relation(target_schema, &reference.table);
    let entry = match &target {
        Found::One(entry) => Some(*entry),
        Found::Missing | Found::Ambiguous(_) => None,
    };
    let remote = referenced_column_names(names, entry, reference)
        .into_iter()
        .map(|name| {
            let id = entry.and_then(|entry| names.column(graph, &entry.id, &name));
            (name, id)
        })
        .collect();
    ResolvedForeignKey {
        target: Some(target),
        local,
        remote,
    }
}

/// FK가 가리키는 대상 컬럼 이름이다.
///
/// 대상 컬럼을 생략한 참조(`REFERENCES parent`)는 SQL 규칙대로 대상 테이블의
/// PK 키 순서를 쓴다. SQLite 수집기는 이 경우 빈 이름을 옮기므로, 이름이 모두
/// 비었을 때만 PK로 해석한다. 대상 테이블이나 PK를 모르면 빈 목록이다.
fn referenced_column_names(
    names: &CatalogNames<'_>,
    target: Option<&NamedObject<'_>>,
    reference: &ReferencedDoc,
) -> Vec<String> {
    if reference.columns.iter().any(|name| !name.is_empty()) {
        return reference.columns.clone();
    }
    let Some(NamedObject { object, .. }) = target else {
        return Vec::new();
    };
    let primary_key = declared_primary_key(object);
    let mut keyed: Vec<_> = object
        .columns
        .iter()
        .map(|column| (pk_position(names, column, primary_key), column.name.clone()))
        .filter(|(position, _)| *position > 0)
        .collect();
    keyed.sort();
    keyed.into_iter().map(|(_, name)| name).collect()
}

/// 컬럼의 PK 위치를 정하는 근거가 될 PK 제약이다.
///
/// 생산자가 `pk_position`을 하나라도 채웠으면 그 값을 믿고 `None`이다. 모두 0인데
/// PK 제약이 있으면 제약의 키 순서를 쓴다 — 옛 PostgreSQL 수집기처럼 위치를 빠뜨린
/// 문서도 "PK 없음"으로 오판하지 않게 판정 권위인 엔진에서 한 번 더 보정한다.
fn declared_primary_key(object: &ObjectDoc) -> Option<&ConstraintDoc> {
    if object.columns.iter().any(|column| column.pk_position > 0) {
        return None;
    }
    object
        .constraints
        .iter()
        .find(|constraint| constraint.kind == "pk")
}

/// 문서 값 또는 PK 제약 키 순서에서 컬럼의 1-based PK 위치를 구한다.
fn pk_position(
    names: &CatalogNames<'_>,
    column: &ColumnDoc,
    primary_key: Option<&ConstraintDoc>,
) -> u32 {
    primary_key
        .and_then(|constraint| {
            constraint
                .columns
                .iter()
                .position(|name| names.same_column(name, &column.name))
        })
        .map_or(column.pk_position, |index| index as u32 + 1)
}

fn member_id(graph: &Graph, table: &VertexId, name: &str, kind: VertexKind) -> Option<VertexId> {
    graph
        .outgoing(table)
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Contains)
        .filter_map(|edge| graph.vertex(&edge.to))
        .find(|vertex| vertex.name == name && vertex.kind == kind)
        .map(|vertex| vertex.id.clone())
}

/// 제약의 정점. 이름이 같은 다른 제약이 있으면 [`constraint_suffix`]로 갈라진 id다.
fn constraint_id(
    graph: &Graph,
    object: &ObjectDoc,
    table: &VertexId,
    constraint: &ConstraintDoc,
) -> Option<VertexId> {
    let base = member_base(table, &constraint.name);
    let candidates = match constraint_suffix(object, constraint) {
        Some(suffix) => vec![split_id(&base, &suffix)],
        None => vec![base.clone(), split_id(&base, "constraint")],
    };
    candidates.into_iter().find(|id| {
        graph
            .vertex(id)
            .is_some_and(|vertex| vertex.kind == VertexKind::Constraint)
    })
}

/// 멤버의 기본 id. 갈라진 객체의 멤버도 그 id 아래(`t@type.c`)에 두어 테이블 `t`의 컬럼과 섞이지 않게 한다.
/// 한 부분 id는 이름 하나를 escape한 것이라 `VertexId::member`와 같은 표기가 된다.
fn member_base(object: &VertexId, name: &str) -> VertexId {
    VertexId::from_raw(&format!("{object}.{}", VertexId::schema(name)))
}

/// 이름이 겹친 정점을 가르는 `기본id@종류`. `@`는 SQL 식별자에 못 쓰는 문자라 추가 충돌이 거의 없다.
fn split_id(base: &VertexId, kind: &str) -> VertexId {
    VertexId::from_raw(&format!("{base}@{kind}"))
}

fn build_schema(g: &mut Graph, schema: &SchemaDoc, packages: &mut PackageIndex) {
    let schema_id = VertexId::schema(&schema.name);
    g.add_vertex(Vertex {
        id: schema_id.clone(),
        kind: VertexKind::Schema,
        name: schema.name.clone(),
        schema: schema.name.clone(),
    });

    for (obj, obj_id) in schema.objects.iter().zip(object_ids(schema)) {
        let base = VertexId::object(&schema.name, &obj.name);
        let (kind, suffix) = object_kind(&obj.kind);
        if obj_id != base {
            g.add_limitation(format!(
                "object id collision: {base} is already taken by another kind; the {suffix} vertex is split into {obj_id}"
            ));
        }
        if g.vertex(&obj_id).is_some() {
            g.add_limitation(format!(
                "object name duplicate: {obj_id} is listed more than once as a {suffix}; the vertices are merged"
            ));
        }
        g.add_vertex(Vertex {
            id: obj_id.clone(),
            kind,
            name: obj.name.clone(),
            schema: schema.name.clone(),
        });
        g.add_edge(contains(&schema_id, &obj_id));
        if let Some(u) = &obj.usage {
            g.set_usage(obj_id.clone(), to_usage(u));
        }

        for col in &obj.columns {
            add_member(g, &obj_id, &schema.name, &col.name, VertexKind::Column);
        }

        // 기본 id의 주인을 먼저 넣어 문서의 제약 순서가 id를 바꾸지 않게 한다.
        let mut split = Vec::new();
        for con in &obj.constraints {
            match constraint_suffix(obj, con) {
                Some(suffix) => split.push((con, suffix)),
                None => {
                    add_member(g, &obj_id, &schema.name, &con.name, VertexKind::Constraint);
                }
            }
        }
        for (con, suffix) in split {
            let base = member_base(&obj_id, &con.name);
            let id = split_id(&base, &suffix);
            let shared = if suffix == con.kind {
                "more than one kind of constraint".to_owned()
            } else {
                format!("more than one {} constraint", con.kind)
            };
            g.add_limitation(format!(
                "member id collision: {base} names {shared}; the {} constraint is split into {id}",
                con.kind
            ));
            insert_member(
                g,
                &obj_id,
                &schema.name,
                &con.name,
                VertexKind::Constraint,
                &id,
            );
        }

        for idx in &obj.indexes {
            if let Some(idx_id) = add_member(g, &obj_id, &schema.name, &idx.name, VertexKind::Index)
            {
                if let Some(u) = &idx.usage {
                    g.set_usage(idx_id, to_usage(u));
                }
            }
        }

        for trg in &obj.triggers {
            let Some(trg_id) = add_member(g, &obj_id, &schema.name, &trg.name, VertexKind::Trigger)
            else {
                continue;
            };
            // 발화 대상은 카탈로그가 알려준 사실 — 몸체 파싱 없이도 fires를 둘 수 있다.
            g.add_edge(Edge {
                from: trg_id,
                to: obj_id.clone(),
                kind: EdgeKind::Fires,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::Catalog,
                    detail: format!("trigger {} on {}", trg.name, obj.name),
                }],
            });
        }
    }

    // 멤버는 두 번째 패스에서 만든다 — 정렬상 멤버가 부모 패키지보다
    // 먼저 오면 find_package가 실패해 스키마 직속으로 잘못 귀속된다.
    // 이름이 같은 루틴의 기본 id와 멤버의 부모가 문서의 배열 순서에 달리지 않게 종류와 이름으로 정렬한다.
    // 패키지인 멤버는 다른 멤버의 부모가 될 수 있어 멤버 가운데 맨 앞에 둔다.
    let mut routines: Vec<_> = schema
        .routines
        .iter()
        .map(|routine| {
            let (rank, kind) = match routine.kind.as_str() {
                "procedure" => (1, VertexKind::Procedure),
                "package" => (2, VertexKind::Package),
                "query" => (3, VertexKind::Query),
                _ => (0, VertexKind::Function),
            };
            let rank = match (&routine.member_of, kind) {
                (Some(_), VertexKind::Package) => 0,
                (Some(_), _) => rank + 1,
                (None, _) => rank,
            };
            let order = (
                routine.member_of.as_deref(),
                routine.name.as_str(),
                routine.signature.as_deref(),
            );
            ((routine.member_of.is_some(), rank, order), kind, routine)
        })
        .collect();
    routines.sort_by_key(|(order, _, _)| *order);
    for (_, kind, routine) in routines {
        // 함수와 프로시저는 같은 이름을 공유할 수 있다(MySQL) — member와
        // 같은 규칙으로 충돌을 분리해 나중 정점이 조용히 드랍되지 않게 한다.
        let suffix = match kind {
            VertexKind::Procedure => "procedure",
            VertexKind::Package => "package",
            VertexKind::Query => "query",
            _ => "function",
        };
        if let Some(pkg) = &routine.member_of {
            // 패키지 멤버 — schema.pkg.member id로 패키지 아래에 둔다.
            // 스키마 직속 contains 대신 패키지→멤버 contains를 만든다.
            let Some(mem_id) = resolve_collision(
                g,
                VertexId::routine(
                    &schema.name,
                    Some(pkg),
                    &routine.name,
                    routine.signature.as_deref(),
                ),
                &routine.name,
                kind,
                suffix,
                "routine",
            ) else {
                continue;
            };
            g.add_vertex(Vertex {
                id: mem_id.clone(),
                kind,
                name: routine.name.clone(),
                schema: schema.name.clone(),
            });
            packages.register(g, &mem_id, kind);
            if let Some(u) = &routine.usage {
                g.set_usage(mem_id.clone(), to_usage(u));
            }
            match find_package(g, packages, &schema.name, pkg) {
                Some(pkg_id) => g.add_edge(contains(&pkg_id, &mem_id)),
                // 부모 패키지가 수확 안 됐으면 멤버를 버리지 않고 스키마
                // 직속으로 둔다 — 고립보다 귀속 없음이 덜 거짓이다.
                None => {
                    g.add_edge(contains(&schema_id, &mem_id));
                    g.add_limitation(format!(
                        "{}.{pkg}.{}: parent package vertex is missing from the catalog; \
                         placed directly under the schema",
                        schema.name, routine.name
                    ));
                }
            }
            continue;
        }
        let Some(rt_id) = resolve_collision(
            g,
            VertexId::routine(
                &schema.name,
                None,
                &routine.name,
                routine.signature.as_deref(),
            ),
            &routine.name,
            kind,
            suffix,
            "routine",
        ) else {
            continue;
        };
        g.add_vertex(Vertex {
            id: rt_id.clone(),
            kind,
            name: routine.name.clone(),
            schema: schema.name.clone(),
        });
        packages.register(g, &rt_id, kind);
        if let Some(u) = &routine.usage {
            g.set_usage(rt_id.clone(), to_usage(u));
        }
        g.add_edge(contains(&schema_id, &rt_id));
    }
}

/// 스키마 안의 패키지 정점을 찾는다 — 정확 id 우선, `@package` 분리본도 본다.
fn find_package(g: &Graph, packages: &PackageIndex, schema: &str, pkg: &str) -> Option<VertexId> {
    let exact = VertexId::object(schema, pkg);
    if g.vertex(&exact)
        .map(|v| v.kind == VertexKind::Package)
        .unwrap_or(false)
    {
        return Some(exact);
    }
    packages.find(schema, pkg)
}

/// 스키마·이름별 패키지 정점 중 id 순으로 첫 정점.
///
/// 정확한 id로 부모 패키지를 못 찾은 멤버(없는 패키지, `@package`로 분리된 패키지)마다
/// 정점 전체를 훑으면 멤버 × 정점이 된다. 결과를 (스키마, 패키지)별로 memo하면 서로 다른
/// 없는 패키지를 가리키는 멤버들은 여전히 훑고, 멤버 패스 중에 생기는 패키지(패키지인
/// 멤버)를 못 본다. 패키지 정점은 routine으로만 생기므로 routine 정점을 넣을 때마다
/// 등록해, id 순 첫 패키지를 고르던 선형 탐색과 늘 같은 답을 낸다.
#[derive(Default)]
struct PackageIndex(BTreeMap<String, BTreeMap<String, VertexId>>);

impl PackageIndex {
    /// 방금 넣은 `kind` routine 정점 `id`가 패키지면 그래프에 있는 그 정점을 등록한다 —
    /// 같은 이름이면 작은 id가 남는다. 대부분인 패키지 아닌 routine은 정점을 찾지 않는다.
    fn register(&mut self, g: &Graph, id: &VertexId, kind: VertexKind) {
        if kind != VertexKind::Package {
            return;
        }
        let Some(vertex) = g.vertex(id).filter(|v| v.kind == VertexKind::Package) else {
            return;
        };
        let by_name = self.0.entry(vertex.schema.clone()).or_default();
        let first = by_name
            .entry(vertex.name.clone())
            .or_insert_with(|| vertex.id.clone());
        if vertex.id < *first {
            *first = vertex.id.clone();
        }
    }

    /// 스키마 `schema`에서 이름이 `pkg`인 패키지 중 id 순으로 첫 정점.
    fn find(&self, schema: &str, pkg: &str) -> Option<VertexId> {
        self.0.get(schema)?.get(pkg).cloned()
    }
}

/// 스키마의 fk 제약을 object 레벨 + column 레벨 간선으로 풀어 `edges`에 모은다.
fn collect_foreign_key_edges(
    g: &mut Graph,
    names: &CatalogNames<'_>,
    schema: &SchemaDoc,
    edges: &mut Vec<Edge>,
) {
    for (object, object_id) in schema.objects.iter().zip(object_ids(schema)) {
        for constraint in object
            .constraints
            .iter()
            .filter(|constraint| constraint.kind == "fk")
        {
            build_fk_edges(g, names, schema, object, constraint, &object_id, edges);
        }
    }
}

/// fk 제약 하나의 간선을 `edges`에 더한다 — 대상 테이블이 없으면 limitation만 남긴다.
fn build_fk_edges(
    g: &mut Graph,
    names: &CatalogNames<'_>,
    schema: &SchemaDoc,
    obj: &ObjectDoc,
    con: &ConstraintDoc,
    obj_id: &VertexId,
    edges: &mut Vec<Edge>,
) {
    let Some(referenced) = &con.referenced else {
        return;
    };
    let resolved = resolve_foreign_key(g, names, &schema.name, obj_id, con);
    let target = match resolved.target {
        Some(Found::One(target)) => target,
        Some(Found::Ambiguous(count)) => {
            g.add_limitation(format!(
                "foreign key {}.{} -> {} matches {count} collected tables that differ only in letter case; no edge inferred",
                schema.name, obj.name, referenced.table
            ));
            return;
        }
        Some(Found::Missing) | None => {
            let target_schema = referenced.schema.as_deref().unwrap_or(&schema.name);
            g.add_limitation(format!(
                "foreign key {}.{} -> {} could not be resolved to a collected table; no edge inferred",
                schema.name,
                obj.name,
                VertexId::object(target_schema, &referenced.table)
            ));
            return;
        }
    };
    let remote_names: Vec<&str> = resolved
        .remote
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();

    edges.push(Edge {
        from: obj_id.clone(),
        to: target.id.clone(),
        kind: EdgeKind::References,
        evidence: vec![Evidence {
            layer: EvidenceLayer::Catalog,
            detail: format!(
                "fk {}: {}.{}({}) -> {}.{}({})",
                con.name,
                schema.name,
                obj.name,
                con.columns.join(","),
                target.schema,
                target.object.name,
                remote_names.join(",")
            ),
        }],
    });

    // 개수가 다르면 어느 컬럼끼리 짝인지 모른다. 앞에서부터 짝지으면 없는 참조를 사실로 만든다.
    if con.columns.len() != remote_names.len() {
        g.add_limitation(format!(
            "foreign key {} on {obj_id}: {} local column(s) but {} referenced column(s) are known; column edges omitted",
            con.name,
            con.columns.len(),
            remote_names.len()
        ));
        return;
    }
    let mut unknown = Vec::new();
    for ((local, local_id), (remote, remote_id)) in
        con.columns.iter().zip(resolved.local).zip(&resolved.remote)
    {
        if local_id.is_none() {
            unknown.push(format!("{}.{local}", obj.name));
        }
        if remote_id.is_none() {
            unknown.push(format!("{}.{remote}", target.object.name));
        }
        let (Some(from), Some(to)) = (local_id, remote_id.clone()) else {
            continue;
        };
        edges.push(Edge {
            from,
            to,
            kind: EdgeKind::References,
            evidence: vec![Evidence {
                layer: EvidenceLayer::Catalog,
                detail: format!("fk {}: {} -> {}", con.name, local, remote),
            }],
        });
    }
    if !unknown.is_empty() {
        g.add_limitation(format!(
            "foreign key {} on {obj_id}: column(s) {} are not in the collected columns; their column edges are omitted",
            con.name,
            unknown.join(", ")
        ));
    }
}

/// 컬럼의 `data_type`이 수집한 타입을 가리키면 타입 사용 간선을 모은다.
///
/// 카탈로그가 타입 이름을 알려준 사실이라 근거는 catalog다. 내장 타입은 정점이 없어 지나간다.
fn collect_type_edges(
    g: &mut Graph,
    names: &CatalogNames<'_>,
    schema: &SchemaDoc,
    edges: &mut Vec<Edge>,
) {
    for (object, object_id) in schema.objects.iter().zip(object_ids(schema)) {
        for column in &object.columns {
            let target = match names.data_type(&schema.name, &column.data_type) {
                Found::One(target) => target,
                Found::Missing => continue,
                Found::Ambiguous(count) => {
                    g.add_limitation(format!(
                        "column {object_id}.{} has type {}, which matches {count} collected types; no edge inferred",
                        column.name, column.data_type
                    ));
                    continue;
                }
            };
            let Some(from) = names.column(g, &object_id, &column.name) else {
                continue;
            };
            edges.push(Edge {
                from,
                to: target.id.clone(),
                kind: EdgeKind::UsesType,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::Catalog,
                    detail: format!("column {} has type {}", column.name, column.data_type),
                }],
            });
        }
    }
}

fn contains(from: &VertexId, to: &VertexId) -> Edge {
    Edge {
        from: from.clone(),
        to: to.clone(),
        kind: EdgeKind::Contains,
        evidence: vec![],
    }
}

/// 멤버 정점을 추가한다 — 충돌 시 `@kind` 접미사로 분리한다.
///
/// 컬럼·제약·인덱스·트리거는 `schema.object.name` 공간을 공유하는데,
/// MySQL의 FK 자동 인덱스처럼 다른 kind가 같은 이름을 쓸 수 있다.
/// add_vertex는 first-wins라 나중 정점이 조용히 드랍되므로, 다른 kind가
/// 이미 차지한 이름은 `name@kind`로 분리해 정점을 살린다 — `@`는 SQL
/// 식별자에 못 쓰는 문자라 추가 충돌이 거의 없다. 실제로 쓰인 id를
/// 돌려주고, 분리조차 실패하면 None(정점 생략 + limitation 신고).
fn add_member(
    g: &mut Graph,
    obj_id: &VertexId,
    schema: &str,
    name: &str,
    kind: VertexKind,
) -> Option<VertexId> {
    let base = member_base(obj_id, name);
    let suffix = match kind {
        VertexKind::Column => "column",
        VertexKind::Constraint => "constraint",
        VertexKind::Index => "index",
        VertexKind::Trigger => "trigger",
        _ => "member",
    };
    let id = resolve_collision(g, base, name, kind, suffix, "member")?;
    insert_member(g, obj_id, schema, name, kind, &id);
    Some(id)
}

fn insert_member(
    g: &mut Graph,
    obj_id: &VertexId,
    schema: &str,
    name: &str,
    kind: VertexKind,
    id: &VertexId,
) {
    g.add_vertex(Vertex {
        id: id.clone(),
        kind,
        name: name.to_owned(),
        schema: schema.to_owned(),
    });
    g.add_edge(contains(obj_id, id));
}

/// id가 이미 점유됐을 때의 분리 규칙 — member·routine 정점이 공유한다.
/// 같은 kind면 진짜 중복이라 합치고, 다른 kind면 `name@kind`로 옮긴다.
/// 반환 id가 실제 정점 id — 호출자는 이 id로 정점·간선·usage를 달아야 한다.
fn resolve_collision(
    g: &mut Graph,
    base: VertexId,
    name: &str,
    kind: VertexKind,
    suffix: &str,
    label: &str,
) -> Option<VertexId> {
    match g.vertex(&base) {
        None => Some(base),
        Some(v) if v.kind == kind => {
            // 같은 kind의 같은 이름은 진짜 중복 — 정점은 합쳐지지만 신고한다.
            g.add_limitation(format!(
                "{label} name duplicate: {} already has a {suffix}; the vertices are merged",
                base.as_str(),
            ));
            Some(base)
        }
        Some(_) => {
            // `@`는 SQL 식별자에 못 쓰는 문자라 base 뒤에 붙여도 안전하다 —
            // member/schema.object 어느 깊이든 같은 규칙으로 분리한다.
            let renamed = VertexId::from_raw(&format!("{}@{suffix}", base.as_str()));
            if g.vertex(&renamed).is_some() {
                g.add_limitation(format!(
                    "{label} id collision unresolved: {} and {} are both taken; {name} {suffix} vertex omitted",
                    base.as_str(),
                    renamed.as_str(),
                ));
                return None;
            }
            g.add_limitation(format!(
                "{label} id collision: {} is already taken by another kind; the {suffix} vertex is split into {}",
                base.as_str(),
                renamed.as_str(),
            ));
            Some(renamed)
        }
    }
}

/// UsageDoc → core Usage — 와이어 타입과 도메인 타입을 분리해 둔 변환.
fn to_usage(u: &UsageDoc) -> Usage {
    Usage {
        since: u.since.clone(),
        reads: u.reads,
        writes: u.writes,
        scans: u.scans,
        total_ms: u.total_ms,
        self_ms: u.self_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_with_fk() -> CatalogDocument {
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
                    ObjectDoc {
                        name: "customers".into(),
                        kind: "table".into(),
                        columns: vec![ColumnDoc {
                            name: "id".into(),
                            data_type: "INTEGER".into(),
                            nullable: false,
                            default: None,
                            ordinal: 1,
                            pk_position: 1,
                        }],
                        constraints: vec![],
                        indexes: vec![],
                        triggers: vec![],
                        body: None,
                        usage: None,
                    },
                    ObjectDoc {
                        name: "orders".into(),
                        kind: "table".into(),
                        columns: vec![ColumnDoc {
                            name: "customer_id".into(),
                            data_type: "INTEGER".into(),
                            nullable: false,
                            default: None,
                            ordinal: 1,
                            pk_position: 0,
                        }],
                        constraints: vec![ConstraintDoc {
                            name: "orders_fk_0".into(),
                            kind: "fk".into(),
                            columns: vec!["customer_id".into()],
                            referenced: Some(ReferencedDoc {
                                schema: None,
                                table: "customers".into(),
                                columns: vec!["id".into()],
                            }),
                        }],
                        indexes: vec![],
                        triggers: vec![],
                        body: None,
                        usage: None,
                    },
                ],
            }],
        }
    }

    #[test]
    fn fk는_object와_column_두_레벨의_간선이_된다() {
        let g = document_to_graph(&doc_with_fk());
        let edges = g.edges();
        // object 레벨
        assert!(edges.iter().any(|e| e.kind == EdgeKind::References
            && e.from.as_str() == "main.orders"
            && e.to.as_str() == "main.customers"));
        // column 레벨
        assert!(edges.iter().any(|e| e.kind == EdgeKind::References
            && e.from.as_str() == "main.orders.customer_id"
            && e.to.as_str() == "main.customers.id"));
    }

    #[test]
    fn contains는_의존성이_아니다() {
        let g = document_to_graph(&doc_with_fk());
        let orders = VertexId::object("main", "orders");
        let dep: Vec<_> = g
            .outgoing(&orders)
            .iter()
            .filter(|e| e.kind.is_dependency())
            .collect();
        // orders의 의존 간선은 customers를 향한 references 하나뿐.
        assert_eq!(dep.len(), 1);
        assert_eq!(dep[0].to.as_str(), "main.customers");
    }

    #[test]
    fn 수집되지_않은_fk_대상에는_유령_간선을_만들지_않는다() {
        let mut doc = doc_with_fk();
        doc.schemas[0].objects[1].constraints[0]
            .referenced
            .as_mut()
            .unwrap()
            .table = "missing_customers".into();
        let graph = document_to_graph(&doc);
        assert!(graph
            .vertex(&VertexId::object("main", "missing_customers"))
            .is_none());
        assert!(!graph.edges().iter().any(|edge| {
            edge.from.as_str() == "main.orders" && edge.to.as_str() == "main.missing_customers"
        }));
        assert!(graph
            .limitations()
            .iter()
            .any(|note| note.contains("no edge inferred")));
    }

    #[test]
    fn 명시된_schema_metadata는_실제_컬럼_index_fk_id를_가리킨다() {
        let mut doc = doc_with_fk();
        doc.context = Some(CollectionContext {
            source_id: "test".into(),
            database: None,
            schema_filter: None,
            catalog_complete: true,
            lower_case_table_names: None,
            collation: None,
        });
        doc.schemas[0].objects[1].indexes.push(IndexDoc {
            has_predicate: None,
            definition_complete: Some(true),
            predicate: None,
            name: "orders_customer_idx".into(),
            unique: false,
            columns: vec!["customer_id".into()],
            usage: None,
        });
        let graph = document_to_graph(&doc);
        let metadata = graph.schema_metadata().expect("schema metadata");
        assert!(metadata
            .columns
            .contains_key(&VertexId::member("main", "orders", "customer_id")));
        assert_eq!(
            metadata.columns[&VertexId::member("main", "customers", "id")].pk_position,
            1
        );
        let index_id = VertexId::member("main", "orders", "orders_customer_idx");
        assert_eq!(
            metadata.indexes[&index_id].columns,
            vec![VertexId::member("main", "orders", "customer_id")]
        );
        let fk_id = VertexId::member("main", "orders", "orders_fk_0");
        assert!(metadata.foreign_keys[&fk_id].complete);
        assert!(metadata.catalog_complete);
        doc.context.as_mut().unwrap().catalog_complete = false;
        let incomplete = document_to_graph(&doc);
        let incomplete = incomplete.schema_metadata().unwrap();
        assert!(!incomplete.foreign_keys[&fk_id].complete);
        // PK 부재를 확정할 근거가 사라진다.
        assert!(!incomplete.catalog_complete);
    }

    /// 옛 PostgreSQL 수집기처럼 pk_position을 빠뜨린 문서도 PK 제약 순서로 보정한다.
    #[test]
    fn pk_position이_없으면_pk_제약의_키_순서로_보정한다() {
        let mut doc = doc_with_fk();
        let customers = doc.schemas[0]
            .objects
            .iter_mut()
            .find(|object| object.name == "customers")
            .expect("fixture has customers");
        for column in &mut customers.columns {
            column.pk_position = 0;
        }
        customers.constraints.push(ConstraintDoc {
            name: "customers_pkey".into(),
            kind: "pk".into(),
            columns: vec!["id".into()],
            referenced: None,
        });
        doc.context = Some(CollectionContext {
            source_id: "test".into(),
            database: None,
            schema_filter: None,
            catalog_complete: true,
            lower_case_table_names: None,
            collation: None,
        });
        let graph = document_to_graph(&doc);
        let metadata = graph.schema_metadata().expect("schema metadata");
        assert_eq!(
            metadata.columns[&VertexId::member("main", "customers", "id")].pk_position,
            1
        );
    }

    /// `REFERENCES customers`처럼 대상 컬럼을 생략한 FK는 대상 PK로 해석해 완전한 FK가 된다.
    #[test]
    fn 대상_컬럼을_생략한_fk는_대상_pk로_해석한다() {
        let mut doc = doc_with_fk();
        doc.context = Some(CollectionContext {
            source_id: "test".into(),
            database: None,
            schema_filter: None,
            catalog_complete: true,
            lower_case_table_names: None,
            collation: None,
        });
        for object in &mut doc.schemas[0].objects {
            for constraint in &mut object.constraints {
                if let Some(reference) = constraint.referenced.as_mut() {
                    reference.columns = vec![String::new()];
                }
            }
        }
        let graph = document_to_graph(&doc);
        let metadata = graph.schema_metadata().expect("schema metadata");
        let fk = &metadata.foreign_keys[&VertexId::member("main", "orders", "orders_fk_0")];
        assert_eq!(
            fk.target_columns,
            vec![VertexId::member("main", "customers", "id")]
        );
        assert!(fk.complete);
    }

    fn catalog(value: serde_json::Value) -> CatalogDocument {
        let mut document = serde_json::json!({
            "version": 1, "reader": "test", "limitations": []
        });
        for (key, field) in value.as_object().unwrap() {
            document[key] = field.clone();
        }
        for schema in document["schemas"].as_array_mut().unwrap() {
            schema["routines"] = serde_json::json!([]);
        }
        serde_json::from_value(document).unwrap()
    }

    fn table(
        name: &str,
        columns: &[(&str, u32)],
        constraints: serde_json::Value,
    ) -> serde_json::Value {
        let columns: Vec<_> = columns
            .iter()
            .enumerate()
            .map(|(i, (name, pk))| {
                serde_json::json!({"name": name, "data_type": "INTEGER", "nullable": true,
                    "ordinal": i + 1, "pk_position": pk})
            })
            .collect();
        serde_json::json!({"name": name, "kind": "table", "columns": columns,
            "constraints": constraints, "indexes": [], "triggers": []})
    }

    fn foreign_key(columns: &[&str], table: &str, remote: &[&str]) -> serde_json::Value {
        serde_json::json!([{"name": "fk", "kind": "fk", "columns": columns,
            "referenced": {"table": table, "columns": remote}}])
    }

    fn references(graph: &Graph) -> Vec<String> {
        let mut found: Vec<_> = graph
            .edges()
            .iter()
            .filter(|edge| edge.kind == EdgeKind::References)
            .map(|edge| format!("{} -> {}", edge.from, edge.to))
            .collect();
        found.sort();
        found
    }

    /// PK 선언 순서(b, a)가 컬럼 순서와 달라도 x→b, y→a로 짝짓는다. 수집기가 빈 이름을 하나만
    /// 싣거나 컬럼 수만큼 실어도 같다.
    #[test]
    fn 생략한_복합_fk는_pk_순서로_짝짓고_개수가_다르면_컬럼_간선을_뺀다() {
        let document = |local: &[&str], remote: &[&str]| {
            catalog(
                serde_json::json!({"dialect": "sqlite", "schemas": [{"name": "main", "objects": [
                    table("p", &[("a", 2), ("b", 1)], serde_json::json!([])),
                    table("c", &[("x", 0), ("y", 0)], foreign_key(local, "p", remote)),
                ]}]}),
            )
        };
        for remote in [&["", ""][..], &[""][..], &[][..]] {
            let mut doc = document(&["x", "y"], remote);
            doc.context = Some(CollectionContext {
                source_id: "test".into(),
                database: None,
                schema_filter: None,
                catalog_complete: true,
                lower_case_table_names: None,
                collation: None,
            });
            let graph = document_to_graph(&doc);
            assert_eq!(
                references(&graph),
                [
                    "main.c -> main.p",
                    "main.c.x -> main.p.b",
                    "main.c.y -> main.p.a"
                ],
                "{remote:?}"
            );
            let key = &graph.schema_metadata().unwrap().foreign_keys
                [&VertexId::member("main", "c", "fk")];
            let targets: Vec<_> = key.target_columns.iter().map(|id| id.as_str()).collect();
            assert_eq!(targets, ["main.p.b", "main.p.a"]);
            assert!(key.complete);
        }
        let graph = document_to_graph(&document(&["x"], &[""]));
        assert_eq!(references(&graph), ["main.c -> main.p"]);
        assert!(graph
            .limitations()
            .iter()
            .any(|note| note.contains("1 local column(s) but 2 referenced")));
    }

    #[test]
    fn fk_이름은_방언_규칙이_증명할_때만_대소문자를_무시한다() {
        let document = |dialect: &str, context: Option<serde_json::Value>| {
            let mut value = serde_json::json!({"dialect": dialect, "schemas": [{"name": "s", "objects": [
                table("parent", &[("id", 1)], serde_json::json!([])),
                table("c", &[("x", 0)], foreign_key(&["X"], "Parent", &["ID"])),
            ]}]});
            if let Some(mut context) = context {
                context["source_id"] = "t".into();
                context["catalog_complete"] = true.into();
                value["context"] = context;
            }
            catalog(value)
        };
        let linked = ["s.c -> s.parent", "s.c.x -> s.parent.id"];
        for (dialect, context) in [
            ("sqlite", None),
            (
                "mysql",
                Some(serde_json::json!({"lower_case_table_names": 1})),
            ),
            (
                "sqlserver",
                Some(serde_json::json!({"collation": "Latin1_General_100_CI_AS"})),
            ),
        ] {
            let graph = document_to_graph(&document(dialect, context));
            assert_eq!(references(&graph), linked, "{dialect}");
        }
        for (dialect, context) in [
            ("postgres", None),
            (
                "mysql",
                Some(serde_json::json!({"lower_case_table_names": 0})),
            ),
            (
                "sqlserver",
                Some(serde_json::json!({"collation": "Latin1_General_100_CS_AS"})),
            ),
        ] {
            let graph = document_to_graph(&document(dialect, context));
            assert!(references(&graph).is_empty(), "{dialect}");
            assert!(graph
                .limitations()
                .iter()
                .any(|note| note.contains("no edge inferred")));
        }
        // SQLite는 ASCII만 접는다. 접은 후보가 둘이면 고르지 않는다.
        let objects = |names: [&str; 2], target: &str| {
            catalog(
                serde_json::json!({"dialect": "sqlite", "schemas": [{"name": "s", "objects": [
                    table(names[0], &[("id", 1)], serde_json::json!([])),
                    table(names[1], &[("id", 1)], serde_json::json!([])),
                    table("c", &[("x", 0)], foreign_key(&["x"], target, &["id"])),
                ]}]}),
            )
        };
        let graph = document_to_graph(&objects(["É", "z"], "é"));
        assert!(references(&graph).is_empty());
        let graph = document_to_graph(&objects(["aB", "Ab"], "ab"));
        assert!(references(&graph).is_empty());
        assert!(graph
            .limitations()
            .iter()
            .any(|note| note.contains("matches 2 collected tables")));
    }

    #[test]
    fn 수집되지_않은_fk_컬럼은_한계로_남는다() {
        let graph = document_to_graph(&catalog(
            serde_json::json!({"dialect": "postgres", "schemas": [
            {"name": "s", "objects": [
                table("p", &[("id", 1)], serde_json::json!([])),
                table("c", &[("x", 0)], foreign_key(&["x"], "p", &["hidden"])),
            ]}]}),
        ));
        assert_eq!(references(&graph), ["s.c -> s.p"]);
        assert!(graph
            .limitations()
            .iter()
            .any(|note| note.contains("p.hidden")));
    }

    /// 객체 순서가 달라도 관계가 기본 id를 갖고, 타입·시퀀스는 갈라져 살아남는다.
    #[test]
    fn 이름이_같은_다른_종류의_객체는_id를_나눈다() {
        let other = |kind: &str| {
            let mut object = table("t", &[("street", 0)], serde_json::json!([]));
            object["kind"] = kind.into();
            object
        };
        for kind in ["type", "sequence"] {
            let split = format!("s.t@{kind}");
            let mut objects = vec![other(kind), table("t", &[("id", 1)], serde_json::json!([]))];
            for _ in 0..2 {
                objects.reverse();
                let graph = document_to_graph(&catalog(serde_json::json!({
                    "dialect": "db2", "schemas": [{"name": "s", "objects": objects}]
                })));
                let kind_of = |id: &str| graph.vertex(&VertexId::from_raw(id)).map(|v| v.kind);
                assert_eq!(kind_of("s.t"), Some(VertexKind::Table));
                assert_eq!(kind_of(&split), Some(object_kind(kind).0));
                assert!(kind_of("s.t.id").is_some() && kind_of("s.t.street").is_none());
                assert!(kind_of(&format!("{split}.street")).is_some());
                assert!(graph
                    .limitations()
                    .iter()
                    .any(|note| note.contains("object id collision")));
            }
        }
    }

    #[test]
    fn 컬럼_타입은_수집한_타입에_연결된다() {
        let mut orders = table(
            "orders",
            &[("a", 0), ("b", 0), ("c", 0), ("d", 0)],
            serde_json::json!([]),
        );
        for (i, data_type) in ["app.mood[]", "money_kind", "integer", "shared"]
            .iter()
            .enumerate()
        {
            orders["columns"][i]["data_type"] = (*data_type).into();
        }
        let ty = |name: &str| {
            serde_json::json!({"name": name, "kind": "type", "columns": [],
            "constraints": [], "indexes": [], "triggers": []})
        };
        let graph = document_to_graph(&catalog(
            serde_json::json!({"dialect": "postgres", "schemas": [
                {"name": "app", "objects": [orders, ty("mood"), ty("money_kind")]},
                {"name": "x", "objects": [ty("shared"), ty("mood")]},
                {"name": "y", "objects": [ty("shared")]},
            ]}),
        ));
        let mut uses: Vec<_> = graph
            .edges()
            .iter()
            .filter(|edge| edge.kind == EdgeKind::UsesType)
            .map(|edge| format!("{} -> {}", edge.from, edge.to))
            .collect();
        uses.sort();
        assert_eq!(
            uses,
            ["app.orders.a -> app.mood", "app.orders.b -> app.money_kind"]
        );
        assert!(graph
            .limitations()
            .iter()
            .any(|note| note.contains("matches 2 collected types")));
    }

    #[test]
    fn document의_usage는_정점에_매핑되고_없음과_0은_다르다() {
        let mut doc = doc_with_fk();
        // orders: 0 관측(usage가 있는 채로 0) — 미수집과 구분해야 한다.
        doc.schemas[0].objects[1].usage = Some(UsageDoc {
            since: None,
            reads: 0,
            writes: 0,
            scans: None,
            total_ms: None,
            self_ms: None,
        });
        // customers의 인덱스에도 usage를 둔다(인덱스는 멤버 레벨 정점).
        doc.schemas[0].objects[0].indexes.push(IndexDoc {
            has_predicate: None,
            definition_complete: None,
            predicate: None,
            name: "idx_id".into(),
            columns: vec!["id".into()],
            unique: true,
            usage: Some(UsageDoc {
                since: Some("2025-01-01".into()),
                reads: 7,
                writes: 0,
                scans: None,
                total_ms: None,
                self_ms: None,
            }),
        });

        let g = document_to_graph(&doc);
        let orders = VertexId::object("main", "orders");
        let usage = g.usage(&orders).expect("orders usage");
        assert_eq!(usage.reads, 0);
        assert_eq!(usage.since, None);
        let idx = VertexId::member("main", "customers", "idx_id");
        assert_eq!(g.usage(&idx).map(|u| u.reads), Some(7));
        // customers 객체 자체는 미수집 — None이어야 0 관측과 구분된다.
        assert!(g.usage(&VertexId::object("main", "customers")).is_none());
    }

    #[test]
    fn 멤버_id_충돌은_kind_접미사로_분리된다() {
        let mut doc = doc_with_fk();
        // MySQL의 FK 자동 인덱스는 컬럼 이름을 그대로 쓴다 — 컬럼과 충돌.
        doc.schemas[0].objects[1].indexes.push(IndexDoc {
            has_predicate: None,
            definition_complete: None,
            predicate: None,
            name: "customer_id".into(),
            columns: vec!["customer_id".into()],
            unique: false,
            usage: Some(UsageDoc {
                since: Some("2025-01-01".into()),
                reads: 4,
                writes: 0,
                scans: None,
                total_ms: None,
                self_ms: None,
            }),
        });
        // 제약과도 충돌하는 인덱스 — fk 제약과 같은 이름.
        doc.schemas[0].objects[1].indexes.push(IndexDoc {
            has_predicate: None,
            definition_complete: None,
            predicate: None,
            name: "orders_fk_0".into(),
            columns: vec!["customer_id".into()],
            unique: false,
            usage: None,
        });

        let g = document_to_graph(&doc);
        // 컬럼은 원래 id를 지키고, 인덱스는 @index로 분리된다.
        assert!(g
            .vertex(&VertexId::member("main", "orders", "customer_id"))
            .is_some());
        let idx_id = VertexId::from_raw("main.orders.customer_id@index");
        let idx = g.vertex(&idx_id).expect("분리된 index 정점");
        assert_eq!(idx.kind, VertexKind::Index);
        // usage도 분리된 정점에 붙는다.
        assert_eq!(g.usage(&idx_id).map(|u| u.reads), Some(4));
        // 제약 이름과 충돌한 인덱스도 분리된다.
        assert_eq!(
            g.vertex(&VertexId::from_raw("main.orders.orders_fk_0@index"))
                .map(|v| v.kind),
            Some(VertexKind::Index)
        );
        // 충돌은 limitation으로 신고된다.
        assert!(g
            .limitations()
            .iter()
            .any(|l| l.contains("member id collision")));
    }

    #[test]
    fn routine_이름_충돌과_usage가_분리된_정점에_붙는다() {
        let mut doc = doc_with_fk();
        // 테이블과 같은 이름의 함수 — MySQL에선 함수/프로시저가 이름을 공유할 수 있다.
        doc.schemas[0].routines = vec![
            RoutineDoc {
                source: None,
                name: "orders".into(), // 테이블 orders와 충돌
                kind: "function".into(),
                language: Some("sql".into()),
                body: None,
                signature: None,
                usage: Some(UsageDoc {
                    since: Some("2025-01-01".into()),
                    reads: 12,
                    writes: 0,
                    scans: None,
                    total_ms: Some(120.5),
                    self_ms: Some(80.0),
                }),
                member_of: None,
            },
            RoutineDoc {
                source: None,
                name: "helper".into(),
                kind: "procedure".into(),
                language: Some("sql".into()),
                body: None,
                signature: None,
                usage: Some(UsageDoc {
                    since: None,
                    reads: 3,
                    writes: 0,
                    scans: None,
                    total_ms: None,
                    self_ms: None,
                }),
                member_of: None,
            },
        ];

        let g = document_to_graph(&doc);
        // 테이블이 base id를 지키고 함수는 @function으로 분리된다.
        assert_eq!(
            g.vertex(&VertexId::object("main", "orders"))
                .map(|v| v.kind),
            Some(VertexKind::Table)
        );
        let fn_id = VertexId::from_raw("main.orders@function");
        assert_eq!(g.vertex(&fn_id).map(|v| v.kind), Some(VertexKind::Function));
        // usage는 분리된 정점에 붙는다 — 시간 필드도 함께 간다.
        let fu = g.usage(&fn_id).unwrap();
        assert_eq!(fu.reads, 12);
        assert_eq!((fu.total_ms, fu.self_ms), (Some(120.5), Some(80.0)));
        assert_eq!(
            g.usage(&VertexId::object("main", "helper"))
                .map(|u| u.reads),
            Some(3)
        );
        assert!(g
            .limitations()
            .iter()
            .any(|l| l.contains("routine id collision")));
    }

    #[test]
    fn 패키지_멤버가_문서에서_패키지보다_먼저_와도_귀속된다() {
        // 정렬상 멤버 이름이 패키지보다 앞설 때 — 패키지 정점이 아직 없는
        // 시점에 멤버를 만들면 스키마 직속으로 잘못 떨어진다(실검증 발견).
        let mut doc = doc_with_fk();
        doc.schemas[0].routines = vec![
            RoutineDoc {
                source: None,
                name: "aaa_touch".into(), // zzz_ops보다 정렬이 빠르다
                kind: "procedure".into(),
                language: Some("plsql".into()),
                body: None,
                signature: None,
                usage: None,
                member_of: Some("zzz_ops".into()),
            },
            RoutineDoc {
                source: None,
                name: "zzz_ops".into(),
                kind: "package".into(),
                language: Some("plsql".into()),
                body: None,
                signature: None,
                usage: None,
                member_of: None,
            },
        ];

        let g = document_to_graph(&doc);
        let mem = VertexId::member("main", "zzz_ops", "aaa_touch");
        assert_eq!(g.vertex(&mem).map(|v| v.kind), Some(VertexKind::Procedure));
        assert!(g.edges().iter().any(|e| e.kind == EdgeKind::Contains
            && e.from == VertexId::object("main", "zzz_ops")
            && e.to == mem));
        assert!(!g
            .limitations()
            .iter()
            .any(|l| l.contains("parent package vertex is missing from the catalog")));
    }

    /// 패키지 `package`의 멤버 프로시저 `name`.
    fn package_member(name: &str, package: &str) -> RoutineDoc {
        RoutineDoc {
            source: None,
            name: name.into(),
            kind: "procedure".into(),
            language: Some("plsql".into()),
            body: None,
            signature: None,
            usage: None,
            member_of: Some(package.into()),
        }
    }

    /// 패키지 routine — `member_of`가 있으면 다른 패키지의 멤버로 들어간다.
    fn package(name: &str, member_of: Option<&str>) -> RoutineDoc {
        RoutineDoc {
            kind: "package".into(),
            member_of: member_of.map(Into::into),
            ..package_member(name, "")
        }
    }

    /// 정점으로 들어오는 Contains 간선의 부모 id들.
    fn contains_parents(g: &Graph, id: &VertexId) -> Vec<String> {
        g.incoming(id)
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Contains)
            .map(|edge| edge.from.to_string())
            .collect()
    }

    /// 부모 패키지를 못 찾아 스키마 직속으로 둔 멤버 limitation 수.
    fn orphan_member_notes(g: &Graph) -> usize {
        g.limitations()
            .iter()
            .filter(|l| l.contains("parent package vertex is missing from the catalog"))
            .count()
    }

    #[test]
    fn 부모_패키지가_없는_멤버는_멤버마다_스키마_직속으로_남는다() {
        let mut doc = doc_with_fk();
        let members = [("m1", "ghost"), ("m2", "ghost"), ("m3", "other_ghost")];
        doc.schemas[0].routines = members
            .iter()
            .map(|(name, package)| package_member(name, package))
            .collect();
        let g = document_to_graph(&doc);
        for (name, package) in members {
            let id = VertexId::member("main", package, name);
            assert_eq!(contains_parents(&g, &id), ["main"], "{id}");
        }
        assert_eq!(orphan_member_notes(&g), members.len());
    }

    #[test]
    fn 이름_충돌로_분리된_패키지도_멤버의_부모가_된다() {
        let mut doc = doc_with_fk();
        // 테이블 orders가 base id를 차지해 패키지 orders는 orders@package로 분리된다.
        doc.schemas[0].routines = vec![package_member("run", "orders"), package("orders", None)];
        let g = document_to_graph(&doc);
        let member = VertexId::member("main", "orders", "run");
        assert_eq!(contains_parents(&g, &member), ["main.orders@package"]);
        assert_eq!(orphan_member_notes(&g), 0);
    }

    #[test]
    fn 패키지인_멤버는_문서_순서와_무관하게_부모가_된다() {
        let mut doc = doc_with_fk();
        // 패키지인 멤버를 먼저 만들어, 문서에서 inner보다 앞선 early도 뒤에 온 late와 같은 부모를 찾는다.
        doc.schemas[0].routines = vec![
            package_member("early", "inner"),
            package("inner", Some("outer")),
            package_member("late", "inner"),
            package("outer", None),
        ];
        let g = document_to_graph(&doc);
        let inner = VertexId::member("main", "outer", "inner");
        assert_eq!(g.vertex(&inner).map(|v| v.kind), Some(VertexKind::Package));
        assert_eq!(contains_parents(&g, &inner), ["main.outer"]);
        let early = VertexId::member("main", "inner", "early");
        assert_eq!(contains_parents(&g, &early), ["main.outer.inner"]);
        let late = VertexId::member("main", "inner", "late");
        assert_eq!(contains_parents(&g, &late), ["main.outer.inner"]);
        assert_eq!(orphan_member_notes(&g), 0);
    }

    /// 모든 배열을 뒤집은 문서.
    fn reversed(mut doc: CatalogDocument) -> CatalogDocument {
        for schema in &mut doc.schemas {
            schema.objects.reverse();
            schema.routines.reverse();
            for object in &mut schema.objects {
                object.constraints.reverse();
            }
        }
        doc
    }

    #[test]
    fn 문서의_배열_순서는_정점_id를_바꾸지_않는다() {
        let mut doc = doc_with_fk();
        let object = |name: &str, kind: &str| ObjectDoc {
            kind: kind.into(),
            ..table_doc(name, &[], vec![])
        };
        doc.schemas[0].objects.extend([
            object("n", "type"),
            object("n", "sequence"),
            object("m", "type"),
            object("m", "synonym"),
            object("m", "view"),
        ]);
        let routine = |name: &str, kind: &str| RoutineDoc {
            kind: kind.into(),
            member_of: None,
            ..package_member(name, "")
        };
        let member = |name: &str, kind: &str| RoutineDoc {
            kind: kind.into(),
            ..package_member(name, "outer")
        };
        doc.schemas[0].routines = vec![
            routine("r", "query"),
            routine("r", "package"),
            routine("r", "procedure"),
            routine("r", "function"),
            routine("outer", "package"),
            member("touch", "procedure"),
            member("touch", "function"),
            package_member("early", "inner"),
            package("inner", Some("outer")),
        ];
        let describe = |doc: &CatalogDocument| -> Vec<String> {
            let graph = document_to_graph(doc);
            let mut facts: Vec<String> = graph
                .vertices()
                .map(|vertex| format!("{} {:?}", vertex.id, vertex.kind))
                .chain(
                    graph
                        .edges()
                        .iter()
                        .map(|edge| format!("{} -> {} {:?}", edge.from, edge.to, edge.kind)),
                )
                .collect();
            facts.sort();
            facts
        };
        let facts = describe(&doc);
        for expected in [
            "main.n Sequence",
            "main.n@type Type",
            "main.m View",
            "main.m@synonym Synonym",
            "main.r Function",
            "main.r@procedure Procedure",
            "main.outer.touch Function",
            "main.outer.touch@procedure Procedure",
        ] {
            assert!(facts.iter().any(|fact| fact == expected), "{expected}");
        }
        assert_eq!(facts, describe(&reversed(doc.clone())));
        let delta = crate::diff::diff_documents(&doc, &reversed(doc.clone()));
        let delta = serde_json::to_value(&delta).unwrap();
        let same = serde_json::to_value(crate::diff::diff_documents(&doc, &doc)).unwrap();
        assert_eq!(delta, same);
    }

    #[test]
    fn 이름이_같은_unique와_fk는_정점과_근거를_따로_갖는다() {
        let unique = ConstraintDoc {
            name: "dup".into(),
            kind: "unique".into(),
            columns: vec!["a".into()],
            referenced: None,
        };
        let fk = fk_doc("dup", &["a"], None, "p", &["id"]);
        let mut doc = doc_with_fk();
        doc.schemas[0].objects = vec![
            table_doc("p", &["id"], vec![]),
            table_doc("t", &["a"], vec![fk.clone(), unique.clone()]),
            // 컬럼 이름까지 같으면 기본 id는 컬럼의 것이다.
            table_doc(
                "c",
                &["dup"],
                vec![fk_doc("dup", &["dup"], None, "p", &["id"]), {
                    ConstraintDoc {
                        columns: vec!["dup".into()],
                        ..unique.clone()
                    }
                }],
            ),
        ];
        for doc in [doc.clone(), reversed(doc.clone())] {
            let graph = document_to_graph(&doc);
            for id in [
                "main.t.dup",
                "main.t.dup@fk",
                "main.c.dup@constraint",
                "main.c.dup@fk",
            ] {
                let vertex = graph.vertex(&VertexId::from_raw(id)).expect(id);
                assert_eq!(
                    (vertex.kind, vertex.name.as_str()),
                    (VertexKind::Constraint, "dup")
                );
            }
            assert!(graph
                .limitations()
                .iter()
                .any(|note| note.contains("main.t.dup@fk")));
            let keys = &graph
                .schema_metadata()
                .expect("schema metadata")
                .foreign_keys;
            let ids: Vec<_> = keys.keys().map(VertexId::as_str).collect();
            assert_eq!(ids, ["main.c.dup@fk", "main.t.dup@fk"]);
        }
        // FK를 지워도 남은 UNIQUE의 id는 그대로다.
        doc.schemas[0].objects[1].constraints = vec![unique];
        let graph = document_to_graph(&doc);
        assert!(graph.vertex(&VertexId::from_raw("main.t.dup")).is_some());
        assert!(graph.vertex(&VertexId::from_raw("main.t.dup@fk")).is_none());
    }

    /// `columns` 컬럼과 `constraints` 제약을 가진 테이블.
    fn table_doc(name: &str, columns: &[&str], constraints: Vec<ConstraintDoc>) -> ObjectDoc {
        let mut object = doc_with_fk().schemas[0].objects[0].clone();
        let column = object.columns[0].clone();
        object.name = name.into();
        object.columns = columns
            .iter()
            .map(|name| ColumnDoc {
                name: (*name).into(),
                ..column.clone()
            })
            .collect();
        object.constraints = constraints;
        object
    }

    /// `columns` → `target`(`target_columns`) FK 제약. `schema`가 None이면 같은 스키마다.
    fn fk_doc(
        name: &str,
        columns: &[&str],
        schema: Option<&str>,
        target: &str,
        target_columns: &[&str],
    ) -> ConstraintDoc {
        let names = |items: &[&str]| -> Vec<String> {
            items.iter().map(|item| (*item).to_string()).collect()
        };
        ConstraintDoc {
            name: name.into(),
            kind: "fk".into(),
            columns: names(columns),
            referenced: Some(ReferencedDoc {
                schema: schema.map(Into::into),
                table: target.into(),
                columns: names(target_columns),
            }),
        }
    }

    /// from → to References 간선의 근거 detail들.
    fn reference_details(g: &Graph, from: &str, to: &str) -> Vec<String> {
        let edge = g.edges().into_iter().find(|e| {
            e.kind == EdgeKind::References && e.from.as_str() == from && e.to.as_str() == to
        });
        let edge = edge.unwrap_or_else(|| panic!("references {from} -> {to}"));
        edge.evidence.iter().map(|e| e.detail.clone()).collect()
    }

    #[test]
    fn 같은_테이블_쌍의_fk_근거는_정렬돼_간선_하나에_모인다() {
        let mut doc = doc_with_fk();
        // 이름이 내림차순으로 와서 근거를 하나씩 합치면 매번 기존 근거 앞에 들어간다.
        let fk = |name: &str| fk_doc(name, &["customer_id"], None, "customers", &["id"]);
        doc.schemas[0].objects[1]
            .constraints
            .extend([fk("orders_fk_z"), fk("orders_fk_m")]);
        let g = document_to_graph(&doc);
        let object_detail =
            |name: &str| format!("fk {name}: main.orders(customer_id) -> main.customers(id)");
        assert_eq!(
            reference_details(&g, "main.orders", "main.customers"),
            ["orders_fk_0", "orders_fk_m", "orders_fk_z"].map(object_detail)
        );
        assert_eq!(
            reference_details(&g, "main.orders.customer_id", "main.customers.id"),
            ["orders_fk_0", "orders_fk_m", "orders_fk_z"]
                .map(|name| format!("fk {name}: customer_id -> id"))
        );
        // FK 간선은 테이블의 소유 간선(컬럼 하나, 제약 셋) 뒤에 한 번만 붙고, in/out 근거가 같다.
        let orders = VertexId::object("main", "orders");
        let kinds: Vec<_> = g.outgoing(&orders).iter().map(|e| e.kind).collect();
        use EdgeKind::{Contains, References};
        assert_eq!(kinds, [Contains, Contains, Contains, Contains, References]);
        let customers = VertexId::object("main", "customers");
        assert_eq!(
            g.incoming(&customers).last().map(|e| &e.evidence),
            g.outgoing(&orders).last().map(|e| &e.evidence)
        );
    }

    #[test]
    fn fk_간선은_스키마를_건너도_문서_순서대로_붙는다() {
        let mut doc = doc_with_fk();
        // 스키마 z가 a보다 먼저 온다. a.t를 z.v와 a.u가 참조하고 z.v는 같은 FK가 둘이다.
        let to_t = |name: &str| fk_doc(name, &["t_id"], Some("a"), "t", &["id"]);
        let z_v = table_doc("v", &["t_id"], vec![to_t("v_fk_2"), to_t("v_fk_1")]);
        let a_u = table_doc("u", &["t_id"], vec![to_t("u_fk")]);
        let a_t = table_doc("t", &["id"], vec![]);
        doc.schemas = vec![
            SchemaDoc {
                name: "z".into(),
                objects: vec![z_v],
                routines: vec![],
            },
            SchemaDoc {
                name: "a".into(),
                objects: vec![a_t, a_u],
                routines: vec![],
            },
        ];
        let g = document_to_graph(&doc);
        let sources = |id: &VertexId| -> Vec<(String, EdgeKind)> {
            let edges = g.incoming(id).iter();
            edges.map(|e| (e.from.to_string(), e.kind)).collect()
        };
        let reference = |from: &str| (from.to_string(), EdgeKind::References);
        let contains = |from: &str| (from.to_string(), EdgeKind::Contains);
        assert_eq!(
            sources(&VertexId::object("a", "t")),
            [contains("a"), reference("z.v"), reference("a.u")]
        );
        assert_eq!(
            sources(&VertexId::member("a", "t", "id")),
            [
                contains("a.t"),
                reference("z.v.t_id"),
                reference("a.u.t_id")
            ]
        );
        assert_eq!(
            reference_details(&g, "z.v", "a.t"),
            ["v_fk_1", "v_fk_2"].map(|name| format!("fk {name}: z.v(t_id) -> a.t(id)"))
        );
    }

    /// 이름과 종류가 같은 제약도 정의가 다르면 저마다 정점과 컬럼 대응을 갖는다.
    #[test]
    fn 이름과_종류가_같은_제약은_덮어쓰지_않고_번호로_가른다() {
        let build = |reversed: bool| {
            let mut doc = doc_with_fk();
            let mut keys = vec![
                fk_doc("dup", &["x"], None, "p", &["id"]),
                fk_doc("dup", &["y"], None, "q", &["id"]),
            ];
            if reversed {
                keys.reverse();
            }
            let mut parent = table_doc("p", &["id"], vec![]);
            parent.columns[0].pk_position = 1;
            doc.schemas[0].objects = vec![
                parent,
                table_doc("q", &["id"], vec![]),
                table_doc("c", &["x", "y"], keys),
            ];
            document_to_graph(&doc)
        };
        let graph = build(false);
        for id in ["main.c.dup", "main.c.dup@fk-2"] {
            assert!(graph.vertex(&VertexId::from_raw(id)).is_some(), "{id}");
        }
        assert!(graph
            .limitations()
            .iter()
            .any(|note| note.contains("main.c.dup@fk-2")));
        let vertices = |graph: &Graph| -> Vec<String> {
            graph
                .vertices()
                .map(|vertex| vertex.id.to_string())
                .collect()
        };
        assert_eq!(vertices(&graph), vertices(&build(true)));
        let columns = |graph: &Graph| -> Vec<(String, Vec<VertexId>)> {
            let metadata = graph.schema_metadata().expect("fk metadata");
            metadata
                .foreign_keys
                .iter()
                .map(|(id, key)| (id.to_string(), key.columns.clone()))
                .collect()
        };
        assert_eq!(columns(&graph).len(), 2);
        assert_eq!(columns(&graph), columns(&build(true)));
    }
}
