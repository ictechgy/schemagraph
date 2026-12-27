//! 객체 레벨로 투영한 그래프의 `dead`가 컬럼 DEFAULT의 후보를 잃지 않는지 본다.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};

fn run(root: &Path, arguments: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_schemagraph"))
        .current_dir(root)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
}

fn object(name: &str, kind: &str, default: Option<&str>) -> Value {
    let columns = if kind == "table" {
        json!([{"name": "id", "data_type": "bigint", "nullable": true, "ordinal": 1,
                "pk_position": 0, "default": default}])
    } else {
        json!([])
    };
    json!({"name": name, "kind": kind, "columns": columns,
           "constraints": [], "indexes": [], "triggers": []})
}

/// 문서를 스캔한 그래프와 그것을 객체 레벨로 투영한 그래프의 `dead` 보고서.
fn dead(schemas: Value) -> [Value; 2] {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let document = json!({"version": 1, "dialect": "postgres", "reader": "test",
                          "limitations": [], "schemas": schemas});
    fs::write(root.join("doc.json"), document.to_string()).unwrap();
    run(root, &["scan", "--document", "doc.json", "-o", "full.json"]);
    let projected = run(
        root,
        &[
            "graph",
            "--graph",
            "full.json",
            "--format",
            "json",
            "--level",
            "object",
        ],
    );
    fs::write(root.join("object.json"), projected.to_string()).unwrap();
    ["full.json", "object.json"].map(|graph| run(root, &["dead", "--graph", graph]))
}

fn names(report: &Value) -> Vec<&str> {
    let candidates = report["candidates"].as_array().unwrap();
    candidates
        .iter()
        .map(|candidate| candidate["id"].as_str().unwrap())
        .collect()
}

fn counts_routines(report: &Value) -> bool {
    let notes = report["limitations"].as_array().unwrap();
    notes.iter().any(|note| {
        note.as_str()
            .unwrap()
            .starts_with("routines named by ambiguous")
    })
}

#[test]
fn an_object_level_graph_keeps_the_candidates_of_column_defaults() {
    let setval = |signature: &str| {
        json!({"name": "setval", "kind": "function", "signature": signature,
               "language": "sql", "body": "SELECT 1"})
    };
    let default = "(setval('q'::regclass, 5::bigint) + setval('s.q'::text, 5::bigint, true))";
    let reports = dead(json!([{
        "name": "s",
        "objects": [object("i", "table", Some(default)), object("q", "sequence", None)],
        "routines": [setval("regclass, bigint"), setval("text, bigint, boolean")]
    }]));
    for report in &reports {
        let found = names(report);
        assert!(
            !found.iter().any(|name| name.contains("setval")),
            "{report}"
        );
        assert!(counts_routines(report), "{report}");
    }
    assert_eq!(names(&reports[0]), names(&reports[1]));
}

#[test]
fn ambiguous_sequences_are_not_counted_as_routines() {
    let schema =
        |name: &str, objects: Value| json!({"name": name, "objects": objects, "routines": []});
    let reports = dead(json!([
        schema(
            "d",
            json!([
                object("i", "table", Some("nextval('q'::regclass)")),
                object("q", "sequence", None)
            ])
        ),
        schema("s", json!([object("q", "sequence", None)])),
    ]));
    for report in &reports {
        assert!(!counts_routines(report), "{report}");
        assert!(
            !names(report).iter().any(|name| name.ends_with(".q")),
            "{report}"
        );
    }
}

