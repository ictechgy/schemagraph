//! core에 serde를 넣지 않고 분석 진단·원문 위치의 전송 계약을 정의한다.

use schemagraph_core::{
    cap_candidates, AnalysisState, Diagnostic, Graph, ObjectAnalysis, Origin, SourceLocation,
    VertexId,
};
use serde::{Deserialize, Serialize};

/// 원문 좌표를 1부터 시작하는 행·열로 전달한다.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationDoc {
    pub column: u64,
    pub end_column: u64,
    pub end_line: u64,
    pub line: u64,
}

impl From<&SourceLocation> for LocationDoc {
    fn from(s: &SourceLocation) -> Self {
        Self {
            column: s.column,
            end_column: s.end_column,
            end_line: s.end_line,
            line: s.line,
        }
    }
}

impl From<&LocationDoc> for SourceLocation {
    fn from(s: &LocationDoc) -> Self {
        Self {
            column: s.column,
            end_column: s.end_column,
            end_line: s.end_line,
            line: s.line,
        }
    }
}

/// 안정적인 진단 코드와 표시 메시지를 분리한다.
///
/// 필드는 늘어날 수 있다. 크레이트 밖에서 직접 만들 때는 `..Default::default()`로 나머지를 채운다.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnosticDoc {
    /// 모호한 참조가 가리킬 수 있는 정점 id. 후보가 없는 진단은 키를 생략해 기존 출력과 같다.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
    /// 후보가 상한을 넘어 `candidates`가 일부일 때만 싣는 전체 후보 수.
    #[serde(
        default,
        rename = "candidatesTotal",
        skip_serializing_if = "Option::is_none"
    )]
    pub candidates_total: Option<usize>,
    /// `candidates`가 일부일 때만 참으로 싣는다.
    #[serde(
        default,
        rename = "candidatesTruncated",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub candidates_truncated: bool,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<LocationDoc>,
    pub message: String,
}

/// 분석한 범위에 대한 완료 상태다. 빈 목록은 전체 성공을 뜻하지 않는다.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_hash: Option<String>,
    pub diagnostics: Vec<DiagnosticDoc>,
    pub id: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub state: String,
}

/// 원문을 그래프 파일에 복사하지 않고도 근거를 다시 찾을 수 있게 한다.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginDoc {
    pub body_hash: String,
    pub from: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<LocationDoc>,
    pub role: String,
    pub to: String,
}

/// 문자열 라벨은 JSON·MCP·HTML에서 같은 뜻을 갖는다.
pub fn state_str(state: AnalysisState) -> &'static str {
    match state {
        AnalysisState::Complete => "complete",
        AnalysisState::Partial => "partial",
        AnalysisState::Unsupported => "unsupported",
    }
}

/// 정점 id 순으로 분석 상태를 전송한다.
pub fn analysis_docs(graph: &Graph) -> Vec<AnalysisDoc> {
    graph
        .analysis()
        .iter()
        .map(|(id, a)| analysis_doc(graph, id, a))
        .collect()
}

/// 분석 기록 하나의 전송 표현 — `analysis_docs`와 진단 보고가 같은 변환을 쓴다.
fn analysis_doc(graph: &Graph, id: &VertexId, a: &ObjectAnalysis) -> AnalysisDoc {
    AnalysisDoc {
        body_hash: a.body_hash.clone(),
        diagnostics: a
            .diagnostics
            .iter()
            .map(|d| diagnostic_doc(graph, d))
            .collect(),
        id: id.as_str().to_owned(),
        scope: a.scope.clone(),
        source: a.source.clone(),
        state: state_str(a.state).into(),
    }
}

/// 진단 하나의 전송 표현이다.
///
/// 상한이 생기기 전에 쓴 graph.json은 후보를 모두 싣는다. 읽은 그래프에는 그대로 두어 `dead`가 정확한 후보를 쓰게
/// 하고, 다시 내보낼 때 상한을 적용한다.
fn diagnostic_doc(graph: &Graph, d: &Diagnostic) -> DiagnosticDoc {
    let total = d.candidates.len().saturating_add(d.omitted_candidates);
    let shown = cap_candidates(d.candidates.clone(), |id| {
        graph.vertex(id).map(|vertex| vertex.kind.reference_class())
    });
    let truncated = shown.len() < total;
    DiagnosticDoc {
        candidates: shown.iter().map(|id| id.as_str().to_owned()).collect(),
        candidates_total: truncated.then_some(total),
        candidates_truncated: truncated,
        code: d.code.clone(),
        location: d.location.as_ref().map(Into::into),
        message: d.message.clone(),
    }
}

