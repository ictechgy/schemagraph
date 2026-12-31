//! `--format agent` — 에이전트 컨텍스트를 아끼는 1객체 1줄 텍스트.
//!
//! JSON 계약을 대신하지 않는다. 줄 수를 묶는 대신 무엇을 줄였는지(생략 수, 탐색이
//! 잘린 이유, limitation 수)를 항상 남겨, 짧은 출력이 완전한 결과로 읽히지 않게 한다.
//! 그래프 정점은 파일 위치를 갖지 않으므로 줄에 위치를 싣지 않는다.

use schemagraph_analysis::{budget::BudgetedReport, review::ReviewReport, Neighbor};
use schemagraph_core::{Vertex, VertexId};
use serde_json::Value;

/// 목록 하나에 싣는 최대 줄 수. 넘친 수는 생략 줄로 알린다.
pub const MAX_LINES: usize = 20;

/// impact 보고를 가까운 의존자부터 한 줄씩 적는다.
///
/// 보고서의 이웃은 id 순이라 그대로 자르면 먼 정점이 직접 의존자를 밀어낸다.
pub fn impact(subject: &Vertex, report: &BudgetedReport, limitations: &[String]) -> String {
    let mut nearest: Vec<&Neighbor> = report.neighbors.iter().collect();
    nearest.sort_by_key(|neighbor| (neighbor.distance, &neighbor.vertex.id));
    let depth = nearest.last().map_or(0, |neighbor| neighbor.distance);
    let mut output = format!(
        "[IMPACT] {} | reached:{} | depth:{depth}{}\n",
        single_line(subject.id.as_str()),
        nearest.len(),
        truncated_tag(&report.truncation_reasons),
    );
    let rows = nearest.iter().map(|neighbor| {
        format!(
            "d{} {} {}",
            neighbor.distance,
            crate::vertex_kind_str(neighbor.vertex.kind),
            single_line(neighbor.vertex.id.as_str())
        )
    });
    push_rows(&mut output, rows, nearest.len());
    push_unknown(&mut output, limitations.len());
    output
}

/// 대상을 못 찾은 응답. 의존자 0개인 결과와 구분되도록 머리에 `not-found`를 적는다.
pub fn not_found(name: &str, candidates: &[VertexId], limitations: &[String]) -> String {
    let mut output = format!(
        "[IMPACT] {} | not-found | candidates:{}\n",
        single_line(name),
        candidates.len()
    );
    let rows = candidates
        .iter()
        .map(|id| format!("candidate {}", single_line(id.as_str())));
    push_rows(&mut output, rows, candidates.len());
    push_unknown(&mut output, limitations.len());
    output
}

/// review 보고를 변경마다 한 줄로 적는다. 검토가 필요한 변경을 먼저 싣는다.
///
/// `policy`는 JSON 출력에 붙는 것과 같은 정책 평가 값이다.
pub fn review(report: &ReviewReport, policy: Option<&Value>) -> String {
    let mut output = format!(
        "[REVIEW] changes:{} | review-required:{}{}{}{}{}\n",
        report.total_changes,
        report.review_required,
        flag(!report.comparison_notes.is_empty(), "comparison:unverified"),
        flag(report.analysis_partial, "analysis:partial"),
        flag(!report.complete, "incomplete"),
        truncated_tag(&report.truncation_reasons),
    );
    let mut findings: Vec<_> = report.findings.iter().collect();
    findings.sort_by_key(|finding| !finding.change.requires_review());
    let rows = findings.iter().map(|finding| {
        format!(
            "{} {} [{}] impacted:{}{}",
            single_line(&finding.change.kind),
            single_line(finding.change.id.as_str()),
            if finding.change.requires_review() {
                "review-required"
            } else {
                "additive"
            },
            finding.impacted.len(),
            if finding.impact_truncated { "+" } else { "" }
        )
    });
    push_rows(&mut output, rows, report.total_changes);
    if let Some(policy) = policy {
        output.push_str(&format!(
            "policy: {} | suppressed:{}\n",
            if policy["failed"].as_bool().unwrap_or(false) {
                "failed"
            } else {
                "passed"
            },
            policy["suppressedFindings"].as_u64().unwrap_or(0)
        ));
    }
    push_unknown(
        &mut output,
        report.comparison_notes.len() + report.limitations.len(),
    );
    output
}

/// 앞의 [`MAX_LINES`]줄을 싣고, `total`에서 빠진 수를 한 줄로 알린다.
fn push_rows(output: &mut String, rows: impl Iterator<Item = String>, total: usize) {
    let mut shown = 0;
    for row in rows.take(MAX_LINES) {
        output.push_str(&format!("  {row}\n"));
        shown += 1;
    }
    if total > shown {
        output.push_str(&format!(
            "  ... +{} more (re-run with --format json for full list)\n",
            total - shown
        ));
    }
}

