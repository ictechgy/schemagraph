//! schemagraph-core — 스키마 의존성 그래프 도메인.
//!
//! 이 크레이트는 외부 의존성이 없다. 그래프 도메인이 순수해야 분석 계층 전체를
//! DB 없이 테스트할 수 있다(DESIGN.md "모듈 레이아웃" 절).
//!
//! 간선 방향 규약: `from`이 의존하는 쪽, `to`가 의존 대상이다.
//! `orders -> customers`는 "orders가 customers를 참조한다"는 뜻이다.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod diagnostics;
mod merge;
pub use merge::{merge_graphs, merged_sources, namespaced_id, split_namespaced_id};
mod schema_metadata;
pub use diagnostics::{
    cap_candidates, AnalysisState, Diagnostic, ObjectAnalysis, Origin, SourceLocation,
};
pub use schema_metadata::{ColumnMetadata, ForeignKeyMetadata, IndexMetadata, SchemaMetadata};

/// SQL 근거를 실제 간선에만 연결하기 위한 식별 키다.
pub type OriginKey = (VertexId, VertexId, EdgeKind);

/// 질의와 출력의 집계 단위.
///
/// CLI의 `column` 레벨은 `Member`로 매핑한다. 컬럼이 의존성을 가지는 사실상
/// 유일한 멤버지만, 트리거·인덱스·제약도 같은 층에 둔다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// 스키마 단위 — 가장 거친 뷰.
    Schema,
    /// 테이블·뷰·루틴 등 객체 단위.
    Object,
    /// 컬럼·인덱스·제약·트리거 등 소유된 멤버 단위 — 가장 자세한 레벨.
    Member,
}

/// 정점의 종류. 직렬화 문자열은 export 크레이트가 소유한다 — 도메인이
/// 와이어 형식에 묶이지 않게 하기 위해서다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VertexKind {
    Schema,
    Table,
    View,
    MaterializedView,
    Sequence,
    Type,
    Synonym,
    Column,
    Index,
    Constraint,
    Trigger,
    Function,
    Procedure,
    Package,
    /// 파일에서 명시적으로 수집한 애플리케이션 SQL 사용처다.
    Query,
}

/// SQL의 한 자리에서 같은 이름으로 서로 바꿔 쓸 수 있는 정점 종류의 묶음이다.
///
/// `FROM orders`는 함수 `orders()`를 가리킬 수 없고 `orders()` 호출은 테이블을 가리킬 수 없다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReferenceClass {
    /// 테이블·뷰·시노님·시퀀스. 시퀀스도 `SELECT last_value FROM q`로 읽으므로 관계와 가르지 않는다.
    Relation,
    /// 함수·프로시저·패키지.
    Routine,
    /// 이름으로 읽거나 부르는 대상이 아닌 정점.
    Other,
}

impl VertexKind {
    /// 이름이 같은 다른 정점과 바꿔 가리킬 수 있는 종류의 묶음.
    pub fn reference_class(self) -> ReferenceClass {
        match self {
            VertexKind::Table
            | VertexKind::View
            | VertexKind::MaterializedView
            | VertexKind::Synonym
            | VertexKind::Sequence => ReferenceClass::Relation,
            VertexKind::Function | VertexKind::Procedure | VertexKind::Package => {
                ReferenceClass::Routine
            }
            _ => ReferenceClass::Other,
        }
    }

    /// 이 정점이 속하는 집계 레벨.
    pub fn level(self) -> Level {
        match self {
            VertexKind::Schema => Level::Schema,
            VertexKind::Column
            | VertexKind::Index
            | VertexKind::Constraint
            | VertexKind::Trigger => Level::Member,
            _ => Level::Object,
        }
    }
}

/// 정점의 정규 식별자. 표시 형태는 `schema.object[.member]`다.
///
/// 이름 컴포넌트의 구분자는 canonical escaping되어 마지막 `.`가 계층
/// 구분자로만 남는다. `from_raw`로 읽은 graph v1의 legacy id는 원문 그대로
/// 유지하므로 새 정점 생성자와 읽기 호환 경로를 구분한다.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VertexId(Arc<str>);

/// 시그니처가 매개변수가 없다고 적었는가. 문서는 인자 없는 목록을 `""`로도 `"()"`로도 적는다.
pub fn is_empty_signature(signature: &str) -> bool {
    let signature = signature.trim();
    signature
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or(signature)
        .trim()
        .is_empty()
}

/// 매개변수가 없는 시그니처(`""`·`" "`·`"()"`)를 생략한 것과 같게 본다.
///
/// 정점 id, 중복 판정, diff의 짝짓기, review 지문이 모두 이 규칙을 쓴다. 한 곳만 다르면 같은 routine이 다른
/// 대상으로 갈리거나 다른 routine이 한 대상으로 합쳐진다.
pub fn normalized_signature(signature: Option<&str>) -> Option<&str> {
    signature.filter(|signature| !is_empty_signature(signature))
}

impl VertexId {
    /// 이름 컴포넌트에서 id 구분자로 쓰이는 문자를 percent-escape한다.
    ///
    /// 기존 단순 이름은 그대로 두어 `schema.table`과 `fn(integer)`의
    /// canonical 표기를 유지하고, literal 구분자는 새 정점끼리 충돌하지
    /// 않게 만든다. `%`도 먼저 escape하므로 이미 escape처럼 보이는 입력과
    /// 실제 reserved 문자를 혼동하지 않는다.
    fn component(name: &str) -> String {
        let mut escaped = String::with_capacity(name.len());
        for character in name.chars() {
            let byte = character as u32;
            if matches!(byte, 0x2e | 0x25 | 0x40 | 0x3a | 0x28 | 0x29) {
                escaped.push('%');
                escaped.push(char::from(b"0123456789ABCDEF"[(byte >> 4) as usize]));
                escaped.push(char::from(b"0123456789ABCDEF"[(byte & 0x0f) as usize]));
            } else {
                escaped.push(character);
            }
        }
        escaped
    }

    fn routine_component(name: &str, signature: Option<&str>) -> String {
        let name = Self::component(name);
        match normalized_signature(signature) {
            Some(signature) => format!("{name}({})", Self::component(signature)),
            None => name,
        }
    }

    /// 스키마 정점의 id.
    pub fn schema(name: &str) -> Self {
        Self(Arc::from(Self::component(name)))
    }

    /// 스키마 아래 객체의 id.
    pub fn object(schema: &str, name: &str) -> Self {
        Self(format!("{}.{}", Self::component(schema), Self::component(name)).into())
    }

    /// 객체 아래 멤버의 id.
    pub fn member(schema: &str, parent: &str, name: &str) -> Self {
        Self(
            format!(
                "{}.{}.{}",
                Self::component(schema),
                Self::component(parent),
                Self::component(name)
            )
            .into(),
        )
    }

    /// 함수·프로시저·쿼리 routine의 canonical id를 만든다.
    ///
    /// signature 괄호는 wire id의 구분자로 유지하고, 이름·signature 내부의
    /// reserved 문자는 각각 escape한다. package가 있으면 member와 같은
    /// 세 단계 id가 된다.
    pub fn routine(
        schema: &str,
        package: Option<&str>,
        name: &str,
        signature: Option<&str>,
    ) -> Self {
        let prefix = match package {
            Some(package) => format!("{}.{}", Self::component(schema), Self::component(package)),
            None => Self::component(schema),
        };
        Self(format!("{prefix}.{}", Self::routine_component(name, signature)).into())
    }

    /// 와이어에 실린 id 문자열을 그대로 복원한다. graph.json을 읽을 때만
    /// 쓴다 — 새 정점을 만들 때는 schema/object/member 생성자를 써야
    /// 형식이 보장된다.
    pub fn from_raw(id: &str) -> Self {
        Self(Arc::from(id))
    }

    /// 표시 문자열.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 한 단계 위 조상의 id. 최상위(스키마)면 None.
    pub fn parent(&self) -> Option<VertexId> {
        self.0.rfind('.').map(|i| Self(Arc::from(&self.0[..i])))
    }
}

impl std::fmt::Display for VertexId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 간선 종류.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeKind {
    /// 선언된 외래 키.
    References,
    /// 몸체 파싱으로 유도된 읽기(view·routine → 테이블/컬럼).
    Reads,
    /// 몸체 파싱으로 유도된 쓰기.
    Writes,
    /// routine → routine 호출.
    Calls,
    /// trigger → 발화 대상 테이블.
    Fires,
    /// 컬럼 기본값·routine의 시퀀스 사용.
    UsesSequence,
    /// 컬럼 → UDT/enum 타입 사용.
    UsesType,
    /// 소유 관계(schema→object→member). **담는 관계는 쓰는 관계가 아니다** —
    /// 의존성 질의에 섞지 않는다.
    Contains,
    /// 선언되지 않은 관계의 이름 규칙 추정. 탐색 보조이지 판정 근거가 아니다.
    Inferred,
    /// 출력 컬럼 값의 유래. 조건절에서 읽은 컬럼과 구별한다.
    DerivesFrom,
    /// DB가 보고했거나 컬럼 DEFAULT에서 해석했으나 읽기·쓰기 등으로 분류할 수 없는 의존성.
    DependsOn,
}

impl EdgeKind {
    /// 도달성·순환·impact 같은 구조적 의존성 질의에 포함되는 간선인가.
    ///
    /// `Contains`는 소유 관계라 제외하고, `Inferred`는 추정이라 판정 근거로
    /// 쓰지 않는다(탐색 출력에는 kind 라벨과 함께 보인다).
    pub fn is_dependency(self) -> bool {
        !matches!(self, EdgeKind::Contains | EdgeKind::Inferred)
    }
}