/// 간선과 근거의 정렬된 키를 그대로 사용해 같은 스냅샷을 재현한다.
pub fn origin_docs(graph: &Graph) -> Vec<OriginDoc> {
    graph
        .origins()
        .iter()
        .flat_map(|((from, to, kind), origins)| {
            origins.iter().map(|o| OriginDoc {
                body_hash: o.body_hash.clone(),
                from: from.as_str().to_owned(),
                kind: crate::edge_kind_str(*kind).into(),
                location: o.location.as_ref().map(Into::into),
                role: o.role.clone(),
                to: to.as_str().to_owned(),
            })
        })
        .collect()
}

/// 미지 상태는 성공으로 읽지 않고 limitation으로 남긴다.
pub(crate) fn restore(graph: &mut Graph, analyses: &[AnalysisDoc], origins: &[OriginDoc]) {
    for a in analyses {
        let state = match a.state.as_str() {
            "complete" => AnalysisState::Complete,
            "partial" => AnalysisState::Partial,
            "unsupported" => AnalysisState::Unsupported,
            _ => {
                graph.add_limitation(format!("unknown analysis state '{}' for {}", a.state, a.id));
                continue;
            }
        };
        graph.set_analysis(
            VertexId::from_raw(&a.id),
            ObjectAnalysis {
                state,
                scope: a.scope.clone(),
                source: a.source.clone(),
                body_hash: a.body_hash.clone(),
                diagnostics: a
                    .diagnostics
                    .iter()
                    .map(|d| Diagnostic {
                        code: d.code.clone(),
                        message: d.message.clone(),
                        location: d.location.as_ref().map(Into::into),
                        candidates: d
                            .candidates
                            .iter()
                            .map(|id| VertexId::from_raw(id))
                            .collect(),
                        // 전체 수가 없거나 맞지 않아도 잘렸다는 표시는 지킨다. 버리면 `dead`가 싣지 못한
                        // 후보를 쓰이지 않는 정점으로 낸다.
                        omitted_candidates: d
                            .candidates_total
                            .unwrap_or_default()
                            .saturating_sub(d.candidates.len())
                            .max(usize::from(d.candidates_truncated)),
                    })
                    .collect(),
            },
        );
    }
    for o in origins {
        let Some(kind) = crate::edge_kind_parse(&o.kind) else {
            graph.add_limitation(format!("unknown origin edge kind '{}'", o.kind));
            continue;
        };
        graph.add_origin(
            (VertexId::from_raw(&o.from), VertexId::from_raw(&o.to), kind),
            Origin {
                body_hash: o.body_hash.clone(),
                role: o.role.clone(),
                location: o.location.as_ref().map(Into::into),
            },
        );
    }
}

/// 분석 기록이 없는 구버전 스냅샷을 완전 분석으로 오인하지 않도록 요약한다.
pub fn report(graph: &Graph, subject: Option<&VertexId>) -> serde_json::Value {
    report_with_max(graph, subject, usize::MAX)
}

