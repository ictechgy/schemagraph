//! 그래프에 부착된 카탈로그 사실을 보수적으로 검사한다.
//!
//! 이 모듈은 인덱스를 만들거나 지우라는 운영 판단을 내리지 않는다. 완전한
//! 카탈로그에서 관찰한 외래 키와 인덱스의 순서 관계, 그리고 구조화된 SQL
//! 진단만 보고한다.

use schemagraph_core::{
    Diagnostic, ForeignKeyMetadata, Graph, IndexMetadata, SchemaMetadata, SourceLocation, VertexId,
    VertexKind,
};
use std::collections::{BTreeMap, BTreeSet};

/// lint 결과가 카탈로그 사실로 확정되었는지 나타낸다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LintStatus {
    /// 완전한 메타데이터에서 관찰된 사실이다.
    Confirmed,
    /// 메타데이터가 부족하거나 분석이 모호해 확정할 수 없다.
    Unverified,
}

impl LintStatus {
    /// JSON·CLI가 공유하는 안정적인 상태 라벨이다.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Unverified => "unverified",
        }
    }
}

/// 한 건의 사실 기반 lint 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintFinding {
    /// 규칙의 안정적인 이름이다.
    pub rule: String,
    /// 이 finding을 확정할 수 있었는지 나타낸다.
    pub status: LintStatus,
    /// 참고용 규칙인지 여부 — 확정이어도 strict 실패 사유(`blocking_count`)가 아니다.
    pub advisory: bool,
    /// FK 제약 또는 분석 대상 객체의 정점 id다.
    pub subject: VertexId,
    /// FK finding이면 FK가 속한 테이블이다.
    pub table: Option<VertexId>,
    /// FK finding이면 FK의 로컬 키 컬럼들이다.
    pub columns: Vec<VertexId>,
    /// 구조화된 분석 진단 코드다.
    pub code: Option<String>,
    /// 원문 진단 또는 메타데이터 사실의 설명이다.
    pub message: String,
    /// 분석 진단의 원문 위치다.
    pub location: Option<SourceLocation>,
}

/// schema lint의 결정적 보고서.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintReport {
    /// 출력된 finding 목록이다.
    pub findings: Vec<LintFinding>,
    /// 출력 제한 전 전체 finding 수다.
    pub total_findings: usize,
    /// `confirmed` 상태인 전체 finding 수다.
    pub confirmed_count: usize,
    /// advisory가 아닌 `confirmed` finding 수 — strict 모드의 실패 기준이다.
    pub blocking_count: usize,
    /// 출력 제한으로 finding을 생략했는지 나타낸다.
    pub truncated: bool,
    /// 메타데이터 부재·불완전 등 소비자가 고려할 한계다.
    pub limitations: Vec<String>,
    /// 모든 검사 입력과 출력이 완전하게 관찰되었는지 나타낸다.
    pub complete: bool,
}