/// 정점의 사용 통계 — DB가 리셋 이후 관측한 작업량.
///
/// 통계는 "since 이후만 유효하다"는 게 계약의 핵심이다: 리셋 직후면 0도
/// 미사용이 아니고, since가 없으면 소비자가 0을 오독할 수 있다(AGENTS.md
/// "사용 통계를 단독 증거로 쓰지 마세요"). 그래서 판정 근거가 아니라
/// 소비자가 스스로 무게를 재는 증거로 둔다.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Usage {
    /// 통계 유효 시작 시점(카탈로그가 보고한 리셋·재시작 시각). 모르면 None.
    pub since: Option<String>,
    /// 관측된 읽기 작업량(스캔·fetch 계열의 방언별 합산 — 단위는 정점 kind에
    /// 따라 다르므로 서로 다른 kind끼리 비교하지 않는다).
    pub reads: u64,
    /// 관측된 쓰기 작업량(insert·update·delete 계열 합산).
    pub writes: u64,
    /// 테이블 스캔 횟수(순차·인덱스 스캔 합). `reads`가 가져온 튜플 수라서 늘
    /// 비어 있는 채로 폴링되는 테이블은 reads 0이지만 스캔은 쌓인다 — 미사용
    /// 판정은 이 값을 본다. 수집하지 않는 방언·옛 문서는 None.
    pub scans: Option<u64>,
    /// routine 누적 실행 시간 ms(중첩 호출 포함). routine이 아니면 None.
    pub total_ms: Option<f64>,
    /// routine 자기 실행 시간 ms(중첩 호출 제외) — 비용 핫스팟 판별용.
    pub self_ms: Option<f64>,
}

/// 간선이 어느 증거 계층에서 왔는지(DESIGN.md "세 개의 증거 계층").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EvidenceLayer {
    /// 카탈로그가 선언한 사실.
    Catalog,
    /// SQL 몸체 파싱으로 유도.
    BodyParse,
    /// 사용 통계 관측.
    Stats,
    /// 이름 규칙 추정.
    Inferred,
}

/// 간선의 근거 한 건. 같은 (from, to, kind) 간선이 여러 근거로 성립할 수
/// 있어(FK 컬럼 쌍이 둘인 경우 등) 목록으로 둔다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub layer: EvidenceLayer,
    /// 사람이 읽는 근거 설명. 예: "fk orders.customer_id -> customers.id".
    pub detail: String,
}

/// 컬럼 DEFAULT가 부르는 대상을 하나로 고르지 못했다는 진단의 코드.
pub const DEFAULT_PARTIAL_CODE: &str = "SG_DEFAULT_PARTIAL";

/// 방향 간선 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub from: VertexId,
    pub to: VertexId,
    pub kind: EdgeKind,
    pub evidence: Vec<Evidence>,
}

impl Edge {
    /// 뷰가 자기 트리거를 발화하는 관계인가. 객체 레벨 투영에서만 자기 루프가 된다.
    ///
    /// 그 뷰를 살아 있게 하는 근거지만, 트리거와 뷰 사이의 간선 하나를 접은 것이라 순환이나 규칙 위반은 아니다.
    pub fn is_own_trigger(&self) -> bool {
        self.kind == EdgeKind::Fires && self.from == self.to
    }

    /// 컬럼 DEFAULT가 부르는 함수와의 관계인가.
    ///
    /// 객체 레벨로 투영하면 출발점이 컬럼에서 객체로 바뀌어 id로는 알 수 없다. 식을 읽어 만드는 `DependsOn`은
    /// DEFAULT뿐이고, 서버 카탈로그가 알려 준 의존은 층이 다르다. 근거 문구는 이름을 그대로 담으므로 보지 않는다.
    pub fn is_column_default(&self) -> bool {
        self.kind == EdgeKind::DependsOn
            && self
                .evidence
                .iter()
                .any(|evidence| evidence.layer == EvidenceLayer::BodyParse)
    }
}

/// 정점.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vertex {
    pub id: VertexId,
    pub kind: VertexKind,
    /// 한정 없는 말단 이름(표시용).
    pub name: String,
    /// 소속 스키마 이름.
    pub schema: String,
}

/// 의존성 그래프. 산출물 그 자체다 — 나머지는 전부 이 위의 질의다.
///
/// 모든 컬렉션은 BTreeMap/BTreeSet이라 반복 순서가 결정적이다.
/// `limitations`는 이 그래프를 만들면서 실측된 분석 한계다.
#[derive(Debug, Default, Clone)]
pub struct Graph {
    vertices: BTreeMap<VertexId, Vertex>,
    out_edges: BTreeMap<VertexId, Vec<Edge>>,
    in_edges: BTreeMap<VertexId, Vec<Edge>>,
    /// 인접 차수가 큰 정점에서도 중복 간선을 선형 검색하지 않는다.
    edge_slots: BTreeMap<OriginKey, (usize, usize)>,
    limitations: Vec<String>,
    /// 정점별 사용 통계 — 정점에 안 박고 따로 두는 이유: usage는 정점의
    /// 정체성이 아니라 관측 부속물이라, 없는 것(미수집)과 0(미사용 관측)을
    /// Option으로 구분해야 한다.
    usage: BTreeMap<VertexId, Usage>,
    analysis: BTreeMap<VertexId, ObjectAnalysis>,
    origins: BTreeMap<OriginKey, BTreeSet<Origin>>,
    schema_metadata: Option<SchemaMetadata>,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    /// 메타데이터가 없는 구버전·투영 그래프를 성공한 빈 검사로 오인하지 않게 한다.
    pub fn schema_metadata(&self) -> Option<&SchemaMetadata> {
        self.schema_metadata.as_ref()
    }

    /// 전송 경계에서 확인한 카탈로그 사실을 그래프와 함께 유지한다.
    pub fn set_schema_metadata(&mut self, metadata: SchemaMetadata) {
        self.schema_metadata = Some(metadata);
    }

    /// 같은 분석 입력의 진단 순서와 중복이 출력 바이트를 바꾸지 않게 한다.
    ///
    /// 진단 후보는 이 그래프의 정점만 남긴다. 다른 그래프에서 옮겨 온 id(namespace가 다른
    /// 병합 입력, 손으로 고친 graph.json)가 남으면 `dead`가 후보 근거를 잃은 채 그 사실을
    /// 모르므로, 버린 수를 limitation으로 알린다.
    pub fn set_analysis(&mut self, id: VertexId, mut analysis: ObjectAnalysis) {
        if !self.vertices.contains_key(&id) {
            self.add_limitation(format!(
                "analysis target {id} does not exist; annotation omitted"
            ));
            return;
        }
        let mut dropped = 0usize;
        for diagnostic in &mut analysis.diagnostics {
            diagnostic.candidates.sort();
            diagnostic.candidates.dedup();
            let named = diagnostic.candidates.len();
            diagnostic
                .candidates
                .retain(|candidate| self.vertices.contains_key(candidate));
            dropped += named - diagnostic.candidates.len();
        }
        if dropped > 0 {
            self.add_limitation(format!(
                "analysis {id}: dropped {dropped} diagnostic candidate(s) that are not graph vertices"
            ));
        }
        analysis.diagnostics.sort();
        analysis.diagnostics.dedup();
        self.analysis.insert(id, analysis);
    }

    /// 객체가 아예 분석되지 않은 경우와 성공한 빈 결과를 구별한다.
    pub fn analysis(&self) -> &BTreeMap<VertexId, ObjectAnalysis> {
        &self.analysis
    }

    /// 존재하는 간선에만 원문 근거를 연결해 유령 참조를 막는다.
    ///
    /// 간선 존재는 간선 색인으로 확인한다 — origin마다 owner의 outgoing을 훑으면 넓은
    /// 뷰·대형 프로시저처럼 출차수가 큰 owner에서 O(origin × 출차수)가 된다.
    pub fn add_origin(&mut self, key: OriginKey, origin: Origin) {
        if self.edge_slots.contains_key(&key) {
            self.origins.entry(key).or_default().insert(origin);
        } else {
            self.add_limitation(format!(
                "origin edge {} -> {} does not exist; annotation omitted",
                key.0, key.1
            ));
        }
    }

    /// 근거를 별도로 보관해 인접 리스트마다 원문 위치를 복제하지 않는다.
    pub fn origins(&self) -> &BTreeMap<OriginKey, BTreeSet<Origin>> {
        &self.origins
    }

    /// 이 그래프의 분석 한계(실측). 소비자가 "없는 것"과 "못 본 것"을
    /// 구분하도록 모든 응답에 그대로 실어야 한다.
    pub fn limitations(&self) -> &[String] {
        &self.limitations
    }

    pub fn add_limitation(&mut self, limitation: impl Into<String>) {
        self.limitations.push(limitation.into());
    }

    /// 정점의 사용 통계를 싣는다. 같은 정점에 다시 오면 최신 것으로 — reader
    /// 경로가 둘 이상이면 나중 관측이 이기게 한다.
    pub fn set_usage(&mut self, id: VertexId, usage: Usage) {
        self.usage.insert(id, usage);
    }

    /// 정점의 사용 통계. None은 "관측 안 함"이지 "0 관측"이 아니다.
    pub fn usage(&self, id: &VertexId) -> Option<&Usage> {
        self.usage.get(id)
    }

    /// id 순으로 정렬된 (정점 id, usage) 쌍.
    pub fn usages(&self) -> impl Iterator<Item = (&VertexId, &Usage)> {
        self.usage.iter()
    }

    /// 정점 추가. 같은 id가 다시 오면 처음 것을 유지한다 — reader가 같은
    /// 객체를 두 경로로 발견해도 그래프가 두 개로 갈라지지 않게 한다.
    pub fn add_vertex(&mut self, vertex: Vertex) {
        self.vertices.entry(vertex.id.clone()).or_insert(vertex);
    }