fn push_unknown(output: &mut String, count: usize) {
    if count > 0 {
        output.push_str(&format!(
            "unknown: {count} limitation(s) (see --format json)\n"
        ));
    }
}

fn truncated_tag(reasons: &[String]) -> String {
    if reasons.is_empty() {
        String::new()
    } else {
        format!(" | truncated:{}", reasons.join(","))
    }
}

fn flag(set: bool, label: &str) -> String {
    if set {
        format!(" | {label}")
    } else {
        String::new()
    }
}

/// 따옴표 식별자에 든 줄바꿈이 가짜 줄을 만들지 못하게 제어 문자를 이스케이프한다.
fn single_line(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            output.extend(c.escape_unicode());
        } else {
            output.push(c);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemagraph_analysis::budget::{walk, Budget};
    use schemagraph_core::{Edge, EdgeKind, Graph, VertexKind};

    /// `app.<name>` 뷰들과 (from, to) 순번으로 준 reads 간선의 그래프.
    fn graph(names: &[&str], edges: &[(usize, usize)]) -> (Graph, Vec<VertexId>) {
        let mut graph = Graph::new();
        let ids: Vec<_> = names
            .iter()
            .map(|name| {
                let id = VertexId::from_raw(&format!("app.{name}"));
                graph.add_vertex(Vertex {
                    id: id.clone(),
                    kind: VertexKind::View,
                    name: (*name).into(),
                    schema: "app".into(),
                });
                id
            })
            .collect();
        for (from, to) in edges {
            graph.add_edge(Edge {
                from: ids[*from].clone(),
                to: ids[*to].clone(),
                kind: EdgeKind::Reads,
                evidence: Vec::new(),
            });
        }
        (graph, ids)
    }

    fn render(graph: &Graph, id: &VertexId, max: usize, limitations: &[String]) -> String {
        let report = walk(graph, id, u32::MAX, max, true, Budget::unlimited(), None);
        impact(graph.vertex(id).unwrap(), &report, limitations)
    }

    #[test]
    fn 가까운_의존자를_먼저_싣고_limitation이_없으면_unknown_줄이_없다() {
        let (graph, ids) = graph(&["base", "z_direct", "a_far"], &[(1, 0), (2, 1)]);
        assert_eq!(
            render(&graph, &ids[0], usize::MAX, &[]),
            "[IMPACT] app.base | reached:2 | depth:2\n  d1 view app.z_direct\n  d2 view app.a_far\n"
        );
    }

    #[test]
    fn 상한과_같으면_생략_줄이_없고_하나_넘으면_생략_수를_적는다() {
        let names: Vec<String> = (0..=MAX_LINES + 1).map(|i| format!("v{i:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let edges: Vec<_> = (1..names.len()).map(|from| (from, 0)).collect();
        let (exact, ids) = graph(&names[..=MAX_LINES], &edges[..MAX_LINES]);
        let output = render(&exact, &ids[0], usize::MAX, &[]);
        assert_eq!(output.lines().count(), 1 + MAX_LINES);
        assert!(!output.contains("more"), "{output}");

        let (over, ids) = graph(&names, &edges);
        let output = render(&over, &ids[0], usize::MAX, &["note".into()]);
        assert!(output.starts_with("[IMPACT] app.v00 | reached:21 | depth:1\n"));
        assert!(output.ends_with(
            "  ... +1 more (re-run with --format json for full list)\nunknown: 1 limitation(s) (see --format json)\n"
        ));
        assert_eq!(output.lines().count(), 1 + MAX_LINES + 2);
    }

    #[test]
    fn 잘린_탐색은_이유를_머리에_적는다() {
        let (graph, ids) = graph(&["base", "one", "two"], &[(1, 0), (2, 0)]);
        assert_eq!(
            render(&graph, &ids[0], 1, &[]),
            "[IMPACT] app.base | reached:1 | depth:1 | truncated:result-limit\n  d1 view app.one\n"
        );
    }

    #[test]
    fn 이름의_줄바꿈은_새_줄을_만들지_못한다() {
        let (graph, ids) = graph(&["base", "x\n[IMPACT] fake\u{2028}"], &[(1, 0)]);
        let output = render(&graph, &ids[0], usize::MAX, &[]);
        assert_eq!(output.lines().count(), 2);
        assert!(output.contains("app.x\\u{a}[IMPACT] fake\\u{2028}"));
        assert_eq!(not_found("a\nb", &[], &[]).lines().count(), 1);
    }
}
