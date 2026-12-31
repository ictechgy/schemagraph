//! `impact`·`review --format agent`의 CLI 계약 검사.
//!
//! 그래프와 카탈로그는 손으로 만든 합성 입력이라 기대값을 간선 목록에서 직접 도출한다.

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

/// `app.base`를 읽는 뷰 `direct`개와, 첫 뷰를 읽는 `app.a_far` 하나를 담은 graph.json.
fn write_graph(path: &Path, direct: usize, limitations: &[&str]) {
    let vertex = |name: &str, kind: &str| json!({"id": format!("app.{name}"), "kind": kind, "level": "object", "name": name, "schema": "app"});
    let edge = |from: &str, to: &str| json!({"from": format!("app.{from}"), "to": format!("app.{to}"), "kind": "reads"});
    let mut vertices = vec![vertex("base", "table"), vertex("a_far", "view")];
    let mut edges = vec![edge("a_far", "v00")];
    for index in 0..direct {
        let name = format!("v{index:02}");
        vertices.push(vertex(&name, "view"));
        edges.push(edge(&name, "base"));
    }
    let value =
        json!({"version": 2, "vertices": vertices, "edges": edges, "limitations": limitations});
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

/// 테이블 `app.t00`… 을 담은 카탈로그. `extra`면 각 테이블에 `name` 컬럼이 더 있다.
fn write_catalog(path: &Path, tables: usize, extra: bool) {
    let column = |name: &str, ordinal: u32| json!({"name": name, "data_type": "integer", "nullable": true, "ordinal": ordinal, "pk_position": 0});
    let objects: Vec<Value> = (0..tables)
        .map(|index| {
            let mut columns = vec![column("id", 1)];
            if extra {
                columns.push(column("name", 2));
            }
            json!({"name": format!("t{index:02}"), "kind": "table", "columns": columns, "constraints": [], "indexes": [], "triggers": []})
        })
        .collect();
    let value = json!({
        "version": 1, "dialect": "sqlite", "reader": "agent-format-test", "limitations": [],
        "context": {"source_id": "prod", "database": "review", "schema_filter": ["app"], "catalog_complete": true},
        "schemas": [{"name": "app", "objects": objects, "routines": []}],
        "dependencies": []
    });
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn run(args: &[&str], paths: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_schemagraph"))
        .args(args)
        .args(paths)
        .output()
        .expect("run schemagraph")
}

fn impact(graph: &Path, args: &[&str]) -> Output {
    let mut all = vec!["impact"];
    all.extend(args);
    all.push("--graph");
    run(&all, &[graph])
}

fn text(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn impact_agent는_가까운_의존자부터_한_줄씩_낸다() {
    let directory = tempfile::tempdir().unwrap();
    let graph = directory.path().join("graph.json");
    write_graph(&graph, 2, &["one", "two"]);
    let output = impact(&graph, &["base", "--format", "agent"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        text(&output),
        "[IMPACT] app.base | reached:3 | depth:2\n  d1 view app.v00\n  d1 view app.v01\n  d2 view app.a_far\nunknown: 2 limitation(s) (see --format json)\n"
    );
    write_graph(&graph, 2, &[]);
    assert!(!text(&impact(&graph, &["base", "--format", "agent"])).contains("unknown:"));
}

#[test]
fn impact_agent는_20줄에서_자르고_생략_수를_적는다() {
    let directory = tempfile::tempdir().unwrap();
    let graph = directory.path().join("graph.json");
    write_graph(&graph, 24, &[]);
    let output = text(&impact(&graph, &["base", "--format", "agent"]));
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines.len(), 22, "{output}");
    assert_eq!(lines[0], "[IMPACT] app.base | reached:25 | depth:2");
    assert_eq!(lines[20], "  d1 view app.v19");
    assert_eq!(
        lines[21],
        "  ... +5 more (re-run with --format json for full list)"
    );
}

#[test]
fn impact_기본값은_json_그대로이고_종료_코드도_형식과_무관하다() {
    let directory = tempfile::tempdir().unwrap();
    let graph = directory.path().join("graph.json");
    write_graph(&graph, 24, &["note"]);
    let default = impact(&graph, &["base"]);
    assert_eq!(
        default.stdout,
        impact(&graph, &["base", "--format", "json"]).stdout
    );
    let document: Value = serde_json::from_slice(&default.stdout).unwrap();
    assert_eq!(document["format"], "schemagraph-impact");
    assert_eq!(document["impacted"].as_array().unwrap().len(), 25);

    let missing = impact(&graph, &["nope", "--format", "agent"]);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(impact(&graph, &["nope"]).status.code(), Some(1));
    assert_eq!(
        text(&missing),
        "[IMPACT] nope | not-found | candidates:0\nunknown: 1 limitation(s) (see --format json)\n"
    );
}

#[test]
fn agent_형식이_담지_못하는_요청은_사용법_오류다() {
    let directory = tempfile::tempdir().unwrap();
    let graph = directory.path().join("graph.json");
    write_graph(&graph, 1, &[]);
    let several = impact(&graph, &["base", "v00", "--format", "agent"]);
    assert_eq!(several.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&several.stderr).contains("reports one subject"));
    let query = run(
        &["query", "base", "--format", "agent", "--graph"],
        &[&graph],
    );
    assert_eq!(query.status.code(), Some(2));
    assert!(query.stdout.is_empty());
    assert!(String::from_utf8_lossy(&query.stderr).contains("only to impact and review"));
}

#[test]
fn review_agent는_변경마다_한_줄이고_기본_json과_종료_코드를_바꾸지_않는다() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    write_catalog(&before, 22, true);
    write_catalog(&after, 22, false);
    let paths = [before.as_path(), after.as_path()];

    let agent = run(&["review", "--strict", "--format", "agent"], &paths);
    let output = text(&agent);
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines[0], "[REVIEW] changes:22 | review-required:22");
    assert_eq!(
        lines[1],
        "  column-removed app.t00.name [review-required] impacted:0"
    );
    assert_eq!(
        lines[21],
        "  ... +2 more (re-run with --format json for full list)"
    );

    let default = run(&["review", "--strict"], &paths);
    assert_eq!(
        default.stdout,
        run(&["review", "--strict", "--format", "json"], &paths).stdout
    );
    let document: Value = serde_json::from_slice(&default.stdout).unwrap();
    assert_eq!(document["kind"], "review");
    assert_eq!(default.status.code(), Some(1));
    assert_eq!(agent.status.code(), Some(1));
}

#[test]
fn review_agent는_검토가_필요한_변경을_먼저_싣고_정책_결과를_알린다() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let policy = directory.path().join("policy.toml");
    write_catalog(&before, 1, true);
    write_catalog(&after, 2, false);
    // id 순으로는 추가된 테이블이 앞서도록 이름을 바꾼다.
    let renamed = fs::read_to_string(&after).unwrap().replace("t01", "a_new");
    fs::write(&after, renamed).unwrap();
    fs::write(
        &policy,
        "version = 1\nfail_threshold = \"high\"\n[severity]\ncolumn-removed = \"high\"\n",
    )
    .unwrap();
    let output = text(&run(
        &[
            "review",
            "--format",
            "agent",
            "--policy",
            policy.to_str().unwrap(),
        ],
        &[&before, &after],
    ));
    let lines: Vec<&str> = output.lines().collect();
    assert!(
        lines[1].starts_with("  column-removed app.t00.name [review-required]"),
        "{output}"
    );
    assert!(lines[2].contains(" app.a_new [additive] "), "{output}");
    assert!(lines.contains(&"policy: failed | suppressed:0"), "{output}");
}