    /// 간선 추가. 같은 (from, to, kind)가 이미 있으면 evidence만 합친다 —
    /// 컬럼 쌍이 여러 개인 FK가 간선 여러 개로 보이지 않게 한다.
    /// 병합은 in/out 양쪽 인덱스에 적용한다 — 한쪽만 합치면 질의 방향에 따라
    /// 보이는 근거가 달라진다.
    pub fn add_edge(&mut self, edge: Edge) {
        let (key, edge) = self.prepared_edge(edge);
        match self.edge_slots.get(&key) {
            Some(&slots) => self.merge_into_slots(slots, &key, edge.evidence),
            None => self.insert_new_edge(key, edge),
        }
    }

    /// 간선 여러 개를 차례로 add_edge한 것과 같은 그래프를 만든다.
    ///
    /// 처음 나온 간선은 바로 넣어 인접 리스트 순서(첫 등장 순)를 지키고, 이미 있는
    /// 간선의 근거는 키별로 모았다가 마지막에 키마다 한 번만 병합한다. 투영·graph.json
    /// 적재처럼 한 간선에 근거가 많이 모이는 호출자가 근거 도착 순서와 무관하게
    /// O(k log k)로 끝나게 하려는 것이다.
    pub fn add_edges(&mut self, edges: impl IntoIterator<Item = Edge>) {
        let mut repeated: BTreeMap<OriginKey, Vec<Evidence>> = BTreeMap::new();
        for edge in edges {
            let (key, edge) = self.prepared_edge(edge);
            if self.edge_slots.contains_key(&key) {
                repeated.entry(key).or_default().extend(edge.evidence);
            } else {
                self.insert_new_edge(key, edge);
            }
        }
        for (key, mut evidence) in repeated {
            evidence.sort_by(evidence_order);
            // 모은 근거의 키는 위에서 슬롯이 있음을 확인했고 슬롯은 지워지지 않는다.
            let slots = self.edge_slots[&key];
            self.merge_into_slots(slots, &key, evidence);
        }
    }

    /// 정점의 공유 문자열로 id를 바꾸고 근거를 정렬한 간선과 그 키.
    fn prepared_edge(&self, mut edge: Edge) -> (OriginKey, Edge) {
        // 정점의 공유 문자열을 사용해 양방향 인덱스마다 id 본문을 복제하지 않는다.
        if let Some(vertex) = self.vertex(&edge.from) {
            edge.from = vertex.id.clone();
        }
        if let Some(vertex) = self.vertex(&edge.to) {
            edge.to = vertex.id.clone();
        }
        edge.evidence.sort_by(evidence_order);
        ((edge.from.clone(), edge.to.clone(), edge.kind), edge)
    }

    /// 이미 있는 간선의 in/out 근거에 정렬된 새 근거를 합친다.
    fn merge_into_slots(
        &mut self,
        (out_slot, in_slot): (usize, usize),
        key: &OriginKey,
        additions: Vec<Evidence>,
    ) {
        // 슬롯은 간선 추가 때만 만들어지고 기존 인접 리스트 순서는 바꾸지 않는다.
        // in/out 근거는 늘 같은 목록이라 같은 병합을 양쪽에 적용한다 — 병합마다 한쪽
        // 목록을 통째로 복제하면 근거가 k개 쌓이는 간선에서 O(k²)가 된다.
        let incoming = &mut self
            .in_edges
            .get_mut(&key.1)
            .expect("edge slot has incoming adjacency")[in_slot];
        merge_sorted_evidence(&mut incoming.evidence, additions.clone());
        let outgoing = &mut self
            .out_edges
            .get_mut(&key.0)
            .expect("edge slot has outgoing adjacency")[out_slot];
        merge_sorted_evidence(&mut outgoing.evidence, additions);
    }

    /// 새 간선을 양쪽 인접 리스트 끝에 붙이고 그 위치를 슬롯으로 기록한다.
    fn insert_new_edge(&mut self, key: OriginKey, edge: Edge) {
        // 슬롯은 목록 길이만 보므로, 테스트가 세는 인접 목록 탐색량에 넣지 않는다.
        let out_slot = self.out_edges.get(&edge.from).map_or(0, Vec::len);
        let in_slot = self.in_edges.get(&edge.to).map_or(0, Vec::len);
        self.edge_slots.insert(key, (out_slot, in_slot));
        self.in_edges
            .entry(edge.to.clone())
            .or_default()
            .push(edge.clone());
        self.out_edges
            .entry(edge.from.clone())
            .or_default()
            .push(edge);
    }

    pub fn vertex(&self, id: &VertexId) -> Option<&Vertex> {
        self.vertices.get(id)
    }

    /// id 순으로 정렬된 정점들.
    pub fn vertices(&self) -> impl Iterator<Item = &Vertex> {
        self.vertices.values()
    }

    /// (from, to, kind) 순으로 정렬된 모든 간선.
    pub fn edges(&self) -> Vec<&Edge> {
        let mut edges: Vec<&Edge> = self.out_edges.values().flatten().collect();
        edges.sort_by(|a, b| (&a.from, &a.to, a.kind).cmp(&(&b.from, &b.to, b.kind)));
        edges
    }

    /// 정점에서 나가는 간선(from = 의존하는 쪽).
    ///
    /// 테스트 빌드는 돌려준 목록 길이를 인접 간선 탐색량으로 센다. 간선 색인 대신 인접
    /// 목록을 훑는 회귀(origin마다 outgoing 확인 등)가 생기면 이 합이 차수에 비례해 는다.
    pub fn outgoing(&self, id: &VertexId) -> &[Edge] {
        let edges = self.out_edges.get(id).map(Vec::as_slice).unwrap_or(&[]);
        #[cfg(test)]
        work::scanned(edges.len());
        edges
    }

    /// 정점으로 들어오는 간선(to = 의존 대상).
    ///
    /// 테스트 빌드는 outgoing과 같이 돌려준 목록 길이를 탐색량으로 센다. 조상을 찾을 때마다
    /// incoming을 다시 거르는 회귀가 생기면 hot 정점의 진입 차수만큼 는다.
    pub fn incoming(&self, id: &VertexId) -> &[Edge] {
        let edges = self.in_edges.get(id).map(Vec::as_slice).unwrap_or(&[]);
        #[cfg(test)]
        work::scanned(edges.len());
        edges
    }

    /// 모든 정점을 주어진 레벨의 조상으로 사상한 투영 그래프.
    ///
    /// Member → Object → Schema로 부모를 따라 올라간다. 사상 결과
    /// 양 끝이 같은 간선(자기 루프)과, 그 레벨보다 위에 조상이 없는 정점
    /// (Member 레벨에서 object 등)은 사라진다. 뷰의 트리거가 뷰에 거는 `Fires`만 뷰의 자기 간선으로
    /// 남는다(`Edge::is_own_trigger`). `limitations`는 그대로 계승한다.
    pub fn project(&self, level: Level) -> Graph {
        let mut ancestors = Ancestors::new(self, level);
        let mut projected = Graph::new();
        for vertex in self.vertices() {
            if let Some(id) = ancestors.of(&vertex.id) {
                // 투영된 정점은 조상 자신의 정보를 계승한다 — 멤버가 객체
                // 레벨로 올라갈 때 kind가 멤버로 남는 일이 없게 한다.
                let ancestor = &self.vertices[&id];
                projected.add_vertex(Vertex {
                    id,
                    kind: ancestor.kind,
                    name: ancestor.name.clone(),
                    schema: ancestor.schema.clone(),
                });
            }
        }
        // 여러 원본 간선이 같은 투영 간선으로 합쳐지므로(Schema 레벨이면 스키마 쌍마다
        // 하나) 근거를 투영 키별로 모아 한 번에 병합한다.
        projected.add_edges(self.edges().into_iter().filter_map(|edge| {
            let from = ancestors.of(&edge.from)?;
            let to = ancestors.of(&edge.to)?;
            // 투영으로 붕괴된 간선(from≠to였는데 같은 조상에 수렴)은 버린다.
            // 단, 원래부터 자기 루프였던 간선(자기 참조 FK 등)은 진짜 순환이라
            // 유지한다 — 둘을 구분하지 않으면 자기 루프 순환이 사라진다.
            // 뷰의 `Fires`도 남긴다. 트리거는 누가 부르지 않아도 실행되므로, 트리거 정점과 함께 이 사실까지
            // 지우면 `dead`가 트리거로 쓰이는 뷰와 그 트리거가 부르는 함수를 후보로 낸다.
            if from == to
                && edge.from != edge.to
                && !(edge.kind == EdgeKind::Fires && self.vertices[&to].kind == VertexKind::View)
            {
                return None;
            }
            Some(Edge {
                from,
                to,
                kind: edge.kind,
                evidence: edge.evidence.clone(),
            })
        }));
        // usage도 조상으로 합산해 올린다 — 멤버 관측치가 투영에서 사라지면
        // "member 레벨에선 쓰였는데 object에선 미사용"이라는 모순이 나온다.
        // 합쳐질 때 since는 가장 이른 것(보수적으로)을 남긴다.
        for (id, usage) in &self.usage {
            let Some(ancestor) = ancestors.of(id) else {
                continue;
            };
            let entry = projected.usage.entry(ancestor).or_default();
            entry.reads += usage.reads;
            entry.writes += usage.writes;
            if let Some(scans) = usage.scans {
                *entry.scans.get_or_insert(0) += scans;
            }
            // 시간 필드도 합산한다 — 어느 한 멤버라도 관측됐으면 합계가 의미 있다.
            if let Some(ms) = usage.total_ms {
                *entry.total_ms.get_or_insert(0.0) += ms;
            }
            if let Some(ms) = usage.self_ms {
                *entry.self_ms.get_or_insert(0.0) += ms;
            }
            match (&entry.since, &usage.since) {
                (Some(cur), Some(new)) if new < cur => entry.since = Some(new.clone()),
                (None, Some(new)) => entry.since = Some(new.clone()),
                _ => {}
            }
        }
        projected.limitations = self.limitations.clone();
        for (id, analysis) in &self.analysis {
            if projected.vertex(id).is_some() {
                // 후보도 간선 끝처럼 그 레벨의 조상으로 옮긴다. 조상이 없는 후보는 투영이 지운
                // 정점이라 limitation 없이 뺀다(붕괴 간선의 origin과 같은 규칙).
                let mut analysis = analysis.clone();
                for diagnostic in &mut analysis.diagnostics {
                    diagnostic.candidates = diagnostic
                        .candidates
                        .iter()
                        .filter_map(|candidate| ancestors.of(candidate))
                        .collect();
                    // 이 레벨에 정점이 없는 후보는 싣지 못한 것도 없다.
                    if diagnostic.candidates.is_empty() {
                        diagnostic.omitted_candidates = 0;
                    }
                }
                projected.set_analysis(id.clone(), analysis);
            }
        }
        if level == Level::Object {
            self.lift_candidates(&mut ancestors, &mut projected);
        }
        for ((from, to, kind), origins) in &self.origins {
            let (Some(from), Some(to)) = (ancestors.of(from), ancestors.of(to)) else {
                continue;
            };
            // 투영에서 사라진 간선(붕괴된 멤버 간선 등)의 origin은 limitation 없이
            // 건너뛴다 — add_origin에 맡기면 없는 간선마다 limitation이 생긴다.
            let key = (from, to, *kind);
            if projected.edge_slots.contains_key(&key) {
                for origin in origins {
                    projected.add_origin(key.clone(), origin.clone());
                }
            }
        }
        projected
    }