/// `objects`를 기존 순서(정점 id 순)의 앞 `max`개로 자른 진단 보고다.
///
/// 분석 기록이 많은 그래프에서 전체 진단을 한 응답에 실으면 응답이 기록 수만큼 커진다.
/// `state`와 `summary`는 자르기 전 전체 기록으로 센다 — 잘린 목록만 보고 분석 범위를
/// 오독하지 않게 한다. 잘렸을 때만 `truncated: true`를 더하고, 잘리지 않은 보고는
/// [`report`]와 같다.
pub fn report_with_max(graph: &Graph, subject: Option<&VertexId>, max: usize) -> serde_json::Value {
    let records: Vec<(&VertexId, &ObjectAnalysis)> = graph
        .analysis()
        .iter()
        .filter(|(id, _)| subject.is_none_or(|wanted| wanted.as_str() == id.as_str()))
        .collect();
    let count = |state: AnalysisState| records.iter().filter(|(_, a)| a.state == state).count();
    let objects: Vec<AnalysisDoc> = records
        .iter()
        .take(max)
        .map(|(id, a)| analysis_doc(graph, id, a))
        .collect();
    let truncated = objects.len() < records.len();
    let mut value = serde_json::json!({"state":if records.is_empty(){"unavailable"}else{"available"},"summary":{"complete":count(AnalysisState::Complete),"partial":count(AnalysisState::Partial),"unsupported":count(AnalysisState::Unsupported),"total":records.len()},"objects":objects,"limitations":graph.limitations()});
    if truncated {
        value["truncated"] = serde_json::json!(true);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemagraph_core::{Edge, EdgeKind, Vertex, VertexKind};

    #[test]
    fn diagnostics_and_provenance_survive_canonical_stream_roundtrip() {
        let mut graph = Graph::new();
        for name in ["a", "b"] {
            graph.add_vertex(Vertex {
                id: VertexId::object("s", name),
                kind: VertexKind::View,
                name: name.into(),
                schema: "s".into(),
            });
        }
        let a = VertexId::object("s", "a");
        let b = VertexId::object("s", "b");
        graph.add_edge(Edge {
            from: a.clone(),
            to: b.clone(),
            kind: EdgeKind::DerivesFrom,
            evidence: vec![],
        });
        graph.set_analysis(
            a.clone(),
            ObjectAnalysis {
                source: None,
                state: AnalysisState::Partial,
                scope: "column-dependencies-and-lineage".into(),
                body_hash: Some("sha256:test".into()),
                diagnostics: vec![Diagnostic {
                    code: "SG_COLUMN_AMBIGUOUS".into(),
                    message: "ambiguous name".into(),
                    location: Some(SourceLocation {
                        line: 1,
                        column: 8,
                        end_line: 1,
                        end_column: 10,
                    }),
                    candidates: Vec::new(),
                    omitted_candidates: 0,
                }],
            },
        );
        graph.add_origin(
            (a, b, EdgeKind::DerivesFrom),
            Origin {
                body_hash: "sha256:test".into(),
                role: "value".into(),
                location: Some(SourceLocation {
                    line: 2,
                    column: 1,
                    end_line: 2,
                    end_column: 8,
                }),
            },
        );
        let mut stream = Vec::new();
        crate::stream::write_graph(&mut stream, &graph).unwrap();
        assert_eq!(
            stream,
            crate::to_pretty_json(&crate::graph_to_doc(&graph))
                .unwrap()
                .as_bytes()
        );
        let doc: crate::GraphDoc = serde_json::from_slice(&stream).unwrap();
        let restored = crate::graph_from_doc(&doc);
        assert_eq!(graph.analysis(), restored.analysis());
        assert_eq!(graph.origins(), restored.origins());
    }

    #[test]
    fn ambiguous_call_candidates_survive_graph_json_and_are_omitted_when_absent() {
        let mut graph = Graph::new();
        let ids = ["caller", "over(integer)", "over(text)"].map(|name| {
            let id = VertexId::from_raw(&format!("s.{name}"));
            graph.add_vertex(Vertex {
                id: id.clone(),
                kind: VertexKind::Function,
                name: name.into(),
                schema: "s".into(),
            });
            id
        });
        graph.set_analysis(
            ids[0].clone(),
            ObjectAnalysis {
                source: None,
                state: AnalysisState::Partial,
                scope: "object-dependencies".into(),
                body_hash: None,
                diagnostics: vec![
                    Diagnostic::new("SG_BODY_PARTIAL", "ambiguous overload", None)
                        .with_candidates([ids[2].clone(), ids[1].clone()]),
                    Diagnostic::new("SG_BODY_PARTIAL", "other note", None),
                ],
            },
        );
        let json = crate::to_pretty_json(&crate::graph_to_doc(&graph)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["analysis"][0]["diagnostics"],
            serde_json::json!([
                {"candidates": ["s.over(integer)", "s.over(text)"],
                 "code": "SG_BODY_PARTIAL", "message": "ambiguous overload"},
                {"code": "SG_BODY_PARTIAL", "message": "other note"}
            ])
        );
        let doc: crate::GraphDoc = serde_json::from_str(&json).unwrap();
        assert_eq!(crate::graph_from_doc(&doc).analysis(), graph.analysis());
    }

    #[test]
    fn capped_candidates_carry_their_total_through_graph_json() {
        let mut graph = Graph::new();
        let ids: Vec<VertexId> = (0..70)
            .map(|i| {
                let id = VertexId::from_raw(&format!("s.over(t{i:02})"));
                graph.add_vertex(Vertex {
                    id: id.clone(),
                    kind: VertexKind::Function,
                    name: "over".into(),
                    schema: "s".into(),
                });
                id
            })
            .collect();
        let diagnostic = Diagnostic::new("SG_BODY_PARTIAL", "ambiguous overload", None);
        graph.set_analysis(
            ids[0].clone(),
            ObjectAnalysis {
                source: None,
                state: AnalysisState::Partial,
                scope: "object-dependencies".into(),
                body_hash: None,
                diagnostics: vec![diagnostic.with_candidates(ids)],
            },
        );
        let mut json = serde_json::to_value(crate::graph_to_doc(&graph)).unwrap();
        let written = &mut json["analysis"][0]["diagnostics"][0];
        assert_eq!(written["candidates"].as_array().unwrap().len(), 64);
        assert_eq!(written["candidatesTotal"], 70);
        assert_eq!(written["candidatesTruncated"], true);
        // 전체 수가 빠진 파일도 잘렸다는 사실은 잃지 않는다.
        let mut flag_only = json.clone();
        flag_only["analysis"][0]["diagnostics"][0]
            .as_object_mut()
            .unwrap()
            .remove("candidatesTotal");
        let doc: crate::GraphDoc = serde_json::from_value(json).unwrap();
        assert_eq!(crate::graph_from_doc(&doc).analysis(), graph.analysis());
        let doc: crate::GraphDoc = serde_json::from_value(flag_only).unwrap();
        let restored = crate::graph_from_doc(&doc);
        let analysis = restored.analysis().values().next().unwrap();
        assert_eq!(analysis.diagnostics[0].omitted_candidates, 1);
    }

    #[test]
    fn graphs_written_before_the_cap_are_capped_when_written_again() {
        // 상한이 없던 버전은 후보를 모두 싣고 전체 수를 적지 않았다. 마지막 후보만 종류가 다르다.
        let document = |count: usize| {
            let name = |i: usize| format!("s{i:02}.orders");
            let vertices: Vec<_> = (0..count)
                .map(|i| {
                    let kind = if i + 1 == count { "function" } else { "table" };
                    serde_json::json!({
                        "id": name(i), "kind": kind, "level": "object",
                        "name": "orders", "schema": format!("s{i:02}")
                    })
                })
                .collect();
            let candidates: Vec<String> = (0..count).map(name).collect();
            let mut json = serde_json::to_value(crate::graph_to_doc(&Graph::new())).unwrap();
            json["vertices"] = serde_json::json!(vertices);
            json["analysis"] = serde_json::json!([{
                "id": name(0), "state": "partial", "scope": "object-dependencies",
                "diagnostics": [{"code": "SG", "message": "m", "candidates": candidates}]
            }]);
            let doc: crate::GraphDoc = serde_json::from_value(json).unwrap();
            crate::graph_from_doc(&doc)
        };
        let graph = document(65);
        // 읽은 그래프는 정확한 후보를 지킨다. `dead`가 이것을 쓴다.
        let restored = &graph.analysis().values().next().unwrap().diagnostics[0];
        assert_eq!(restored.candidates.len(), 65);
        assert_eq!(restored.omitted_candidates, 0);
        let written = serde_json::to_value(crate::graph_to_doc(&graph)).unwrap();
        let reported = report_with_max(&graph, None, 10);
        for diagnostic in [
            &written["analysis"][0]["diagnostics"][0],
            &reported["objects"][0]["diagnostics"][0],
        ] {
            let candidates = diagnostic["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(), 64);
            assert_eq!(candidates[63], "s64.orders");
            assert_eq!(diagnostic["candidatesTotal"], 65);
            assert_eq!(diagnostic["candidatesTruncated"], true);
        }
        let written = serde_json::to_value(crate::graph_to_doc(&document(64))).unwrap();
        let diagnostic = &written["analysis"][0]["diagnostics"][0];
        assert_eq!(diagnostic["candidates"].as_array().unwrap().len(), 64);
        assert!(diagnostic.get("candidatesTotal").is_none());
        assert!(diagnostic.get("candidatesTruncated").is_none());
    }

    #[test]
    fn a_diagnostic_document_can_be_built_from_its_defaults() {
        let built = DiagnosticDoc {
            code: "SG".into(),
            message: "m".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&built).unwrap(),
            serde_json::json!({"code": "SG", "message": "m"})
        );
    }

    #[test]
    fn restored_candidates_that_name_no_vertex_are_dropped_and_counted() {
        let mut graph = Graph::new();
        for name in ["caller", "over(integer)"] {
            graph.add_vertex(Vertex {
                id: VertexId::from_raw(&format!("s.{name}")),
                kind: VertexKind::Function,
                name: name.into(),
                schema: "s".into(),
            });
        }
        let json = crate::to_pretty_json(&crate::graph_to_doc(&graph)).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        // 다른 그래프에서 옮겨 붙였거나 손으로 고친 graph.json: 없는 정점과 중복을 가리킨다.
        value["analysis"] = serde_json::json!([{
            "id": "s.caller", "scope": "object-dependencies", "state": "partial",
            "diagnostics": [{"code": "SG_BODY_PARTIAL", "message": "ambiguous",
                "candidates": ["s.over(text)", "s.over(integer)", "s.over(integer)"]}]
        }]);
        let doc: crate::GraphDoc = serde_json::from_value(value).unwrap();
        let restored = crate::graph_from_doc(&doc);
        let caller = &restored.analysis()[&VertexId::from_raw("s.caller")];
        assert_eq!(
            caller.diagnostics[0].candidates,
            [VertexId::from_raw("s.over(integer)")]
        );
        assert!(restored.limitations().iter().any(|note| note
            == "analysis s.caller: dropped 1 diagnostic candidate(s) that are not graph vertices"));
    }

    /// 세 분석 상태를 하나씩 가진 그래프 — 상한 변형이 요약을 전체 기준으로 두는지 본다.
    fn three_analysis_states() -> Graph {
        let mut graph = Graph::new();
        let states = [
            ("a", AnalysisState::Complete),
            ("b", AnalysisState::Partial),
            ("c", AnalysisState::Unsupported),
        ];
        for (name, state) in states {
            let id = VertexId::object("s", name);
            graph.add_vertex(Vertex {
                id: id.clone(),
                kind: VertexKind::View,
                name: name.into(),
                schema: "s".into(),
            });
            graph.set_analysis(
                id,
                ObjectAnalysis {
                    state,
                    scope: "column-dependencies-and-lineage".into(),
                    body_hash: None,
                    diagnostics: vec![],
                    source: None,
                },
            );
        }
        graph
    }

    #[test]
    fn bounded_report_cuts_objects_but_summarizes_every_record() {
        let graph = three_analysis_states();
        let cut = report_with_max(&graph, None, 2);
        let ids: Vec<&str> = cut["objects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|object| object["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["s.a", "s.b"]);
        assert_eq!(cut["truncated"], true);
        assert_eq!(
            cut["summary"],
            serde_json::json!({"complete": 1, "partial": 1, "unsupported": 1, "total": 3})
        );
        assert_eq!(cut["state"], "available");
        let whole = report(&graph, None);
        assert_eq!(report_with_max(&graph, None, 3), whole);
        assert!(whole.get("truncated").is_none());
        // 대상 하나를 고른 보고도 같은 상한을 따른다 — 기록 1개를 0개로 자르면 잘렸다고 쓴다.
        let subject = VertexId::object("s", "b");
        let none = report_with_max(&graph, Some(&subject), 0);
        assert_eq!(none["objects"], serde_json::json!([]));
        assert_eq!(
            (none["truncated"].clone(), none["summary"]["total"].clone()),
            (true.into(), 1.into())
        );
        assert_eq!(
            report_with_max(&graph, Some(&subject), 1),
            report(&graph, Some(&subject))
        );
    }

    #[test]
    fn legacy_graph_does_not_claim_successful_analysis() {
        let doc: crate::GraphDoc =
            serde_json::from_str(r#"{"version":1,"vertices":[],"edges":[]}"#).unwrap();
        let graph = crate::graph_from_doc(&doc);
        assert_eq!(report(&graph, None)["state"], "unavailable");
        assert_eq!(report(&graph, None)["summary"]["total"], 0);
    }
}
