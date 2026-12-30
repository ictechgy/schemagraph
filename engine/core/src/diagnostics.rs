//! 해석의 성공 범위와 원문 근거를 그래프와 함께 보존한다.

use std::collections::BTreeSet;

use crate::VertexId;

/// 명시한 분석 범위에서 확인한 상태다. 실행 시점 SQL 전체의 안전성을 뜻하지 않는다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnalysisState {
    /// 지원한 문법의 참조를 모두 해석했다.
    Complete,
    /// 일부 참조를 확인했지만 누락되거나 모호한 부분이 있다.
    Partial,
    /// 몸체가 없거나 언어를 지원하지 않아 해당 분석을 수행하지 못했다.
    Unsupported,
}

/// 원문 기준 위치만 허용한다. 재작성한 SQL의 위치를 원문 위치로 오인하지 않는다.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceLocation {
    pub line: u64,
    pub column: u64,
    pub end_line: u64,
    pub end_column: u64,
}

/// 메시지 번역과 무관하게 소비자가 누락 원인을 분류하도록 안정적인 코드를 제공한다.
///
/// 필드는 늘어날 수 있다. 크레이트 밖에서는 `Diagnostic::new`를 쓰거나 `..Default::default()`로 나머지를 채운다.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Diagnostic {
    pub code: String,
    pub message: String,
    pub location: Option<SourceLocation>,
    /// 하나로 좁히지 못한 참조가 가리킬 수 있는 실제 정점들(id 순, 중복 없음).
    ///
    /// 간선이 아니다 — 모호한 오버로드 호출처럼 확정 의존을 만들 수 없을 때, `dead`가
    /// 실제로 불릴 수 있는 정점을 후보로 내지 않도록 보수적 판정의 근거만 남긴다.
    /// 후보가 없는 진단은 비워 둔다. `Graph::set_analysis`가 정렬하고 그 그래프의 정점이
    /// 아닌 id를 버리므로, 정점 id를 바꾸는 변환(병합·투영)은 후보도 같이 옮겨야 한다.
    pub candidates: Vec<VertexId>,
    /// `candidates`에 싣지 못한 후보 수. 0이면 후보를 모두 실었다.
    ///
    /// 싣지 못한 후보도 이름은 실은 후보와 같다(한 참조의 대상이다). 종류(`ReferenceClass`)가 섞인 후보는 종류마다
    /// 하나 이상을 실으므로, `dead`는 실은 후보와 이름과 종류가 같은 정점을 모두 후보로 본다.
    pub omitted_candidates: usize,
}

/// 진단 하나에 싣는 후보 정점 수의 상한.
///
/// 후보를 모두 실으면 같은 이름의 오버로드 N개를 부르는 몸체 M개의 진단이 N×M개의 id를 담아, 작은 문서로도 메모리와
/// graph.json이 GB 단위가 된다. 실제 카탈로그의 오버로드는 많아야 수십 개라 잘리지 않는다.
pub const MAX_DIAGNOSTIC_CANDIDATES: usize = 64;

impl Diagnostic {
    /// 후보 정점이 없는 진단 — 대부분의 진단은 가리킬 정점이 없다.
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        location: Option<SourceLocation>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            location,
            candidates: Vec::new(),
            omitted_candidates: 0,
        }
    }

    /// 모호한 참조의 후보 정점을 정렬·중복 제거해 싣는다. 같은 입력이 늘 같은 출력이
    /// 되도록 후보 순서를 해석 순서가 아니라 id 순으로 고정한다. `MAX_DIAGNOSTIC_CANDIDATES`를 넘으면 앞에서부터
    /// 그만큼만 싣고 나머지는 수로 남긴다.
    pub fn with_candidates(self, candidates: impl IntoIterator<Item = VertexId>) -> Self {
        self.with_candidates_by(candidates, |_| ())
    }

    /// `with_candidates`와 같되, 종류가 섞일 수 있는 후보를 자를 때 종류마다 하나는 남긴다.
    pub fn with_candidates_by<K: Ord>(
        mut self,
        candidates: impl IntoIterator<Item = VertexId>,
        class: impl Fn(&VertexId) -> K,
    ) -> Self {
        let mut candidates: Vec<VertexId> = candidates.into_iter().collect();
        candidates.sort();
        candidates.dedup();
        let total = candidates.len();
        self.candidates = cap_candidates(candidates, class);
        self.omitted_candidates = total - self.candidates.len();
        self
    }
}

/// 정렬한 후보를 `MAX_DIAGNOSTIC_CANDIDATES`개까지만 남긴다.
///
/// 앞에서부터 남기되 종류마다 첫 후보는 꼭 남긴다. 한 종류만 남으면 `dead`가 빠진 후보에 다른 종류가 있었다는
/// 사실을 잃는다. 종류 수는 상한보다 작아야 한다.
pub fn cap_candidates<K: Ord>(
    candidates: Vec<VertexId>,
    class: impl Fn(&VertexId) -> K,
) -> Vec<VertexId> {
    if candidates.len() <= MAX_DIAGNOSTIC_CANDIDATES {
        return candidates;
    }
    let mut seen = BTreeSet::new();
    let first_of_class: Vec<bool> = candidates.iter().map(|id| seen.insert(class(id))).collect();
    let mut others = MAX_DIAGNOSTIC_CANDIDATES.saturating_sub(seen.len());
    candidates
        .into_iter()
        .zip(first_of_class)
        .filter(|(_, first)| {
            let keep = *first || others > 0;
            others -= usize::from(keep && !first);
            keep
        })
        .map(|(id, _)| id)
        .collect()
}

/// 객체별 분석 범위를 보존해 미지원과 성공한 빈 결과를 구별한다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectAnalysis {
    pub state: AnalysisState,
    pub scope: String,
    pub body_hash: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
    /// 파일 생산자가 준 상대 경로다. 절대 경로나 연결 문자열은 넣지 않는다.
    pub source: Option<String>,
}

/// 같은 간선의 서로 다른 SQL 출처를 원문 해시와 위치로 식별한다.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Origin {
    pub body_hash: String,
    /// value, predicate, relation, call 등 수집한 의미를 설명한다. DML 효과는
    /// [`Origin::dml_owner_role`]의 `dml-owner:<작업 id>:<역할>` 꼴로 효과를 만든 작업을 밝힌다.
    pub role: String,
    pub location: Option<SourceLocation>,
}

impl Origin {
    /// DML 효과 역할의 접두. 뒤에 효과를 만든 작업(routine·trigger)의 정점 id가 온다.
    const DML_OWNER_PREFIX: &'static str = "dml-owner:";

    /// `dml-owner:<작업 id>:<역할>` 역할을 만든다. 작업 id는 구조화된 정점 id라, 정점 id를
    /// 바꾸는 변환(병합)은 [`Origin::dml_owner`]로 꺼내 같이 바꿔야 한다.
    pub fn dml_owner_role(owner: &VertexId, role: &str) -> String {
        format!("{}{owner}:{role}", Self::DML_OWNER_PREFIX)
    }

    /// DML 효과 역할이면 (작업 id, 역할). 역할 이름에는 `:`가 없고, 작업 id에는 병합
    /// namespace의 `::`가 들어갈 수 있으므로 마지막 `:`에서 나눈다.
    pub fn dml_owner(role: &str) -> Option<(VertexId, &str)> {
        let rest = role.strip_prefix(Self::DML_OWNER_PREFIX)?;
        let (owner, role) = rest.rsplit_once(':')?;
        Some((VertexId::from_raw(owner), role))
    }
}