    /// 투영이 지운 멤버의 후보 진단을 그 객체의 분석에 합친다.
    ///
    /// 컬럼 간선은 객체 간선으로 올라가는데 컬럼 DEFAULT의 후보만 사라지면, 투영한 그래프의 `dead`가 쓰이는 함수를
    /// 의존자 없는 정점으로 낸다. 후보가 없는 진단은 그 멤버에 대한 설명이라 옮기지 않는다.
    ///
    /// 객체마다 모아 한 번만 싣는다. 컬럼마다 다시 정렬하고 검증하면 넓은 테이블에서 제곱이 된다.
    fn lift_candidates(&self, ancestors: &mut Ancestors<'_>, projected: &mut Graph) {
        let mut merged: BTreeMap<VertexId, ObjectAnalysis> = BTreeMap::new();
        for (id, analysis) in &self.analysis {
            let Some(owner) = ancestors.of(id).filter(|owner| owner != id) else {
                continue;
            };
            let lifted: Vec<Diagnostic> = analysis
                .diagnostics
                .iter()
                .filter_map(|diagnostic| {
                    let mut diagnostic = diagnostic.clone();
                    diagnostic.candidates = diagnostic
                        .candidates
                        .iter()
                        .filter_map(|candidate| ancestors.of(candidate))
                        .filter(|candidate| *candidate != owner)
                        .collect();
                    (!diagnostic.candidates.is_empty()).then_some(diagnostic)
                })
                .collect();
            if lifted.is_empty() {
                continue;
            }
            let owned = merged.entry(owner).or_insert_with_key(|owner| {
                projected
                    .analysis
                    .get(owner)
                    .cloned()
                    .unwrap_or_else(|| ObjectAnalysis {
                        state: analysis.state,
                        scope: analysis.scope.clone(),
                        body_hash: None,
                        diagnostics: Vec::new(),
                        source: None,
                    })
            });
            owned.state = owned.state.max(analysis.state);
            owned.diagnostics.extend(lifted);
        }
        for (owner, analysis) in merged {
            projected.set_analysis(owner, analysis);
        }
    }

    /// 의존성 간선만으로 계산한 강연결 요소(Tarjan). 크기 1짜리도 돌려주므로
    /// 순환 판정(크기>1 또는 자기 루프)은 호출자가 한다.
    pub fn strongly_connected(&self) -> Vec<Vec<VertexId>> {
        struct Frame {
            id: VertexId,
            next_edge: usize,
        }
        let mut index: BTreeMap<VertexId, usize> = BTreeMap::new();
        let mut lowlink: BTreeMap<VertexId, usize> = BTreeMap::new();
        let mut on_stack: BTreeSet<VertexId> = BTreeSet::new();
        let mut stack = Vec::new();
        let mut frames = Vec::new();
        let mut next = 0usize;
        let mut components = Vec::new();
        let ids: Vec<VertexId> = self.vertices().map(|v| v.id.clone()).collect();
        for id in ids {
            if index.contains_key(&id) {
                continue;
            }
            index.insert(id.clone(), next);
            lowlink.insert(id.clone(), next);
            next += 1;
            stack.push(id.clone());
            on_stack.insert(id.clone());
            frames.push(Frame { id, next_edge: 0 });

            while !frames.is_empty() {
                let next_id = {
                    let frame = frames.last_mut().expect("nonempty DFS frame stack");
                    let adjacency = self.outgoing(&frame.id);
                    let mut found = None;
                    while frame.next_edge < adjacency.len() {
                        let edge = &adjacency[frame.next_edge];
                        frame.next_edge += 1;
                        if edge.kind.is_dependency() {
                            found = Some(edge.to.clone());
                            break;
                        }
                    }
                    found
                };
                if let Some(next_id) = next_id {
                    if !index.contains_key(&next_id) {
                        index.insert(next_id.clone(), next);
                        lowlink.insert(next_id.clone(), next);
                        next += 1;
                        stack.push(next_id.clone());
                        on_stack.insert(next_id.clone());
                        frames.push(Frame {
                            id: next_id,
                            next_edge: 0,
                        });
                    } else if on_stack.contains(&next_id) {
                        let current = &frames.last().expect("current DFS frame").id;
                        let low = lowlink[current].min(index[&next_id]);
                        lowlink.insert(current.clone(), low);
                    }
                    continue;
                }

                let finished = frames.pop().expect("nonempty DFS frame stack").id;
                if let Some(parent) = frames.last() {
                    let parent_id = parent.id.clone();
                    let low = lowlink[&parent_id].min(lowlink[&finished]);
                    lowlink.insert(parent_id, low);
                }
                if lowlink[&finished] == index[&finished] {
                    let mut component = Vec::new();
                    while let Some(top) = stack.pop() {
                        on_stack.remove(&top);
                        let done = top == finished;
                        component.push(top);
                        if done {
                            break;
                        }
                    }
                    component.sort();
                    components.push(component);
                }
            }
        }
        components.sort();
        components
    }
}

/// project 한 번 동안 정점을 주어진 레벨의 조상으로 사상한다.
///
/// 조상마다 incoming 전체에서 Contains 부모를 다시 거르면, 많은 query·뷰가 읽는
/// hot 정점에서 정점·간선·usage·origin 루프가 Σ 진입 차수²를 낸다. 투영 시작에
/// Contains 부모 색인을 한 번 만들고 정점별 결과를 memo해 같은 답을 재사용한다.
struct Ancestors<'g> {
    graph: &'g Graph,
    level: Level,
    /// 자식 → Contains 부모. 값이 None이면 부모가 둘 이상이라 소유가 모호하다.
    parents: BTreeMap<&'g VertexId, Option<&'g VertexId>>,
    /// 이미 구한 정점별 조상 — 간선 양 끝처럼 같은 정점을 여러 번 묻는다.
    memo: BTreeMap<VertexId, Option<VertexId>>,
}

impl<'g> Ancestors<'g> {
    /// 간선을 한 번 훑어 Contains 부모 색인을 만든다(O(E)).
    fn new(graph: &'g Graph, level: Level) -> Self {
        let mut parents: BTreeMap<&VertexId, Option<&VertexId>> = BTreeMap::new();
        #[cfg(test)]
        work::scanned(graph.out_edges.values().map(Vec::len).sum());
        let edges = graph.out_edges.values().flatten();
        for edge in edges.filter(|edge| edge.kind == EdgeKind::Contains) {
            parents
                .entry(&edge.to)
                .and_modify(|parent| {
                    if *parent != Some(&edge.from) {
                        *parent = None;
                    }
                })
                .or_insert(Some(&edge.from));
        }
        Self {
            graph,
            level,
            parents,
            memo: BTreeMap::new(),
        }
    }

    /// id의 조상. 자기 자신이 그 레벨이면 자신이고, 사슬에 그 레벨이 없으면 None이다.
    fn of(&mut self, id: &VertexId) -> Option<VertexId> {
        if let Some(found) = self.memo.get(id) {
            return found.clone();
        }
        let found = self.walk(id);
        self.memo.insert(id.clone(), found.clone());
        found
    }

    /// Contains 부모를 따라 올라간다. 부모가 둘 이상이거나 순환이면 None이다.
    fn walk(&self, id: &VertexId) -> Option<VertexId> {
        let mut current = id.clone();
        let mut seen = BTreeSet::new();
        loop {
            if !seen.insert(current.clone()) {
                return None;
            }
            // 부모 정점이 그래프에 없으면(비정상 입력) 사슬 종료.
            if self.graph.vertices.get(&current)?.kind.level() == self.level {
                return Some(current);
            }
            current = match self.parents.get(&current) {
                // 실제 소유 관계가 없을 때만 graph v1의 문자열 부모 규칙을 쓴다.
                None => current.parent()?,
                Some(Some(parent)) => (*parent).clone(),
                Some(None) => return None,
            };
        }
    }
}

/// 간선 근거의 정렬 순서 — layer가 먼저, 같은 layer 안에서는 detail 사전순이다.
fn evidence_order(a: &Evidence, b: &Evidence) -> std::cmp::Ordering {
    (a.layer, &a.detail).cmp(&(b.layer, &b.detail))
}