/// 트리거는 누가 부르지 않아도 실행된다. 투영이 트리거 정점을 지워도 그 뷰와 트리거가 부르는 함수는 쓰인다.
#[test]
fn an_object_level_graph_keeps_what_a_view_trigger_reaches() {
    let function = |name: &str, signature: &str| {
        json!({"name": name, "kind": "function", "signature": signature,
               "language": "sql", "body": "SELECT 1"})
    };
    let mut view = object("v", "view", None);
    view["body"] = json!("SELECT 1 AS id");
    view["triggers"] = json!([{
        "name": "trg", "timing": "INSTEAD OF", "events": ["INSERT"],
        "body": "CREATE TRIGGER trg INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION s.tf()"
    }]);
    for (routines, live) in [
        // 모호한 호출의 후보와 확정한 호출 모두 남는다.
        (
            json!([
                function("tf", ""),
                function("tf", "integer"),
                function("idle", "")
            ]),
            ["s.tf", "s.tf(integer)"].as_slice(),
        ),
        (
            json!([function("tf", ""), function("idle", "")]),
            ["s.tf"].as_slice(),
        ),
    ] {
        let reports = dead(json!([{"name": "s", "objects": [view], "routines": routines}]));
        for report in &reports {
            let found = names(report);
            assert!(!live.iter().any(|name| found.contains(name)), "{report}");
            assert!(!found.contains(&"s.v"), "{report}");
            assert!(found.contains(&"s.idle"), "{report}");
        }
        assert_eq!(names(&reports[0]), names(&reports[1]));
    }
}

/// 뷰 컬럼의 DEFAULT는 뷰를 조회하는 곳이 없어도 실행된다. 투영이 컬럼을 지워 뷰가 의존자가 되어도 함수는 쓰인다.
#[test]
fn an_object_level_graph_keeps_what_a_view_column_default_calls() {
    let function = |name: &str, signature: &str, body: &str| {
        json!({"name": name, "kind": "function", "signature": signature,
               "language": "sql", "body": body})
    };
    let mut view = object("v", "view", None);
    view["body"] = json!("SELECT 1 AS id");
    view["columns"] = json!([{"name": "id", "data_type": "bigint", "nullable": true,
                              "ordinal": 1, "pk_position": 0, "default": "s.calc_total(1)"}]);
    for (overloads, live) in [
        (
            vec!["integer"],
            ["s.calc_total(integer)", "s.helper"].as_slice(),
        ),
        (
            vec!["integer", "bigint"],
            ["s.calc_total(integer)", "s.calc_total(bigint)", "s.helper"].as_slice(),
        ),
    ] {
        let mut routines = vec![
            function("helper", "", "SELECT 1"),
            function("idle", "", "SELECT 1"),
        ];
        let calls = |signature| function("calc_total", signature, "SELECT s.helper()");
        routines.extend(overloads.into_iter().map(calls));
        let reports = dead(json!([{"name": "s", "objects": [view], "routines": routines}]));
        for report in &reports {
            let found = names(report);
            assert!(!live.iter().any(|name| found.contains(name)), "{report}");
            // 뷰 자신은 원본 그래프에서도 쓰는 곳이 없다.
            assert!(found.contains(&"s.v"), "{report}");
            assert!(found.contains(&"s.idle"), "{report}");
        }
        assert_eq!(names(&reports[0]), names(&reports[1]));
    }
}

/// 이름에 근거 문구와 같은 말이 들어 있어도 컬럼 DEFAULT의 의존으로 보지 않는다.
#[test]
fn names_that_read_like_a_default_do_not_keep_a_function() {
    let function = |name: &str| {
        json!({"name": name, "kind": "function", "signature": "",
               "language": "sql", "body": "SELECT 1"})
    };
    let mut view = object("v", "view", None);
    view["body"] = json!("SELECT \"column x DEFAULT y\".helper() AS id");
    let mut caller = function("caller");
    caller["body"] = json!("SELECT \"column x DEFAULT y\".helper()");
    let reports = dead(json!([{"name": "column x DEFAULT y", "objects": [view],
                               "routines": [function("helper"), caller]}]));
    for report in &reports {
        let found = names(report);
        for name in ["v", "caller", "helper"] {
            let id = format!("column x DEFAULT y.{name}");
            assert!(found.contains(&id.as_str()), "{id}: {report}");
        }
    }
}
