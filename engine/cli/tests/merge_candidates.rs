//! 문서화된 다중 DB 흐름(`merge` → `dead`)에서 모호한 오버로드 호출의 후보가
//! namespace를 붙인 정점을 가리키는지 검증한다. 로컬 id로 남으면 `dead`가 근거를 잃어
//! 보존한 호출자가 부를 수 있는 오버로드를 의존자 없는 후보로 낸다.

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

/// `source_id`를 가진 PostgreSQL 문서를 쓴다.
fn document(root: &Path, file: &str, source_id: &str, routines: Value) {
    let document = json!({
        "version": 1, "reader": "fixture", "dialect": "postgres", "limitations": [],
        "context": {"source_id": source_id, "catalog_complete": true},
        "schemas": [{"name": "public", "objects": [{
            "name": "orders", "kind": "table", "constraints": [], "indexes": [], "triggers": [],
            "columns": [
                {"name": "id", "data_type": "integer", "nullable": false, "ordinal": 1, "pk_position": 1}
            ]}],
            "routines": routines}]
    });
    fs::write(root.join(file), serde_json::to_vec(&document).unwrap()).unwrap();
}

fn run(root: &Path, args: &[&str]) -> (i32, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_schemagraph"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    let stdout = if output.stdout.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&output.stdout).unwrap()
    };
    (output.status.code().unwrap(), stdout)
}

#[test]
fn merged_graph_keeps_ambiguous_call_candidates_for_dead() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    document(
        root,
        "app.json",
        "app",
        json!([
            {"name": "caller", "kind": "function", "language": "sql", "body": "SELECT over(1)"},
            {"name": "over", "kind": "function", "language": "sql", "signature": "integer", "body": "SELECT 1"},
            {"name": "over", "kind": "function", "language": "sql", "signature": "text", "body": "SELECT 2"}
        ]),
    );
    document(root, "reporting.json", "reporting", json!([]));
    let (code, _) = run(
        root,
        &[
            "merge",
            "app.json",
            "reporting.json",
            "-o",
            "combined.graph.json",
        ],
    );
    assert_eq!(code, 0);

    let graph: Value =
        serde_json::from_slice(&fs::read(root.join("combined.graph.json")).unwrap()).unwrap();
    let caller = graph["analysis"]
        .as_array()
        .unwrap()
        .iter()
        .find(|analysis| analysis["id"] == "app::public.caller")
        .unwrap_or_else(|| panic!("{graph}"));
    assert_eq!(
        caller["diagnostics"][0]["candidates"],
        json!(["app::public.over(integer)", "app::public.over(text)"]),
        "{caller}"
    );

    // 보존한 호출자가 부를 수 있는 두 오버로드는 후보가 아니다.
    let (code, report) = run(
        root,
        &[
            "dead",
            "--graph",
            "combined.graph.json",
            "--retain",
            "app::public.caller",
            "--strict",
        ],
    );
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["candidates"], json!([]), "{report}");
    assert!(
        report["limitations"].as_array().unwrap().iter().any(|note| note
            == "routines named by ambiguous overloaded calls: 2; each is kept while a live caller may reach it"),
        "{report}"
    );
}

/// 인자 타입만 다른 `calc` 오버로드 `count`개와 그것을 부르는 `caller`.
fn overloaded(count: usize) -> Value {
    let mut routines = vec![
        json!({"name": "caller", "kind": "function", "language": "sql", "body": "SELECT calc(1)"}),
    ];
    routines.extend((0..count).map(|i| {
        json!({"name": "calc", "kind": "function", "language": "sql",
               "signature": format!("t{i:03}"), "body": "SELECT 1"})
    }));
    json!(routines)
}

fn candidate_ids(report: &Value) -> Vec<&str> {
    report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["id"].as_str().unwrap())
        .collect()
}

/// 후보를 일부만 실은 진단은 이름으로 나머지를 되찾는다. 다른 DB의 동명 routine은 그 이름이 아니다.
#[test]
fn capped_candidates_do_not_reach_another_database() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    document(
        root,
        "other.json",
        "other",
        json!([{"name": "calc", "kind": "function", "language": "sql",
                "signature": "integer", "body": "SELECT 1"}]),
    );
    for count in [64, 65, 100] {
        document(root, "app.json", "app", overloaded(count));
        let (code, _) = run(
            root,
            &["merge", "app.json", "other.json", "-o", "graph.json"],
        );
        assert_eq!(code, 0);
        let (code, report) = run(
            root,
            &[
                "dead",
                "-g",
                "graph.json",
                "--retain",
                "app::public.caller",
                "--strict",
            ],
        );
        // 같은 DB의 오버로드는 싣지 못한 것까지 살아 있고, 다른 DB의 함수만 후보다.
        assert_eq!(code, 1, "{count}: {report}");
        assert_eq!(
            candidate_ids(&report),
            ["other::public.calc(integer)"],
            "{count}"
        );
        assert!(
            report["limitations"].as_array().unwrap().iter().any(|note| note
                == &json!(format!("routines named by ambiguous overloaded calls: {count}; each is kept while a live caller may reach it"))),
            "{count}: {report}"
        );
    }
}

/// `FROM orders`가 가리킬 수 있는 것은 관계다. 같은 이름의 함수는 후보를 싣지 못했어도 불리지 않는다.
#[test]
fn capped_relation_candidates_do_not_name_a_routine() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for count in [64, 65] {
        let mut schemas: Vec<Value> = (0..count)
            .map(|i| {
                json!({"name": format!("s{i:03}"), "routines": [], "objects": [{
                    "name": "orders", "kind": "table", "constraints": [], "indexes": [], "triggers": [],
                    "columns": [{"name": "id", "data_type": "integer", "nullable": false,
                                 "ordinal": 1, "pk_position": 1}]}]})
            })
            .collect();
        schemas.push(json!({"name": "tools", "objects": [], "routines": [
            {"name": "keeper", "kind": "function", "language": "plpgsql",
             "body": "BEGIN SET LOCAL search_path = s000; PERFORM count(*) FROM orders; END"},
            {"name": "orders", "kind": "function", "language": "sql", "body": "SELECT 1"}
        ]}));
        let value = json!({
            "version": 1, "reader": "fixture", "dialect": "postgres", "limitations": [],
            "schemas": schemas
        });
        fs::write(
            root.join("catalog.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        let (code, _) = run(
            root,
            &["scan", "--document", "catalog.json", "-o", "graph.json"],
        );
        assert_eq!(code, 0);
        let graph: Value =
            serde_json::from_slice(&fs::read(root.join("graph.json")).unwrap()).unwrap();
        // 전제: 관계 후보를 실은 진단이 있다.
        let shown = graph["analysis"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|analysis| analysis["diagnostics"].as_array().into_iter().flatten())
            .filter_map(|diagnostic| diagnostic["candidates"].as_array())
            .map(Vec::len)
            .max();
        assert_eq!(shown, Some(64), "{count}: {graph}");
        let (_, report) = run(
            root,
            &["dead", "-g", "graph.json", "--retain", "tools.keeper"],
        );
        assert!(
            candidate_ids(&report).contains(&"tools.orders"),
            "{count}: {report}"
        );
        assert!(
            !report.to_string().contains("ambiguous overloaded calls"),
            "{report}"
        );
    }
}