/// 정렬된 근거 목록에 정렬된 새 근거를 합친다.
///
/// 결과는 기존 근거 뒤에 새 근거를 이어 붙여 stable 정렬한 것과 같다. 가장 작은 새
/// 근거가 들어갈 partition_point(같은 키의 뒤) 앞쪽은 그대로이므로 새 근거가 하나면
/// 그 위치에 끼워 넣고, 여럿이면 그 뒤 꼬리만 다시 정렬한다. 꼬리는 정렬된 두 구간이라
/// stable 정렬이 한 번의 병합으로 끝난다. 같은 근거가 끝에 계속 붙는 DML 반복은
/// 삽입 위치가 끝이라 기존 근거를 다시 보지 않는다.
fn merge_sorted_evidence(target: &mut Vec<Evidence>, additions: Vec<Evidence>) {
    let Some(first) = additions.first() else {
        return;
    };
    let start = target.partition_point(|present| evidence_order(present, first).is_le());
    #[cfg(test)]
    work::merged(target.len() - start + additions.len());
    match <[Evidence; 1]>::try_from(additions) {
        Ok([single]) => target.insert(start, single),
        Err(additions) => {
            target.extend(additions);
            target[start..].sort_by(evidence_order);
        }
    }
}

/// 테스트가 근거 병합 작업량을 시간 대신 횟수로 확인하게 한다.
///
/// 이차 시간 회귀는 작은 입력에서 시간으로 잡히지 않고, 큰 입력의 시간 단언은 공유
/// 기계에서 불안정하다. 테스트마다 스레드가 따로라 thread_local이면 서로 섞이지 않는다.
#[cfg(test)]
mod work {
    use std::cell::Cell;

    thread_local! {
        static MERGED: Cell<usize> = const { Cell::new(0) };
        static SCANNED: Cell<usize> = const { Cell::new(0) };
    }

    /// 병합 한 번에 다시 정렬하거나 복제한 근거 수를 더한다.
    pub(crate) fn merged(count: usize) {
        MERGED.with(|merged| merged.set(merged.get() + count));
    }

    /// 지금까지 센 병합 작업량을 돌려주고 0으로 되돌린다.
    pub(crate) fn take_merged() -> usize {
        MERGED.with(|merged| merged.replace(0))
    }

    /// 그래프 질의가 훑은 인접 간선 수를 더한다.
    ///
    /// outgoing·incoming이 돌려준 목록 길이와 투영 조상 색인이 한 바퀴 훑은 간선을 센다.
    /// 계수를 지금 구현의 경로에만 두면 옛 훑기로 되돌린 회귀가 0을 세어 단언을 통과한다.
    pub(crate) fn scanned(count: usize) {
        SCANNED.with(|scanned| scanned.set(scanned.get() + count));
    }

    /// 지금까지 센 인접 간선 탐색량을 돌려주고 0으로 되돌린다.
    pub(crate) fn take_scanned() -> usize {
        SCANNED.with(|scanned| scanned.replace(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// core는 외부 의존성이 없어 rand 대신 결정적 xorshift64*를 쓴다.
    struct TestRng(u64);

    impl TestRng {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % bound as u64) as usize
        }
    }

    const LAYERS: [EvidenceLayer; 4] = [
        EvidenceLayer::Catalog,
        EvidenceLayer::BodyParse,
        EvidenceLayer::Stats,
        EvidenceLayer::Inferred,
    ];

    /// 같은 (layer, detail)이 자주 겹치도록 작은 알파벳에서 근거 0~3개를 뽑는다.
    fn random_evidence(rng: &mut TestRng) -> Vec<Evidence> {
        (0..rng.below(4))
            .map(|_| Evidence {
                layer: LAYERS[rng.below(LAYERS.len())],
                detail: format!("d{}", rng.below(5)),
            })
            .collect()
    }

    /// 정점 몇 개 사이에서 키가 자주 겹치는 Reads/Writes 간선을 뽑는다.
    fn random_edge(rng: &mut TestRng, ids: &[VertexId]) -> Edge {
        Edge {
            from: ids[rng.below(ids.len())].clone(),
            to: ids[rng.below(ids.len())].clone(),
            kind: [EdgeKind::Reads, EdgeKind::Writes][rng.below(2)],
            evidence: random_evidence(rng),
        }
    }

    /// 정점 id `s.t0`..`s.t{count-1}` 테이블만 있는 그래프.
    fn tables(count: usize) -> (Graph, Vec<VertexId>) {
        let mut graph = Graph::new();
        let ids = (0..count)
            .map(|index| {
                let vertex = table("s", &format!("t{index}"));
                let id = vertex.id.clone();
                graph.add_vertex(vertex);
                id
            })
            .collect();
        (graph, ids)
    }

    /// 인접 리스트 순서와 근거까지 펼친 그래프 상태 — Graph에는 PartialEq가 없다.
    fn adjacency(graph: &Graph) -> Vec<String> {
        graph
            .vertices()
            .flat_map(|vertex| {
                let outgoing = graph
                    .outgoing(&vertex.id)
                    .iter()
                    .map(|e| format!("out {e:?}"));
                let incoming = graph
                    .incoming(&vertex.id)
                    .iter()
                    .map(|e| format!("in {e:?}"));
                outgoing.chain(incoming).collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn 공백뿐인_시그니처는_생략한_것과_같은_id다() {
        let id = |signature| VertexId::routine("s", None, "f", signature);
        for blank in ["", " ", "\t\n"] {
            assert_eq!(normalized_signature(Some(blank)), None);
            assert_eq!(id(Some(blank)), id(None));
        }
        assert_eq!(normalized_signature(Some(" text")), Some(" text"));
        assert_ne!(id(Some("text")), id(None));
    }

    #[test]
    fn 근거_병합은_이어붙인_뒤_stable_정렬한_결과와_같다() {
        for seed in 1..=300u64 {
            let mut rng = TestRng(seed);
            let (mut graph, ids) = tables(4);
            // 기준 구현: 키별로 근거를 이어 붙인 뒤 stable 정렬하고, 인접 리스트는 키의 첫 등장 순이다.
            let mut expected: BTreeMap<OriginKey, Vec<Evidence>> = BTreeMap::new();
            let mut first_seen: Vec<OriginKey> = Vec::new();
            for _ in 0..40 {
                let edge = random_edge(&mut rng, &ids);
                let key = (edge.from.clone(), edge.to.clone(), edge.kind);
                let slot = expected.entry(key.clone()).or_insert_with(|| {
                    first_seen.push(key);
                    Vec::new()
                });
                slot.extend(edge.evidence.iter().cloned());
                slot.sort_by(|a, b| (a.layer, &a.detail).cmp(&(b.layer, &b.detail)));
                graph.add_edge(edge);
            }
            for id in &ids {
                let model = |side: fn(&OriginKey) -> &VertexId| {
                    first_seen
                        .iter()
                        .filter(|key| side(key) == id)
                        .map(|key| (key.0.clone(), key.1.clone(), key.2, expected[key].clone()))
                        .collect::<Vec<_>>()
                };
                let actual = |edges: &[Edge]| {
                    edges
                        .iter()
                        .map(|e| (e.from.clone(), e.to.clone(), e.kind, e.evidence.clone()))
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    actual(graph.outgoing(id)),
                    model(|key| &key.0),
                    "seed {seed}"
                );
                assert_eq!(
                    actual(graph.incoming(id)),
                    model(|key| &key.1),
                    "seed {seed}"
                );
            }
        }
    }

    #[test]
    fn add_edges는_add_edge를_차례로_부른_것과_같다() {
        for seed in 1..=300u64 {
            let mut rng = TestRng(seed);
            let (base, ids) = tables(4);
            let edges: Vec<Edge> = (0..40).map(|_| random_edge(&mut rng, &ids)).collect();
            let mut one_by_one = base.clone();
            for edge in edges.iter().cloned() {
                one_by_one.add_edge(edge);
            }
            // 이미 있는 간선에 모은 근거를 합치는 경우도 보도록 앞부분은 먼저 넣는다.
            let split = rng.below(edges.len());
            let mut batched = base;
            for edge in edges[..split].iter().cloned() {
                batched.add_edge(edge);
            }
            batched.add_edges(edges[split..].iter().cloned());
            assert_eq!(adjacency(&batched), adjacency(&one_by_one), "seed {seed}");
        }
    }

    #[test]
    fn 같은_근거가_반복되는_간선은_병합마다_기존_근거를_다시_정렬하지_않는다() {
        const REPEATS: usize = 2_000;
        let (mut graph, ids) = tables(2);
        work::take_merged();
        for _ in 0..REPEATS {
            graph.add_edge(Edge {
                from: ids[0].clone(),
                to: ids[1].clone(),
                kind: EdgeKind::Writes,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::BodyParse,
                    detail: "s.t0 Writes s.t1 (write)".into(),
                }],
            });
        }
        let merged = work::take_merged();
        assert_eq!(graph.edges()[0].evidence.len(), REPEATS);
        assert_eq!(graph.incoming(&ids[1])[0].evidence.len(), REPEATS);
        // 반복마다 새 근거 하나만 in/out 양쪽에서 제자리를 찾는다. 병합마다 목록 전체를
        // 정렬·복제하면 REPEATS²에 비례한다.
        assert!(merged <= 2 * REPEATS, "merged {merged}");
    }

    /// app 스키마의 query들이 ref 스키마 테이블 하나를 읽는다 — Schema 레벨에서 간선 하나가 된다.
    /// detail은 내림차순으로 도착해 병합할 때마다 새 근거가 맨 앞으로 간다.
    fn cross_schema_reads(queries: usize) -> Graph {
        let mut graph = Graph::new();
        for schema in ["app", "ref"] {
            graph.add_vertex(Vertex {
                id: VertexId::schema(schema),
                kind: VertexKind::Schema,
                name: schema.into(),
                schema: schema.into(),
            });
        }
        let target = VertexId::object("ref", "t");
        graph.add_vertex(table("ref", "t"));
        graph.add_edge(contains_edge(&VertexId::schema("ref"), &target));
        for index in 0..queries {
            let name = format!("q{index:05}");
            let query = VertexId::object("app", &name);
            graph.add_vertex(Vertex {
                id: query.clone(),
                kind: VertexKind::Query,
                name,
                schema: "app".into(),
            });
            graph.add_edge(contains_edge(&VertexId::schema("app"), &query));
            graph.add_edge(Edge {
                from: query,
                to: target.clone(),
                kind: EdgeKind::Reads,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::BodyParse,
                    detail: format!("{:05} reads ref.t", queries - index),
                }],
            });
        }
        graph
    }