#[cfg(test)]
thread_local! {
    /// FK 판정이 훑은 컬럼·인덱스 메타데이터 항목 수. 테스트 스레드마다 따로 센다.
    static METADATA_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// FK 판정이 메타데이터 항목을 훑은 수를 더한다.
#[cfg(test)]
fn count_metadata_visits(count: usize) {
    METADATA_VISITS.with(|visits| visits.set(visits.get() + count));
}

/// 현재 테스트 스레드의 메타데이터 항목 방문 수를 돌려주고 0으로 되돌린다.
#[cfg(test)]
fn take_metadata_visits() -> usize {
    METADATA_VISITS.with(std::cell::Cell::take)
}

/// FK 판정에 쓰는 테이블별 카탈로그 사실이다. lint 한 번에 메타데이터를 한 번만 훑어 만든다.
///
/// FK마다 전체 컬럼·인덱스 메타데이터를 다시 훑으면 비용이 FK 수 × 컬럼 수가 되어
/// 테이블 1만 개 카탈로그에서 lint가 수십 초 걸린다(`unused`가 FK를 테이블별로 묶는
/// 것과 같은 이유다). 테이블별 목록은 원래 BTreeMap 순회 순서를 지켜 전수 탐색과
/// 같은 판정을 낸다.
struct TableFacts<'a> {
    /// 테이블 → 그 테이블의 인덱스 메타데이터(인덱스 id 순).
    indexes: BTreeMap<&'a VertexId, Vec<&'a IndexMetadata>>,
    /// 테이블 → PK 컬럼의 (pk_position, 컬럼 id), (위치, id) 순. PK 컬럼이 없는 테이블은 키가 없다.
    primary_keys: BTreeMap<VertexId, Vec<(u32, &'a VertexId)>>,
}

impl<'a> TableFacts<'a> {
    /// 컬럼·인덱스 메타데이터를 각각 한 번씩 훑어 색인을 만든다.
    fn new(metadata: &'a SchemaMetadata) -> Self {
        Self {
            indexes: indexes_by_table(metadata),
            primary_keys: primary_keys_by_table(metadata),
        }
    }
}

/// 인덱스를 소속 테이블별로 묶는다. 인덱스 id 순서를 그대로 유지한다.
fn indexes_by_table(metadata: &SchemaMetadata) -> BTreeMap<&VertexId, Vec<&IndexMetadata>> {
    let mut by_table = BTreeMap::<&VertexId, Vec<&IndexMetadata>>::new();
    for index in metadata.indexes.values() {
        #[cfg(test)]
        count_metadata_visits(1);
        by_table.entry(&index.table).or_default().push(index);
    }
    by_table
}

/// PK 컬럼을 테이블별로 묶는다. `parent()`는 호출마다 새 id를 할당하므로 PK 컬럼에만
/// 한 번씩 부른다. PK 여부와 `parent()`를 한 튜플 패턴으로 맞추면 두 값을 먼저 모두
/// 평가해 PK가 아닌 컬럼까지 할당하므로, PK가 아닌 컬럼은 먼저 건너뛴다.
fn primary_keys_by_table(metadata: &SchemaMetadata) -> BTreeMap<VertexId, Vec<(u32, &VertexId)>> {
    let mut by_table = BTreeMap::<VertexId, Vec<(u32, &VertexId)>>::new();
    for (id, column) in &metadata.columns {
        #[cfg(test)]
        count_metadata_visits(1);
        if column.pk_position == 0 {
            continue;
        }
        if let Some(table) = id.parent() {
            by_table
                .entry(table)
                .or_default()
                .push((column.pk_position, id));
        }
    }
    // 컬럼 id 순으로 넣었으니 위치로 안정 정렬하면 (위치, id) 순이 된다.
    for primary in by_table.values_mut() {
        primary.sort_by_key(|(position, _)| *position);
    }
    by_table
}

/// 외래 키 컬럼의 ordered key prefix와 일치하는 완전·비부분 인덱스를 찾는다.
///
/// 같은 테이블의 인덱스만 본다. 일치하는 인덱스가 없을 때 그 테이블에 불완전한
/// 인덱스가 하나라도 있으면 두 번째 값이 참이다.
fn has_unfiltered_prefix(
    facts: &TableFacts,
    table: &VertexId,
    columns: &[VertexId],
) -> (bool, bool) {
    let mut incomplete = false;
    let found = facts.indexes.get(table).into_iter().flatten().any(|index| {
        #[cfg(test)]
        count_metadata_visits(1);
        if !index.complete {
            incomplete = true;
            return false;
        }
        !index.has_predicate && index.columns.starts_with(columns)
    });
    (found, incomplete)
}

/// 테이블 PK 컬럼 순서가 완전하게 관찰됐고 FK가 그 prefix인지 확인한다.
fn has_primary_key_prefix(
    facts: &TableFacts,
    table: &VertexId,
    columns: &[VertexId],
) -> (bool, bool) {
    // 컬럼 메타데이터가 없는 테이블에는 PK 컬럼도 없으므로 이 한 번의 조회로 둘 다 걸러진다.
    let Some(primary) = facts.primary_keys.get(table) else {
        return (false, true);
    };
    #[cfg(test)]
    count_metadata_visits(primary.len());
    let positions_complete = primary
        .iter()
        .enumerate()
        .all(|(index, (position, _))| *position == index as u32 + 1);
    if !positions_complete {
        return (false, true);
    }
    let is_prefix = primary.len() >= columns.len()
        && primary
            .iter()
            .zip(columns)
            .all(|((_, id), column)| *id == column);
    (is_prefix, false)
}

/// 외래 키의 인덱스 prefix 사실을 보고한다.
fn foreign_key_findings(
    graph: &Graph,
    metadata: &SchemaMetadata,
    facts: &TableFacts,
    findings: &mut Vec<LintFinding>,
    complete: &mut bool,
) {
    for (subject, foreign_key) in &metadata.foreign_keys {
        if !foreign_key.complete || foreign_key.columns.is_empty() {
            *complete = false;
            findings.push(LintFinding {
                rule: "fk-index-prefix".into(),
                status: LintStatus::Unverified,
                advisory: false,
                subject: subject.clone(),
                table: Some(foreign_key.table.clone()),
                columns: foreign_key.columns.clone(),
                code: None,
                message: "foreign-key metadata is incomplete; index coverage is unverified".into(),
                location: None,
            });
            continue;
        }
        if graph.vertex(&foreign_key.table).is_none() {
            *complete = false;
            findings.push(LintFinding {
                rule: "fk-index-prefix".into(),
                status: LintStatus::Unverified,
                advisory: false,
                subject: subject.clone(),
                table: Some(foreign_key.table.clone()),
                columns: foreign_key.columns.clone(),
                code: None,
                message:
                    "foreign-key table is not present in the graph; index coverage is unverified"
                        .into(),
                location: None,
            });
            continue;
        }
        let (found, incomplete_index) =
            has_unfiltered_prefix(facts, &foreign_key.table, &foreign_key.columns);
        let (primary_found, incomplete_primary) =
            has_primary_key_prefix(facts, &foreign_key.table, &foreign_key.columns);
        if found || primary_found {
            continue;
        }
        let status = if incomplete_index || incomplete_primary {
            *complete = false;
            LintStatus::Unverified
        } else {
            LintStatus::Confirmed
        };
        findings.push(LintFinding {
            rule: "fk-index-prefix".into(),
            status,
            advisory: false,
            subject: subject.clone(),
            table: Some(foreign_key.table.clone()),
            columns: foreign_key.columns.clone(),
            code: None,
            message: "no unfiltered index or primary-key prefix observed; partial indexes may still be useful".into(),
            location: None,
        });
    }
}

/// FK 컬럼과 참조 컬럼의 선언 타입이 다른지 보고한다.
///
/// 수집기가 옮긴 선언 타입을 비교하되 serial 계열 약어만 기본 정수 타입으로
/// 접는다 — pgjdbc는 serial 컬럼을 `serial`로, 참조하는 쪽은 `int4`로 보고하기
/// 때문이다. 다른 동의어나 암묵 변환은 해석하지 않는다. 불완전한 FK는
/// `fk-index-prefix`가 이미 알리므로 여기서 중복 보고하지 않는다. 판정하지 못한
/// 쌍은 미확인이지만, 타입 대조는 FK·인덱스 목록의 관찰 여부와 별개라서 보고서
/// 완전성은 낮추지 않는다.
fn foreign_key_type_findings(
    metadata: &SchemaMetadata,
    facts: &TableFacts,
    findings: &mut Vec<LintFinding>,
) {
    for (subject, foreign_key) in &metadata.foreign_keys {
        if !foreign_key.complete {
            continue;
        }
        let targets = referenced_columns(facts, foreign_key);
        if targets.len() != foreign_key.columns.len() {
            findings.push(type_finding(
                subject,
                foreign_key,
                foreign_key.columns.clone(),
                LintStatus::Unverified,
                "referenced columns could not be matched to the local key; type agreement is unverified".into(),
            ));
            continue;
        }
        for (column, target) in foreign_key.columns.iter().zip(&targets) {
            if let Some(finding) = type_pair_finding(metadata, subject, foreign_key, column, target)
            {
                findings.push(finding);
            }
        }
    }
}

/// FK가 가리키는 컬럼이다. 대상 컬럼을 생략한 참조(`REFERENCES t`)는 SQL 규칙대로
/// 대상 테이블의 PK 키 순서를 쓴다.
fn referenced_columns(facts: &TableFacts, foreign_key: &ForeignKeyMetadata) -> Vec<VertexId> {
    if !foreign_key.target_columns.is_empty() {
        return foreign_key.target_columns.clone();
    }
    let Some(target_table) = &foreign_key.target_table else {
        return Vec::new();
    };
    let primary = facts
        .primary_keys
        .get(target_table)
        .map_or(&[][..], Vec::as_slice);
    #[cfg(test)]
    count_metadata_visits(primary.len());
    primary.iter().map(|(_, id)| (*id).clone()).collect()
}

/// fk-type-mismatch finding을 만든다.
fn type_finding(
    subject: &VertexId,
    foreign_key: &ForeignKeyMetadata,
    columns: Vec<VertexId>,
    status: LintStatus,
    message: String,
) -> LintFinding {
    LintFinding {
        rule: "fk-type-mismatch".into(),
        status,
        advisory: false,
        subject: subject.clone(),
        table: Some(foreign_key.table.clone()),
        columns,
        code: None,
        message,
        location: None,
    }
}

/// FK 컬럼 한 쌍의 선언 타입을 비교해 차이가 있거나 판정할 수 없으면 finding을 만든다.
fn type_pair_finding(
    metadata: &SchemaMetadata,
    subject: &VertexId,
    foreign_key: &ForeignKeyMetadata,
    column: &VertexId,
    target: &VertexId,
) -> Option<LintFinding> {
    let unverified = |reason: &str| {
        type_finding(
            subject,
            foreign_key,
            vec![column.clone()],
            LintStatus::Unverified,
            format!(
                "{reason} for {} -> {}; type agreement is unverified",
                column.as_str(),
                target.as_str()
            ),
        )
    };
    let (Some(local), Some(remote)) = (metadata.columns.get(column), metadata.columns.get(target))
    else {
        return Some(unverified("column types were not collected"));
    };
    let (local_type, remote_type) = (
        normalized_type(&local.data_type),
        normalized_type(&remote.data_type),
    );
    // JDBC 수집기는 타입을 읽지 못하면 `unknown`을 넣는다 — 선언 타입이 아니다.
    if local_type == "unknown" || remote_type == "unknown" {
        return Some(unverified("a column type was reported as unknown"));
    }
    (local_type != remote_type).then(|| {
        type_finding(
            subject,
            foreign_key,
            vec![column.clone()],
            LintStatus::Confirmed,
            format!(
                "declared type {} of {} differs from {} of referenced {}",
                local.data_type,
                column.as_str(),
                remote.data_type,
                target.as_str()
            ),
        )
    })
}

/// 대소문자와 공백 차이를 접고 serial 계열 약어를 기본 정수 타입으로 바꾼다.
fn normalized_type(data_type: &str) -> String {
    let folded = data_type
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    match folded.as_str() {
        "serial" | "serial4" => "int4".into(),
        "bigserial" | "serial8" => "int8".into(),
        "smallserial" | "serial2" => "int2".into(),
        _ => folded,
    }
}

/// PK 컬럼이 하나도 없는 테이블을 알린다(advisory).
///
/// `pk_position` 0은 "PK 아님"과 "못 읽음"을 구분하지 못하므로, 수집기가 완전한
/// 카탈로그를 선언했을 때만 확정한다. foreign table·SQLite 가상 테이블처럼 PK를
/// 선언할 수 없는 객체도 수집기가 테이블로 보고하므로 strict 실패 사유가 아닌
/// 참고로 두고, 미확인이어도 보고서 완전성은 낮추지 않는다.
fn missing_primary_key_findings(
    graph: &Graph,
    metadata: &SchemaMetadata,
    findings: &mut Vec<LintFinding>,
) {
    let mut has_primary_key = BTreeSet::<VertexId>::new();
    for (column, value) in &metadata.columns {
        if let (Some(table), true) = (column.parent(), value.pk_position > 0) {
            has_primary_key.insert(table);
        }
    }
    let tables = graph
        .vertices()
        .filter(|vertex| vertex.kind == VertexKind::Table && !has_primary_key.contains(&vertex.id));
    for table in tables {
        let (status, message) = if metadata.catalog_complete {
            (LintStatus::Confirmed, "no primary-key column was declared in a complete catalog; foreign or virtual tables cannot declare one")
        } else {
            (LintStatus::Unverified, "no primary-key column was reported, but the collector did not declare a complete catalog")
        };
        findings.push(LintFinding {
            rule: "table-without-primary-key".into(),
            status,
            advisory: true,
            subject: table.id.clone(),
            table: Some(table.id.clone()),
            columns: Vec::new(),
            code: None,
            message: message.into(),
            location: None,
        });
    }
}

/// 키 컬럼·순서·유일성이 같은 조건 없는 인덱스를 알린다(advisory).
///
/// 수집기가 access method·operator class·정렬 방향을 옮기지 않으므로 같은
/// 컬럼의 btree와 hash를 구분할 수 없다. 그래서 항상 미확인이며, 규칙의
/// 경계이지 입력 누락이 아니므로 보고서 완전성은 낮추지 않는다. 제약이 받치는
/// 인덱스는 기준으로 두고 후보(subject)로 내지 않는다.
fn duplicate_index_findings(
    graph: &Graph,
    metadata: &SchemaMetadata,
    findings: &mut Vec<LintFinding>,
) {
    let mut groups = BTreeMap::<(&VertexId, &[VertexId], bool), Vec<&VertexId>>::new();
    for (id, index) in &metadata.indexes {
        if index.complete && !index.has_predicate && !index.columns.is_empty() {
            groups
                .entry((&index.table, index.columns.as_slice(), index.unique))
                .or_default()
                .push(id);
        }
    }
    for ((table, columns, _), mut ids) in groups {
        // 제약이 받치는 인덱스가 먼저 오도록 정렬해 기준으로 삼는다.
        ids.sort_by_key(|id| (!backs_constraint(graph, table, id), (*id).clone()));
        let Some((first, rest)) = ids.split_first() else {
            continue;
        };
        for id in rest {
            findings.push(LintFinding {
                rule: "duplicate-index".into(),
                status: LintStatus::Unverified,
                advisory: true,
                subject: (*id).clone(),
                table: Some(table.clone()),
                columns: columns.to_vec(),
                code: None,
                message: format!("same key columns, order, and uniqueness as {}; access method, operator class, and sort order are not collected, so compare the definitions before treating either as redundant", first.as_str()),
                location: None,
            });
        }
    }
}

/// 같은 테이블에 인덱스와 이름이 같은 PK·UNIQUE 계열 제약이 있으면 그 제약을 받치는 인덱스로 본다.
///
/// 제약 정점에는 종류가 없어서, 메타데이터가 FK로 아는 제약은 제외한다 — FK는
/// 인덱스를 소유하지 않는다. `unused`도 이 규칙을 공유해 두 질의가 어긋나지 않게 한다.
pub(crate) fn backs_constraint(graph: &Graph, table: &VertexId, index: &VertexId) -> bool {
    let Some(name) = graph.vertex(index).map(|vertex| vertex.name.as_str()) else {
        return false;
    };
    let foreign_keys = graph
        .schema_metadata()
        .map(|metadata| &metadata.foreign_keys);
    graph.outgoing(table).iter().any(|edge| {
        graph.vertex(&edge.to).is_some_and(|vertex| {
            vertex.kind == VertexKind::Constraint
                && vertex.name == name
                && !foreign_keys.is_some_and(|fks| fks.contains_key(&vertex.id))
        })
    })
}

/// 구조화된 unresolved/ambiguous 진단만 lint finding으로 표면화한다.
fn diagnostic_findings(graph: &Graph, findings: &mut Vec<LintFinding>) {
    for (subject, analysis) in graph.analysis() {
        for diagnostic in &analysis.diagnostics {
            if !is_reference_diagnostic(&diagnostic.code) {
                continue;
            }
            findings.push(diagnostic_finding(subject, diagnostic));
        }
    }
}

fn is_reference_diagnostic(code: &str) -> bool {
    code.ends_with("_UNRESOLVED") || code.ends_with("_AMBIGUOUS")
}

fn diagnostic_finding(subject: &VertexId, diagnostic: &Diagnostic) -> LintFinding {
    let rule = if diagnostic.code.ends_with("_AMBIGUOUS") {
        "ambiguous-reference"
    } else {
        "unresolved-reference"
    };
    LintFinding {
        rule: rule.into(),
        status: LintStatus::Unverified,
        advisory: false,
        subject: subject.clone(),
        table: None,
        columns: Vec::new(),
        code: Some(diagnostic.code.clone()),
        message: diagnostic.message.clone(),
        location: diagnostic.location.clone(),
    }
}

fn finding_order(finding: &LintFinding) -> (&str, &str, &str, &str) {
    (
        &finding.rule,
        finding.subject.as_str(),
        finding.code.as_deref().unwrap_or(""),
        &finding.message,
    )
}

/// 그래프의 schema metadata와 구조화된 분석 진단을 보수적으로 lint한다.
pub fn lint(graph: &Graph, max_results: usize) -> LintReport {
    let mut findings = Vec::new();
    let mut complete = true;
    let mut limitations = graph.limitations().to_vec();
    match graph.schema_metadata() {
        Some(metadata) => {
            let facts = TableFacts::new(metadata);
            foreign_key_findings(graph, metadata, &facts, &mut findings, &mut complete);
            foreign_key_type_findings(metadata, &facts, &mut findings);
            missing_primary_key_findings(graph, metadata, &mut findings);
            duplicate_index_findings(graph, metadata, &mut findings);
        }
        None => {
            complete = false;
            limitations.push("schema metadata unavailable; FK index coverage is unverified".into());
        }
    }
    diagnostic_findings(graph, &mut findings);
    findings.sort_by(|a, b| finding_order(a).cmp(&finding_order(b)));
    findings.dedup();
    let total_findings = findings.len();
    let confirmed_count = findings
        .iter()
        .filter(|finding| finding.status == LintStatus::Confirmed)
        .count();
    let blocking_count = findings
        .iter()
        .filter(|finding| finding.status == LintStatus::Confirmed && !finding.advisory)
        .count();
    let truncated = total_findings > max_results;
    findings.truncate(max_results);
    limitations.sort();
    limitations.dedup();
    LintReport {
        findings,
        total_findings,
        confirmed_count,
        blocking_count,
        truncated,
        limitations,
        complete: complete && !truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemagraph_core::{
        ColumnMetadata, ForeignKeyMetadata, Graph, IndexMetadata, SchemaMetadata, Vertex,
        VertexKind,
    };
    use std::collections::BTreeMap;

    fn id(raw: &str) -> VertexId {
        VertexId::from_raw(raw)
    }

    fn graph_with_metadata(metadata: Option<SchemaMetadata>) -> Graph {
        let mut graph = Graph::new();
        for (raw, kind, name, schema) in [
            ("app", VertexKind::Schema, "app", "app"),
            ("app.orders", VertexKind::Table, "orders", "app"),
            (
                "app.orders.customer_id",
                VertexKind::Column,
                "customer_id",
                "app",
            ),
            ("app.orders.id", VertexKind::Column, "id", "app"),
            (
                "app.orders.orders_fk",
                VertexKind::Constraint,
                "orders_fk",
                "app",
            ),
            (
                "app.orders.orders_idx",
                VertexKind::Index,
                "orders_idx",
                "app",
            ),
        ] {
            graph.add_vertex(Vertex {
                id: id(raw),
                kind,
                name: name.into(),
                schema: schema.into(),
            });
        }
        if let Some(metadata) = metadata {
            graph.set_schema_metadata(metadata);
        }
        graph
    }

    fn metadata(index: Option<IndexMetadata>, complete: bool) -> SchemaMetadata {
        let table = id("app.orders");
        let column = id("app.orders.customer_id");
        let mut columns = BTreeMap::new();
        columns.insert(
            column.clone(),
            ColumnMetadata {
                data_type: "INTEGER".into(),
                nullable: false,
                ordinal: 2,
                pk_position: 0,
            },
        );
        let mut foreign_keys = BTreeMap::new();
        foreign_keys.insert(
            id("app.orders.orders_fk"),
            ForeignKeyMetadata {
                table: table.clone(),
                columns: vec![column],
                target_table: Some(id("app.customers")),
                target_columns: vec![id("app.customers.id")],
                complete,
            },
        );
        let indexes = index
            .map(|value| (id("app.orders.orders_idx"), value))
            .into_iter()
            .collect();
        SchemaMetadata {
            columns,
            indexes,
            foreign_keys,
            catalog_complete: complete,
        }
    }

    /// 이 테스트들이 검증하는 FK 인덱스 규칙의 finding만 고른다 — fixture에는
    /// 참조 대상과 PK가 없어 새 규칙도 finding을 내며, 그 규칙은 전용 테스트가 본다.
    fn prefix_findings(report: &LintReport) -> Vec<&LintFinding> {
        report
            .findings
            .iter()
            .filter(|finding| finding.rule == "fk-index-prefix")
            .collect()
    }

    #[test]
    fn composite_prefix_order_is_factual_and_partial_is_not_confirmed() {
        let table = id("app.orders");
        let first = id("app.orders.customer_id");
        let second = id("app.orders.id");
        let good = IndexMetadata {
            table: table.clone(),
            columns: vec![first.clone(), second],
            unique: false,
            has_predicate: false,
            complete: true,
        };
        assert!(prefix_findings(&lint(
            &graph_with_metadata(Some(metadata(Some(good), true))),
            10
        ))
        .is_empty());
        let partial = IndexMetadata {
            table,
            columns: vec![first],
            unique: false,
            has_predicate: true,
            complete: true,
        };
        let report = lint(
            &graph_with_metadata(Some(metadata(Some(partial), true))),
            10,
        );
        let prefix = prefix_findings(&report);
        assert!(prefix.iter().all(|f| f.status == LintStatus::Unverified));
        // 새 규칙의 참고용 finding이 끼어도 strict 실패 사유는 없다.
        assert_eq!(report.blocking_count, 0, "{report:?}");
        assert!(!report.complete);
        assert!(prefix[0].message.contains("partial indexes"));
    }

    #[test]
    fn incomplete_metadata_and_missing_metadata_are_unverified() {
        let incomplete = IndexMetadata {
            table: id("app.orders"),
            columns: vec![],
            unique: false,
            has_predicate: false,
            complete: false,
        };
        let report = lint(
            &graph_with_metadata(Some(metadata(Some(incomplete), true))),
            10,
        );
        assert!(!report.complete);
        assert_eq!(report.blocking_count, 0, "{report:?}");
        assert_eq!(prefix_findings(&report)[0].status, LintStatus::Unverified);
        let unavailable = lint(&graph_with_metadata(None), 10);
        assert!(unavailable.findings.is_empty());
        assert!(!unavailable.complete);
        assert!(unavailable
            .limitations
            .iter()
            .any(|note| note.contains("metadata unavailable")));
    }

    #[test]
    fn primary_key_prefix_covers_fk_and_reversed_or_missing_order_does_not() {
        let first = id("app.orders.id");
        let second = id("app.orders.customer_id");
        let mut metadata = metadata(None, true);
        metadata.columns.insert(
            first.clone(),
            ColumnMetadata {
                data_type: "INTEGER".into(),
                nullable: false,
                ordinal: 1,
                pk_position: 1,
            },
        );
        metadata.columns.insert(
            second.clone(),
            ColumnMetadata {
                data_type: "INTEGER".into(),
                nullable: false,
                ordinal: 2,
                pk_position: 2,
            },
        );
        let fk = metadata
            .foreign_keys
            .get_mut(&id("app.orders.orders_fk"))
            .unwrap();
        fk.columns = vec![first.clone(), second.clone()];
        let report = lint(&graph_with_metadata(Some(metadata.clone())), 10);
        assert!(
            prefix_findings(&report).is_empty(),
            "PK prefix should cover FK: {report:?}"
        );

        let fk = metadata
            .foreign_keys
            .get_mut(&id("app.orders.orders_fk"))
            .unwrap();
        fk.columns.reverse();
        let report = lint(&graph_with_metadata(Some(metadata.clone())), 10);
        assert_eq!(report.confirmed_count, 1);
        assert!(report.findings[0].message.contains("primary-key prefix"));

        metadata.columns.get_mut(&first).unwrap().pk_position = 0;
        let report = lint(&graph_with_metadata(Some(metadata)), 10);
        assert_eq!(report.findings[0].status, LintStatus::Unverified);
        assert!(!report.complete);
    }

    #[test]
    fn diagnostics_are_structured_and_result_limit_cannot_hide_counts() {
        let mut graph = graph_with_metadata(Some(metadata(None, false)));
        graph.set_analysis(
            id("app.orders"),
            schemagraph_core::ObjectAnalysis {
                state: schemagraph_core::AnalysisState::Partial,
                scope: "object-dependencies".into(),
                body_hash: None,
                diagnostics: vec![Diagnostic {
                    code: "SG_COLUMN_AMBIGUOUS".into(),
                    message: "ambiguous column".into(),
                    location: None,
                    candidates: Vec::new(),
                    omitted_candidates: 0,
                }],
                source: None,
            },
        );
        let report = lint(&graph, 1);
        // FK 인덱스·진단·PK 부재(카탈로그 미완전이라 미확인) 세 건이다.
        assert_eq!(report.total_findings, 3);
        assert_eq!(report.findings.len(), 1);
        assert!(report.truncated);
        assert!(!report.complete);
        assert!(report
            .findings
            .iter()
            .all(|finding| !finding.message.to_lowercase().contains("drop")));
    }

    /// 새 규칙 전용 fixture — 부모·자식·PK 없는 테이블·view와 인덱스를 갖는다.
    fn rule_fixture(child_type: &str, catalog_complete: bool) -> Graph {
        let mut graph = Graph::new();
        let objects = [
            ("app.parent", VertexKind::Table),
            ("app.child", VertexKind::Table),
            ("app.nopk", VertexKind::Table),
            ("app.report", VertexKind::View),
        ];
        let members = [
            ("app.parent.id", VertexKind::Column),
            ("app.child.id", VertexKind::Column),
            ("app.child.parent_id", VertexKind::Column),
            ("app.nopk.x", VertexKind::Column),
            ("app.report.x", VertexKind::Column),
            ("app.child.child_fk", VertexKind::Constraint),
            ("app.child.i1", VertexKind::Index),
            ("app.child.i2", VertexKind::Index),
            ("app.child.i3", VertexKind::Index),
            ("app.child.i4", VertexKind::Index),
        ];
        for (raw, kind) in objects.into_iter().chain(members) {
            let name = raw.rsplit('.').next().unwrap();
            graph.add_vertex(Vertex {
                id: id(raw),
                kind,
                name: name.into(),
                schema: "app".into(),
            });
        }
        let column = |data_type: &str, pk_position| ColumnMetadata {
            data_type: data_type.into(),
            nullable: pk_position == 0,
            ordinal: 1,
            pk_position,
        };
        let mut metadata = SchemaMetadata {
            catalog_complete,
            ..SchemaMetadata::default()
        };
        for (raw, value) in [
            ("app.parent.id", column("integer", 1)),
            ("app.child.id", column("integer", 1)),
            ("app.child.parent_id", column(child_type, 0)),
            ("app.nopk.x", column("text", 0)),
            ("app.report.x", column("text", 0)),
        ] {
            metadata.columns.insert(id(raw), value);
        }
        let index = |unique, has_predicate| IndexMetadata {
            table: id("app.child"),
            columns: vec![id("app.child.parent_id")],
            unique,
            has_predicate,
            complete: true,
        };
        metadata
            .indexes
            .insert(id("app.child.i1"), index(false, false));
        metadata
            .indexes
            .insert(id("app.child.i2"), index(false, false));
        metadata
            .indexes
            .insert(id("app.child.i3"), index(true, false));
        metadata
            .indexes
            .insert(id("app.child.i4"), index(false, true));
        metadata.foreign_keys.insert(
            id("app.child.child_fk"),
            ForeignKeyMetadata {
                table: id("app.child"),
                columns: vec![id("app.child.parent_id")],
                target_table: Some(id("app.parent")),
                target_columns: vec![id("app.parent.id")],
                complete: true,
            },
        );
        graph.set_schema_metadata(metadata);
        graph
    }

    /// 한 규칙의 finding만 고른다.
    fn rule_findings<'a>(report: &'a LintReport, rule: &str) -> Vec<&'a LintFinding> {
        report.findings.iter().filter(|f| f.rule == rule).collect()
    }

    #[test]
    fn fk_type_mismatch_reports_declared_type_difference_only() {
        let report = lint(&rule_fixture("BIGINT", true), 50);
        let mismatch = rule_findings(&report, "fk-type-mismatch");
        assert_eq!(mismatch.len(), 1, "{report:?}");
        assert_eq!(mismatch[0].status, LintStatus::Confirmed);
        assert!(mismatch[0].message.contains("BIGINT") && mismatch[0].message.contains("integer"));
        // 대소문자·공백 차이는 같은 선언으로 본다.
        let same = lint(&rule_fixture(" INTEGER ", true), 50);
        assert!(rule_findings(&same, "fk-type-mismatch").is_empty());
    }

    /// 타입 대조를 못 한 쌍은 미확인이지만 FK·인덱스 목록 관찰과 별개라 완전성은 유지한다.
    #[test]
    fn fk_type_without_target_metadata_is_unverified_but_keeps_completeness() {
        let mut graph = rule_fixture("integer", true);
        let mut metadata = graph.schema_metadata().unwrap().clone();
        metadata.columns.remove(&id("app.parent.id"));
        graph.set_schema_metadata(metadata);
        let report = lint(&graph, 50);
        let finding = rule_findings(&report, "fk-type-mismatch");
        assert_eq!(finding[0].status, LintStatus::Unverified);
        assert!(report.complete, "{report:?}");
    }

    /// pgjdbc는 serial 컬럼을 `serial`로, 참조하는 쪽은 `int4`로 보고한다.
    #[test]
    fn serial_aliases_match_their_integer_types_and_unknown_is_unverified() {
        let mut graph = rule_fixture("int4", true);
        let mut metadata = graph.schema_metadata().unwrap().clone();
        metadata
            .columns
            .get_mut(&id("app.parent.id"))
            .unwrap()
            .data_type = "serial".into();
        graph.set_schema_metadata(metadata.clone());
        assert!(rule_findings(&lint(&graph, 50), "fk-type-mismatch").is_empty());
        metadata
            .columns
            .get_mut(&id("app.parent.id"))
            .unwrap()
            .data_type = "unknown".into();
        graph.set_schema_metadata(metadata);
        let report = lint(&graph, 50);
        assert_eq!(
            rule_findings(&report, "fk-type-mismatch")[0].status,
            LintStatus::Unverified
        );
    }

    /// `REFERENCES parent`처럼 대상 컬럼을 생략한 FK는 대상 테이블의 PK로 대조한다.
    #[test]
    fn omitted_target_columns_resolve_to_the_referenced_primary_key() {
        let mut graph = rule_fixture("BIGINT", true);
        let mut metadata = graph.schema_metadata().unwrap().clone();
        let fk = metadata
            .foreign_keys
            .get_mut(&id("app.child.child_fk"))
            .unwrap();
        fk.target_columns.clear();
        graph.set_schema_metadata(metadata.clone());
        let report = lint(&graph, 50);
        let mismatch = rule_findings(&report, "fk-type-mismatch");
        assert_eq!(mismatch[0].status, LintStatus::Confirmed, "{report:?}");
        assert!(mismatch[0].message.contains("app.parent.id"));
        // 대상 PK도 모르면 미확인으로 남긴다.
        metadata
            .columns
            .get_mut(&id("app.parent.id"))
            .unwrap()
            .pk_position = 0;
        graph.set_schema_metadata(metadata);
        let report = lint(&graph, 50);
        assert_eq!(
            rule_findings(&report, "fk-type-mismatch")[0].status,
            LintStatus::Unverified
        );
    }

    #[test]
    fn missing_primary_key_is_confirmed_only_in_a_complete_catalog() {
        let report = lint(&rule_fixture("integer", true), 50);
        let missing = rule_findings(&report, "table-without-primary-key");
        // 뷰(app.report)와 PK가 있는 테이블은 대상이 아니다.
        assert_eq!(
            missing
                .iter()
                .map(|f| f.subject.as_str())
                .collect::<Vec<_>>(),
            ["app.nopk"]
        );
        assert_eq!(missing[0].status, LintStatus::Confirmed);
        assert!(missing[0].advisory);
        // 확정이어도 참고용이라 strict 실패 기준에는 들어가지 않는다.
        assert_eq!(report.blocking_count, 0, "{report:?}");
        let incomplete = lint(&rule_fixture("integer", false), 50);
        assert_eq!(
            rule_findings(&incomplete, "table-without-primary-key")[0].status,
            LintStatus::Unverified
        );
    }

    /// 컬럼 메타데이터가 없는 테이블(컬럼 0개)도 PK 부재 대상이다.
    #[test]
    fn table_without_column_metadata_is_still_checked() {
        let mut graph = rule_fixture("integer", true);
        graph.add_vertex(Vertex {
            id: id("app.audit"),
            kind: VertexKind::Table,
            name: "audit".into(),
            schema: "app".into(),
        });
        let report = lint(&graph, 50);
        let subjects: Vec<_> = rule_findings(&report, "table-without-primary-key")
            .iter()
            .map(|f| f.subject.as_str())
            .collect();
        assert_eq!(subjects, ["app.audit", "app.nopk"]);
    }

    /// 제약이 받치는 인덱스는 중복 후보가 아니라 기준으로 보고된다.
    #[test]
    fn constraint_backed_index_is_the_reference_not_the_candidate() {
        let mut graph = rule_fixture("integer", true);
        for (raw, kind) in [
            ("app.child.z_key", VertexKind::Index),
            ("app.child.a_other", VertexKind::Index),
        ] {
            graph.add_vertex(Vertex {
                id: id(raw),
                kind,
                name: raw.rsplit('.').next().unwrap().into(),
                schema: "app".into(),
            });
        }
        graph.add_vertex(Vertex {
            id: id("app.child.z_key@constraint"),
            kind: VertexKind::Constraint,
            name: "z_key".into(),
            schema: "app".into(),
        });
        graph.add_edge(schemagraph_core::Edge {
            from: id("app.child"),
            to: id("app.child.z_key@constraint"),
            kind: schemagraph_core::EdgeKind::Contains,
            evidence: vec![],
        });
        let mut metadata = graph.schema_metadata().unwrap().clone();
        for raw in ["app.child.z_key", "app.child.a_other"] {
            metadata.indexes.insert(
                id(raw),
                IndexMetadata {
                    table: id("app.child"),
                    columns: vec![id("app.child.id")],
                    unique: true,
                    has_predicate: false,
                    complete: true,
                },
            );
        }
        graph.set_schema_metadata(metadata);
        let report = lint(&graph, 50);
        let duplicate: Vec<_> = rule_findings(&report, "duplicate-index")
            .into_iter()
            .filter(|f| f.columns == [id("app.child.id")])
            .collect();
        assert_eq!(duplicate[0].subject.as_str(), "app.child.a_other");
        assert!(duplicate[0].message.contains("app.child.z_key"));
    }

    #[test]
    fn duplicate_index_is_unverified_without_lowering_completeness() {
        let report = lint(&rule_fixture("integer", true), 50);
        let duplicates = rule_findings(&report, "duplicate-index");
        // i3는 유일성, i4는 조건이 달라 제외되고 i2만 i1의 중복 후보다.
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].subject.as_str(), "app.child.i2");
        assert!(duplicates[0].message.contains("app.child.i1"));
        assert_eq!(duplicates[0].status, LintStatus::Unverified);
        assert!(report.complete, "{report:?}");
    }

    /// 여러 테이블을 담은 완전한 카탈로그를 만든다. 컬럼은 (이름, pk_position)이다.
    ///
    /// 테이블 이름을 서로의 접두사로 골라(`orders`·`orders_archive`) 문자열 접두 범위로
    /// 묶는 색인이 다른 테이블의 사실을 섞으면 드러나게 한다.
    fn tables_fixture(tables: &[(&str, &[(&str, u32)])]) -> (Graph, SchemaMetadata) {
        let mut graph = Graph::new();
        let mut metadata = SchemaMetadata {
            catalog_complete: true,
            ..SchemaMetadata::default()
        };
        let vertex = |raw: String, kind, name: &str| Vertex {
            id: id(&raw),
            kind,
            name: name.into(),
            schema: "app".into(),
        };
        for (table, columns) in tables {
            graph.add_vertex(vertex(format!("app.{table}"), VertexKind::Table, table));
            for (column, pk_position) in *columns {
                let raw = format!("app.{table}.{column}");
                graph.add_vertex(vertex(raw.clone(), VertexKind::Column, column));
                metadata.columns.insert(
                    id(&raw),
                    ColumnMetadata {
                        data_type: "integer".into(),
                        nullable: *pk_position == 0,
                        ordinal: 1,
                        pk_position: *pk_position,
                    },
                );
            }
        }
        (graph, metadata)
    }

    /// 테이블에 인덱스 메타데이터와 정점을 더한다.
    fn add_index(
        graph: &mut Graph,
        metadata: &mut SchemaMetadata,
        (table, name): (&str, &str),
        columns: &[&str],
        complete: bool,
    ) {
        let raw = format!("app.{table}.{name}");
        graph.add_vertex(Vertex {
            id: id(&raw),
            kind: VertexKind::Index,
            name: name.into(),
            schema: "app".into(),
        });
        metadata.indexes.insert(
            id(&raw),
            IndexMetadata {
                table: id(&format!("app.{table}")),
                columns: columns
                    .iter()
                    .map(|column| id(&format!("app.{table}.{column}")))
                    .collect(),
                unique: false,
                has_predicate: false,
                complete,
            },
        );
    }

    /// 완전한 FK 메타데이터와 제약 정점을 더한다. 대상 컬럼을 비우면 대상 PK를 쓴다.
    fn add_foreign_key(
        graph: &mut Graph,
        metadata: &mut SchemaMetadata,
        (table, name): (&str, &str),
        columns: &[&str],
        (target, target_columns): (&str, &[&str]),
    ) {
        let raw = format!("app.{table}.{name}");
        graph.add_vertex(Vertex {
            id: id(&raw),
            kind: VertexKind::Constraint,
            name: name.into(),
            schema: "app".into(),
        });
        let members = |owner: &str, names: &[&str]| -> Vec<VertexId> {
            names
                .iter()
                .map(|column| id(&format!("app.{owner}.{column}")))
                .collect()
        };
        metadata.foreign_keys.insert(
            id(&raw),
            ForeignKeyMetadata {
                table: id(&format!("app.{table}")),
                columns: members(table, columns),
                target_table: Some(id(&format!("app.{target}"))),
                target_columns: members(target, target_columns),
                complete: true,
            },
        );
    }

    /// 다른 테이블의 PK·완전 인덱스는 FK를 덮지 못하고, 다른 테이블의 불완전 인덱스는
    /// 확정 판정을 미확인으로 낮추지 못한다.
    #[test]
    fn other_tables_keys_and_incomplete_indexes_do_not_leak_into_fk_coverage() {
        let (mut graph, mut metadata) = tables_fixture(&[
            ("customers", &[("id", 1)]),
            ("orders", &[("id", 1), ("customer_id", 0)]),
            ("orders_archive", &[("customer_id", 1), ("id", 0)]),
        ]);
        add_index(
            &mut graph,
            &mut metadata,
            ("orders_archive", "archive_customer"),
            &["customer_id"],
            true,
        );
        add_index(
            &mut graph,
            &mut metadata,
            ("orders_archive", "archive_partial"),
            &["id"],
            false,
        );
        add_index(
            &mut graph,
            &mut metadata,
            ("customers", "c"),
            &["id"],
            false,
        );
        add_foreign_key(
            &mut graph,
            &mut metadata,
            ("orders", "orders_fk"),
            &["customer_id"],
            ("customers", &["id"]),
        );
        // orders_archive의 FK는 자기 PK prefix로 덮인다 — 같은 테이블의 불완전 인덱스와 무관하다.
        add_foreign_key(
            &mut graph,
            &mut metadata,
            ("orders_archive", "archive_fk"),
            &["customer_id"],
            ("customers", &["id"]),
        );
        graph.set_schema_metadata(metadata);
        let report = lint(&graph, 50);
        let prefix = prefix_findings(&report);
        assert_eq!(
            prefix
                .iter()
                .map(|f| (f.subject.as_str(), f.status))
                .collect::<Vec<_>>(),
            [("app.orders.orders_fk", LintStatus::Confirmed)],
            "{report:?}"
        );
        assert!(report.complete, "{report:?}");
    }

    /// PK 위치가 1..n으로 이어지지 않으면 prefix를 판정하지 않는다. 다른 테이블의 PK
    /// 위치가 구멍을 메우는 것처럼 보이면 안 된다.
    #[test]
    fn primary_key_position_gap_stays_unverified_across_tables() {
        let (mut graph, mut metadata) = tables_fixture(&[
            ("lines", &[("a", 1), ("b", 3)]),
            ("lines2", &[("c", 2)]),
            ("target", &[("id", 1)]),
        ]);
        add_foreign_key(
            &mut graph,
            &mut metadata,
            ("lines", "lines_fk"),
            &["a"],
            ("target", &["id"]),
        );
        graph.set_schema_metadata(metadata);
        let report = lint(&graph, 50);
        let prefix = prefix_findings(&report);
        assert_eq!(prefix.len(), 1, "{report:?}");
        assert_eq!(prefix[0].status, LintStatus::Unverified);
        assert!(!report.complete, "{report:?}");
    }

    /// 대상 컬럼을 생략한 FK는 대상 테이블의 PK만 쓴다 — 이름이 비슷한 다른 테이블의
    /// PK(다른 타입)를 대조하면 거짓 타입 불일치가 난다.
    #[test]
    fn omitted_target_columns_use_only_the_referenced_tables_primary_key() {
        let (mut graph, mut metadata) = tables_fixture(&[
            ("parent", &[("id", 1)]),
            ("parent_archive", &[("id", 1)]),
            ("child", &[("parent_id", 0)]),
        ]);
        metadata
            .columns
            .get_mut(&id("app.parent_archive.id"))
            .unwrap()
            .data_type = "bigint".into();
        add_foreign_key(
            &mut graph,
            &mut metadata,
            ("child", "child_fk"),
            &["parent_id"],
            ("parent", &[]),
        );
        graph.set_schema_metadata(metadata);
        let report = lint(&graph, 50);
        assert!(
            rule_findings(&report, "fk-type-mismatch").is_empty(),
            "{report:?}"
        );
    }

    /// FK 판정은 메타데이터 항목마다 상수 번만 본다. FK마다 전체 컬럼·인덱스를 다시
    /// 훑으면 테이블 1만 개에서 수십 초가 걸리는데, 시간 대신 방문 수로 고정한다.
    #[test]
    fn fk_coverage_examines_each_metadata_entry_a_bounded_number_of_times() {
        let names: Vec<String> = (0..60).map(|number| format!("t{number:03}")).collect();
        let columns: &[(&str, u32)] = &[("c0", 1), ("c1", 0), ("c2", 0), ("c3", 0)];
        let tables: Vec<(&str, &[(&str, u32)])> =
            names.iter().map(|name| (name.as_str(), columns)).collect();
        let (mut graph, mut metadata) = tables_fixture(&tables);
        for (number, name) in names.iter().enumerate() {
            add_index(&mut graph, &mut metadata, (name, "idx"), &["c1"], true);
            if number > 0 {
                let target = names[number - 1].as_str();
                add_foreign_key(
                    &mut graph,
                    &mut metadata,
                    (name, "fk"),
                    &["c1"],
                    (target, &[]),
                );
            }
        }
        let entries = metadata.columns.len() + metadata.indexes.len();
        graph.set_schema_metadata(metadata);
        take_metadata_visits();
        let report = lint(&graph, 500);
        let visits = take_metadata_visits();
        assert!(prefix_findings(&report).is_empty(), "{report:?}");
        assert!(
            visits <= 2 * entries,
            "visited {visits} metadata entries for {entries} entries"
        );
    }
}