    /// 근거 없는 소유 간선.
    fn contains_edge(from: &VertexId, to: &VertexId) -> Edge {
        Edge {
            from: from.clone(),
            to: to.clone(),
            kind: EdgeKind::Contains,
            evidence: vec![],
        }
    }

    #[test]
    fn schema_투영은_합쳐지는_근거를_키마다_한_번에_병합한다() {
        const QUERIES: usize = 1_000;
        let graph = cross_schema_reads(QUERIES);
        work::take_merged();
        let projected = graph.project(Level::Schema);
        let merged = work::take_merged();
        let reads: Vec<_> = projected
            .edges()
            .into_iter()
            .filter(|edge| edge.kind == EdgeKind::Reads)
            .collect();
        assert_eq!(reads.len(), 1);
        assert_eq!(
            (reads[0].from.as_str(), reads[0].to.as_str()),
            ("app", "ref")
        );
        let details: Vec<_> = reads[0]
            .evidence
            .iter()
            .map(|e| e.detail.as_str())
            .collect();
        let expected: Vec<_> = (1..=QUERIES)
            .map(|n| format!("{n:05} reads ref.t"))
            .collect();
        assert_eq!(details, expected);
        assert_eq!(
            projected.incoming(&VertexId::schema("ref"))[0].evidence,
            reads[0].evidence
        );
        // 투영 키마다 근거를 모아 한 번 병합하므로 작업량은 근거 수에 비례한다.
        assert!(merged <= 4 * QUERIES, "merged {merged}");
    }

    /// `schema.object.name` 컬럼 정점을 넣고 그 id를 돌려준다.
    fn column(graph: &mut Graph, schema: &str, object: &str, name: &str) -> VertexId {
        let id = VertexId::member(schema, object, name);
        graph.add_vertex(Vertex {
            id: id.clone(),
            kind: VertexKind::Column,
            name: name.into(),
            schema: schema.into(),
        });
        id
    }

    /// 스키마 정점 하나를 넣는다.
    fn schema_vertex(graph: &mut Graph, name: &str) {
        graph.add_vertex(Vertex {
            id: VertexId::schema(name),
            kind: VertexKind::Schema,
            name: name.into(),
            schema: name.into(),
        });
    }

    #[test]
    fn 투영은_소유가_모호하거나_끊긴_정점을_버리고_문자열_부모로_올라간다() {
        let mut g = Graph::new();
        for (schema, object) in [("s", "t"), ("s", "u"), ("r", "x")] {
            schema_vertex(&mut g, schema);
            g.add_vertex(table(schema, object));
            g.add_edge(contains_edge(
                &VertexId::schema(schema),
                &VertexId::object(schema, object),
            ));
        }
        let shared = column(&mut g, "s", "t", "shared");
        let owned = column(&mut g, "s", "t", "owned");
        let loop_a = column(&mut g, "s", "t", "loop_a");
        let loop_b = column(&mut g, "s", "t", "loop_b");
        // 문자열 부모 s.gone은 정점이 아니다.
        let orphan = column(&mut g, "s", "gone", "c");
        // Contains 없이 graph v1의 문자열 부모 s.u로 올라간다.
        let legacy = column(&mut g, "s", "u", "legacy");
        let target = column(&mut g, "r", "x", "k");
        let (t, u, x) = (
            VertexId::object("s", "t"),
            VertexId::object("s", "u"),
            VertexId::object("r", "x"),
        );
        for (parent, child) in [
            (&t, &shared),
            (&u, &shared),
            (&t, &owned),
            (&loop_a, &loop_b),
            (&loop_b, &loop_a),
            (&x, &target),
        ] {
            g.add_edge(contains_edge(parent, child));
        }
        for source in [&shared, &owned, &loop_a, &orphan, &legacy] {
            g.add_edge(Edge {
                from: source.clone(),
                to: target.clone(),
                kind: EdgeKind::Reads,
                evidence: vec![Evidence {
                    layer: EvidenceLayer::BodyParse,
                    detail: format!("{source} reads"),
                }],
            });
        }
        let reads = |projected: &Graph| {
            projected
                .edges()
                .into_iter()
                .filter(|edge| edge.kind == EdgeKind::Reads)
                .map(|edge| {
                    let details: Vec<_> = edge.evidence.iter().map(|e| e.detail.clone()).collect();
                    (edge.from.to_string(), edge.to.to_string(), details)
                })
                .collect::<Vec<_>>()
        };
        let object = g.project(Level::Object);
        assert_eq!(
            reads(&object),
            [
                ("s.t".into(), "r.x".into(), vec!["s.t.owned reads".into()]),
                ("s.u".into(), "r.x".into(), vec!["s.u.legacy reads".into()]),
            ]
        );
        let ids: Vec<_> = object.vertices().map(|v| v.id.to_string()).collect();
        assert_eq!(ids, ["r.x", "s.t", "s.u"]);
        assert_eq!(
            reads(&g.project(Level::Schema)),
            [(
                "s".into(),
                "r".into(),
                vec!["s.t.owned reads".into(), "s.u.legacy reads".into()]
            )]
        );
    }

    #[test]
    fn 투영은_hot_정점의_진입_간선을_조상마다_다시_훑지_않는다() {
        const READERS: usize = 500;
        let mut g = Graph::new();
        schema_vertex(&mut g, "s");
        let users = VertexId::object("s", "users");
        g.add_vertex(table("s", "users"));
        g.add_edge(contains_edge(&VertexId::schema("s"), &users));
        let hot = column(&mut g, "s", "users", "id");
        g.add_edge(contains_edge(&users, &hot));
        for index in 0..READERS {
            let name = format!("q{index:03}");
            let query = VertexId::object("s", &name);
            g.add_vertex(Vertex {
                id: query.clone(),
                kind: VertexKind::Query,
                name,
                schema: "s".into(),
            });
            g.add_edge(contains_edge(&VertexId::schema("s"), &query));
            g.add_edge(Edge {
                from: query,
                to: hot.clone(),
                kind: EdgeKind::Reads,
                evidence: vec![],
            });
        }
        let edges = g.edges().len();
        work::take_scanned();
        let object = g.project(Level::Object);
        let schema = g.project(Level::Schema);
        let scanned = work::take_scanned();
        assert_eq!(object.incoming(&users).len(), READERS);
        assert!(schema.edges().is_empty());
        // 투영마다 Contains 부모 색인을 한 번 만들고 조상을 memo하므로 탐색량은 간선 수에
        // 비례한다. 조상마다 incoming을 다시 훑으면 READERS²에 비례한다.
        assert!(scanned <= 4 * edges, "scanned {scanned}, edges {edges}");
    }

    /// 뷰 s.v가 테이블 s.t{i}의 컬럼 c를 하나씩 읽는다(간선마다 origin 하나).
    fn wide_view(columns: usize) -> (Graph, VertexId) {
        let mut g = Graph::new();
        schema_vertex(&mut g, "s");
        let view = VertexId::object("s", "v");
        g.add_vertex(Vertex {
            id: view.clone(),
            kind: VertexKind::View,
            name: "v".into(),
            schema: "s".into(),
        });
        g.add_edge(contains_edge(&VertexId::schema("s"), &view));
        for index in 0..columns {
            let name = format!("t{index:03}");
            let owner = VertexId::object("s", &name);
            g.add_vertex(table("s", &name));
            g.add_edge(contains_edge(&VertexId::schema("s"), &owner));
            let read = column(&mut g, "s", &name, "c");
            g.add_edge(contains_edge(&owner, &read));
            g.add_edge(Edge {
                from: view.clone(),
                to: read.clone(),
                kind: EdgeKind::Reads,
                evidence: vec![],
            });
            g.add_origin(
                (view.clone(), read, EdgeKind::Reads),
                Origin {
                    body_hash: "h".into(),
                    role: "relation".into(),
                    location: None,
                },
            );
        }
        (g, view)
    }

    #[test]
    fn add_origin은_출차수와_무관하게_간선_색인으로_간선을_확인한다() {
        const COLUMNS: usize = 300;
        work::take_scanned();
        let (mut g, view) = wide_view(COLUMNS);
        let missing = VertexId::member("s", "t000", "missing");
        g.add_origin(
            (view, missing, EdgeKind::Reads),
            Origin {
                body_hash: "h".into(),
                role: "relation".into(),
                location: None,
            },
        );
        let scanned = work::take_scanned();
        assert_eq!(g.origins().len(), COLUMNS);
        assert_eq!(
            g.limitations(),
            ["origin edge s.v -> s.t000.missing does not exist; annotation omitted"]
        );
        // origin마다 owner의 outgoing을 훑으면 COLUMNS²에 비례한다.
        assert!(scanned <= COLUMNS, "scanned {scanned}");
    }

    #[test]
    fn 투영의_origin은_출차수가_큰_owner에서도_간선_색인으로_옮긴다() {
        const COLUMNS: usize = 300;
        let (g, view) = wide_view(COLUMNS);
        work::take_scanned();
        let projected = g.project(Level::Object);
        let scanned = work::take_scanned();
        assert_eq!(projected.outgoing(&view).len(), COLUMNS);
        assert_eq!(projected.origins().len(), COLUMNS);
        assert!(projected.limitations().is_empty());
        // 투영 간선 확인을 인접 리스트 대신 색인으로 하면 탐색량은 조상 색인을 만드는
        // 간선 한 바퀴뿐이다.
        let edges = g.edges().len();
        assert!(scanned <= 2 * edges, "scanned {scanned}, edges {edges}");
    }

    #[test]
    fn 투영에서_사라진_간선의_origin은_limitation_없이_건너뛴다() {
        let mut g = Graph::new();
        schema_vertex(&mut g, "s");
        let (a, b) = (VertexId::object("s", "a"), VertexId::object("s", "b"));
        for id in [&a, &b] {
            g.add_vertex(table("s", id.as_str().trim_start_matches("s.")));
            g.add_edge(contains_edge(&VertexId::schema("s"), id));
        }
        let x = column(&mut g, "s", "a", "x");
        let y = column(&mut g, "s", "a", "y");
        let z = column(&mut g, "s", "b", "z");
        for (parent, child) in [(&a, &x), (&a, &y), (&b, &z)] {
            g.add_edge(contains_edge(parent, child));
        }
        let origin = Origin {
            body_hash: "h".into(),
            role: "value".into(),
            location: None,
        };
        // 같은 테이블 안 컬럼 사이 간선은 Object 투영에서 붕괴돼 사라진다.
        for (from, to) in [(&x, &y), (&z, &x)] {
            g.add_edge(Edge {
                from: from.clone(),
                to: to.clone(),
                kind: EdgeKind::DerivesFrom,
                evidence: vec![],
            });
            g.add_origin(
                (from.clone(), to.clone(), EdgeKind::DerivesFrom),
                origin.clone(),
            );
        }
        let projected = g.project(Level::Object);
        let keys: Vec<_> = projected.origins().keys().cloned().collect();
        assert_eq!(keys, [(b, a, EdgeKind::DerivesFrom)]);
        assert!(projected.limitations().is_empty());
    }

    #[test]
    fn vertex_ids_escape_literal_separators_without_changing_simple_ids() {
        assert_eq!(VertexId::object("s", "orders").as_str(), "s.orders");
        assert_eq!(
            VertexId::object("s.x%@()", "orders@x:y").as_str(),
            "s%2Ex%25%40%28%29.orders%40x%3Ay"
        );
        assert_eq!(
            VertexId::object("s", "orders.x").parent().unwrap().as_str(),
            "s"
        );
        assert_eq!(
            VertexId::routine("s", None, "fn", Some("integer")).as_str(),
            "s.fn(integer)"
        );
        assert_ne!(
            VertexId::routine("s", None, "fn(integer)", None),
            VertexId::routine("s", None, "fn", Some("integer"))
        );
        assert_eq!(
            VertexId::routine("s", Some("pkg.x"), "fn", Some("a)b")).as_str(),
            "s.pkg%2Ex.fn(a%29b)"
        );
    }

    #[test]
    fn raw_v1_ids_remain_readable_as_unescaped_ids() {
        let raw = VertexId::from_raw("s.literal.name");
        assert_eq!(raw.as_str(), "s.literal.name");
        assert_eq!(raw.parent().unwrap().as_str(), "s.literal");
    }

    #[test]
    fn 투영은_뷰의_트리거_발화만_자기_간선으로_남긴다() {
        for (kind, kept) in [(VertexKind::View, true), (VertexKind::Table, false)] {
            let mut graph = Graph::new();
            let owner = VertexId::object("s", "v");
            let trigger = VertexId::member("s", "v", "t");
            graph.add_vertex(Vertex {
                kind,
                ..table("s", "v")
            });
            graph.add_vertex(Vertex {
                id: trigger.clone(),
                kind: VertexKind::Trigger,
                name: "t".into(),
                schema: "s".into(),
            });
            graph.add_edge(Edge {
                from: trigger,
                to: owner,
                kind: EdgeKind::Fires,
                evidence: vec![],
            });
            let projected = graph.project(Level::Object);
            let edges = projected.edges();
            assert_eq!(edges.len(), usize::from(kept), "{kind:?}");
            assert!(edges.iter().all(|edge| edge.is_own_trigger()));
            assert!(graph.project(Level::Schema).edges().is_empty());
        }
    }

    #[test]
    fn 넓은_테이블의_컬럼_후보를_한_번에_합친다() {
        // 컬럼마다 누적 목록을 복제하고 정렬하면 2억 번 넘게 복제한다.
        const COLUMNS: usize = 20_000;
        let mut graph = Graph::new();
        graph.add_vertex(table("s", "a"));
        graph.add_vertex(table("s", "b"));
        let target = VertexId::object("s", "b");
        for index in 0..COLUMNS {
            let name = format!("c{index:05}");
            let id = VertexId::member("s", "a", &name);
            graph.add_vertex(Vertex {
                id: id.clone(),
                kind: VertexKind::Column,
                name: name.as_str().into(),
                schema: "s".into(),
            });
            let state = match index {
                7 => AnalysisState::Unsupported,
                _ => AnalysisState::Partial,
            };
            // 이웃한 두 컬럼의 진단은 같다. 합친 목록에는 한 번만 남는다.
            let message = format!("gap {:05}", index / 2);
            let diagnostic =
                Diagnostic::new("X", message, None).with_candidates(vec![target.clone()]);
            graph.set_analysis(
                id,
                ObjectAnalysis {
                    state,
                    scope: "default".into(),
                    body_hash: None,
                    diagnostics: vec![diagnostic],
                    source: None,
                },
            );
        }
        let projected = graph.project(Level::Object);
        let merged = &projected.analysis()[&VertexId::object("s", "a")];
        assert_eq!(merged.state, AnalysisState::Unsupported);
        assert_eq!(merged.diagnostics.len(), COLUMNS / 2);
        assert!(merged.diagnostics.is_sorted());
    }

    #[test]
    fn projection_follows_escaped_dotted_object_parents() {
        let mut graph = Graph::new();
        let schema = VertexId::schema("s");
        let object = VertexId::object("s", "a.b");
        let column = VertexId::member("s", "a.b", "c.d");
        graph.add_vertex(Vertex {
            id: schema.clone(),
            kind: VertexKind::Schema,
            name: "s".into(),
            schema: "s".into(),
        });
        graph.add_vertex(Vertex {
            id: object.clone(),
            kind: VertexKind::Table,
            name: "a.b".into(),
            schema: "s".into(),
        });
        graph.add_vertex(Vertex {
            id: column,
            kind: VertexKind::Column,
            name: "c.d".into(),
            schema: "s".into(),
        });
        let projected = graph.project(Level::Object);
        assert!(projected.vertex(&object).is_some());
    }

    fn table(schema: &str, name: &str) -> Vertex {
        Vertex {
            id: VertexId::object(schema, name),
            kind: VertexKind::Table,
            name: name.to_owned(),
            schema: schema.to_owned(),
        }
    }

    fn fk(from: &VertexId, to: &VertexId) -> Edge {
        Edge {
            from: from.clone(),
            to: to.clone(),
            kind: EdgeKind::References,
            evidence: vec![Evidence {
                layer: EvidenceLayer::Catalog,
                detail: "test fk".to_owned(),
            }],
        }
    }

    #[test]
    fn 같은_간선은_evidence만_합친다() {
        let mut g = Graph::new();
        let (a, b) = (VertexId::object("s", "a"), VertexId::object("s", "b"));
        g.add_vertex(table("s", "a"));
        g.add_vertex(table("s", "b"));
        g.add_edge(fk(&a, &b));
        g.add_edge(fk(&a, &b));
        assert_eq!(g.edges().len(), 1);
        assert_eq!(g.edges()[0].evidence.len(), 2);
    }

    #[test]
    fn member는_object로_투영된다() {
        let mut g = Graph::new();
        g.add_vertex(Vertex {
            id: VertexId::schema("s"),
            kind: VertexKind::Schema,
            name: "s".into(),
            schema: "s".into(),
        });
        g.add_vertex(table("s", "a"));
        g.add_vertex(table("s", "b"));
        g.add_vertex(Vertex {
            id: VertexId::member("s", "a", "b_id"),
            kind: VertexKind::Column,
            name: "b_id".into(),
            schema: "s".into(),
        });
        let col = VertexId::member("s", "a", "b_id");
        let bcol = VertexId::member("s", "b", "id");
        g.add_vertex(Vertex {
            id: bcol.clone(),
            kind: VertexKind::Column,
            name: "id".into(),
            schema: "s".into(),
        });
        g.add_edge(fk(&col, &bcol));

        let obj = g.project(Level::Object);
        // 컬럼→컬럼 FK가 테이블→테이블로 사상된다.
        let edges = obj.edges();
        assert!(edges
            .iter()
            .any(|e| e.from.as_str() == "s.a" && e.to.as_str() == "s.b"));
    }

    #[test]
    fn scc는_순환과_자기루프를_분리해_잡는다() {
        let mut g = Graph::new();
        for name in ["a", "b", "c", "alone"] {
            g.add_vertex(table("s", name));
        }
        let (a, b, c) = (
            VertexId::object("s", "a"),
            VertexId::object("s", "b"),
            VertexId::object("s", "c"),
        );
        g.add_edge(fk(&a, &b));
        g.add_edge(fk(&b, &a));
        g.add_edge(fk(&c, &c)); // 자기 참조 FK
                                // contains 간선은 순환 판정에서 무시된다.
        g.add_edge(Edge {
            from: VertexId::schema("s"),
            to: a.clone(),
            kind: EdgeKind::Contains,
            evidence: vec![],
        });

        let sccs = g.strongly_connected();
        // a↔b 순환.
        assert!(sccs
            .iter()
            .any(|c| c.len() == 2 && c.contains(&a) && c.contains(&b)));
        // c는 자기 참조 — 크기 1 SCC이고 자기 의존 간선을 가진다.
        assert!(sccs.iter().any(|comp| comp.len() == 1 && comp[0] == c));
        assert!(g
            .outgoing(&c)
            .iter()
            .any(|e| e.to == c && e.kind.is_dependency()));
        // contains 간선으로는 어떤 SCC도 커지지 않는다.
        assert!(!sccs
            .iter()
            .any(|c| c.len() > 1 && c.contains(&VertexId::schema("s"))));
    }

    #[test]
    fn scc는_큰_chain과_cycle에서도_stack을_쓰지_않는다() {
        const COUNT: usize = 30_000;
        let chain_ids: Vec<_> = (0..COUNT)
            .map(|index| VertexId::object("chain", &format!("v{index}")))
            .collect();
        let mut chain = Graph::new();
        for id in &chain_ids {
            chain.add_vertex(Vertex {
                id: id.clone(),
                kind: VertexKind::Table,
                name: id.as_str().to_owned(),
                schema: "chain".into(),
            });
        }
        for pair in chain_ids.windows(2) {
            chain.add_edge(Edge {
                from: pair[0].clone(),
                to: pair[1].clone(),
                kind: EdgeKind::References,
                evidence: vec![],
            });
        }
        let chain_sccs = chain.strongly_connected();
        assert_eq!(chain_sccs.len(), COUNT);
        assert!(chain_sccs.iter().all(|component| component.len() == 1));

        let cycle_ids: Vec<_> = (0..COUNT)
            .map(|index| VertexId::object("cycle", &format!("v{index}")))
            .collect();
        let mut cycle = Graph::new();
        for id in &cycle_ids {
            cycle.add_vertex(Vertex {
                id: id.clone(),
                kind: VertexKind::Table,
                name: id.as_str().to_owned(),
                schema: "cycle".into(),
            });
        }
        for index in 0..COUNT {
            cycle.add_edge(Edge {
                from: cycle_ids[index].clone(),
                to: cycle_ids[(index + 1) % COUNT].clone(),
                kind: EdgeKind::References,
                evidence: vec![],
            });
        }
        let cycle_sccs = cycle.strongly_connected();
        assert_eq!(cycle_sccs.len(), 1);
        assert_eq!(cycle_sccs[0].len(), COUNT);
    }

    #[test]
    fn project는_진짜_자기루프를_보존하고_붕괴간선은_버린다() {
        let mut g = Graph::new();
        let a = VertexId::object("s", "a");
        g.add_vertex(table("s", "a"));
        g.add_edge(fk(&a, &a)); // 자기 참조 FK — 진짜 자기 루프
                                // 멤버→멤버 간선은 object로 투영하면 자기처럼 보이지만 붕괴품이다.
        let col = VertexId::member("s", "a", "x");
        g.add_vertex(Vertex {
            id: col.clone(),
            kind: VertexKind::Column,
            name: "x".into(),
            schema: "s".into(),
        });
        g.add_edge(Edge {
            from: col.clone(),
            to: col.clone(),
            kind: EdgeKind::Contains,
            evidence: vec![],
        });
        let obj = g.project(Level::Object);
        // 진짜 자기 루프는 남는다.
        assert!(obj
            .edges()
            .iter()
            .any(|e| e.from.as_str() == "s.a" && e.to.as_str() == "s.a"));
        // 멤버 자기 간선은 contains라 어차피 투영에 남지 않는다 — 여기서는
        // object 레벨 references 자기 루프가 정확히 1개만 있는지로 확인한다.
        assert_eq!(
            obj.edges()
                .iter()
                .filter(|e| e.kind == EdgeKind::References)
                .count(),
            1
        );
    }

    /// 후보를 실은 분석 기록. 진단 하나에 후보를 주어진 순서 그대로 둔다.
    fn analysis_with_candidates(candidates: Vec<VertexId>) -> ObjectAnalysis {
        ObjectAnalysis {
            state: AnalysisState::Partial,
            scope: "object-dependencies".into(),
            body_hash: None,
            diagnostics: vec![Diagnostic {
                candidates,
                ..Diagnostic::new("SG_BODY_PARTIAL", "ambiguous", None)
            }],
            source: None,
        }
    }

    fn function(schema: &str, name: &str) -> Vertex {
        Vertex {
            id: VertexId::object(schema, name),
            kind: VertexKind::Function,
            name: name.to_owned(),
            schema: schema.to_owned(),
        }
    }

    #[test]
    fn set_analysis는_정점이_아닌_후보를_버리고_후보를_정렬해_알린다() {
        let mut g = Graph::new();
        for name in ["caller", "over_int", "over_text"] {
            g.add_vertex(function("s", name));
        }
        let id = |name: &str| VertexId::object("s", name);
        // 손으로 고친 graph.json처럼 순서가 섞이고, 중복되고, 없는 정점을 가리키는 후보.
        g.set_analysis(
            id("caller"),
            analysis_with_candidates(vec![
                id("over_text"),
                id("ghost"),
                id("over_int"),
                id("over_text"),
            ]),
        );
        assert_eq!(
            g.analysis()[&id("caller")].diagnostics[0].candidates,
            [id("over_int"), id("over_text")]
        );
        assert_eq!(
            g.limitations(),
            ["analysis s.caller: dropped 1 diagnostic candidate(s) that are not graph vertices"]
        );
    }

    #[test]
    fn project는_후보를_그_레벨의_정점으로_옮기고_없으면_조용히_뺀다() {
        let mut g = Graph::new();
        let schema = VertexId::schema("s");
        g.add_vertex(Vertex {
            id: schema.clone(),
            kind: VertexKind::Schema,
            name: "s".into(),
            schema: "s".into(),
        });
        g.add_vertex(table("s", "t"));
        g.add_vertex(function("s", "f"));
        let trigger = VertexId::member("s", "t", "trg");
        g.add_vertex(Vertex {
            id: trigger.clone(),
            kind: VertexKind::Trigger,
            name: "trg".into(),
            schema: "s".into(),
        });
        let contains = |from: &VertexId, to: &VertexId| Edge {
            from: from.clone(),
            to: to.clone(),
            kind: EdgeKind::Contains,
            evidence: vec![],
        };
        let f = VertexId::object("s", "f");
        let t = VertexId::object("s", "t");
        g.add_edge(contains(&schema, &t));
        g.add_edge(contains(&schema, &f));
        g.add_edge(contains(&t, &trigger));
        g.set_analysis(trigger.clone(), analysis_with_candidates(vec![f.clone()]));
        // 멤버 레벨에는 함수 정점이 없다. 투영이 지운 정점처럼 후보도 limitation 없이 빠진다.
        let members = g.project(Level::Member);
        assert!(members.analysis()[&trigger].diagnostics[0]
            .candidates
            .is_empty());
        assert!(
            members.limitations().is_empty(),
            "{:?}",
            members.limitations()
        );
        // 객체 레벨에는 함수 정점이 그대로 있어 후보가 남는다.
        g.set_analysis(t.clone(), analysis_with_candidates(vec![f.clone()]));
        let objects = g.project(Level::Object);
        assert_eq!(objects.analysis()[&t].diagnostics[0].candidates, [f]);
    }

    #[test]
    fn dml_owner_역할은_로컬과_병합_namespace_작업_id를_되돌린다() {
        for owner in ["s.load", "app::s.load", "s.load(id integer)"] {
            let role = Origin::dml_owner_role(&VertexId::from_raw(owner), "value");
            assert_eq!(role, format!("dml-owner:{owner}:value"));
            let (parsed, suffix) = Origin::dml_owner(&role).expect("dml role");
            assert_eq!((parsed.as_str(), suffix), (owner, "value"));
        }
        for role in ["value", "body-dependency", "dml-owner:", "dml-owner:s.load"] {
            assert!(Origin::dml_owner(role).is_none(), "{role}");
        }
    }

    #[test]
    fn project는_usage를_조상으로_합산한다() {
        let mut g = Graph::new();
        g.add_vertex(table("s", "a"));
        let col = VertexId::member("s", "a", "x");
        g.add_vertex(Vertex {
            id: col.clone(),
            kind: VertexKind::Column,
            name: "x".into(),
            schema: "s".into(),
        });
        // 인덱스는 멤버 레벨 정점이라 usage도 멤버에 붙는다.
        g.set_usage(
            col.clone(),
            Usage {
                since: Some("2025-01-01".into()),
                reads: 3,
                writes: 1,
                scans: None,
                total_ms: Some(30.0),
                self_ms: Some(10.0),
            },
        );
        g.set_usage(
            VertexId::object("s", "a"),
            Usage {
                since: Some("2025-03-01".into()),
                reads: 10,
                writes: 5,
                scans: None,
                total_ms: None,
                self_ms: None,
            },
        );
        // 미관측 정점은 투영 후에도 없어야 한다 — 없음과 0 관측은 다르다.
        g.add_vertex(table("s", "b"));

        let obj = g.project(Level::Object);
        let usage = obj.usage(&VertexId::object("s", "a")).unwrap();
        // 멤버 관측치(3r/1w)가 조상에 합산된다.
        assert_eq!(usage.reads, 13);
        assert_eq!(usage.writes, 6);
        // 시간 필드도 관측된 멤버분만 합산된다(미관측 멤버가 0을 끼얹지 않는다).
        assert_eq!(usage.total_ms, Some(30.0));
        assert_eq!(usage.self_ms, Some(10.0));
        // since는 가장 이른 것 — 보수적으로 유효 구간을 좁힌다.
        assert_eq!(usage.since.as_deref(), Some("2025-01-01"));
        assert!(obj.usage(&VertexId::object("s", "b")).is_none());
    }

    #[test]
    fn vertex_id의_부모는_마지막_점을_자른다() {
        let col = VertexId::member("main", "orders", "customer_id");
        assert_eq!(col.parent().unwrap().as_str(), "main.orders");
        assert_eq!(
            VertexId::object("main", "orders")
                .parent()
                .unwrap()
                .as_str(),
            "main"
        );
        assert!(VertexId::schema("main").parent().is_none());
    }
}
