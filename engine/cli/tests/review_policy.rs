use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn document(path: &Path, source_id: &str, removed_name: bool) {
    let mut columns = vec![json!({
        "name": "id",
        "data_type": "integer",
        "nullable": false,
        "ordinal": 1,
        "pk_position": 1
    })];
    if !removed_name {
        columns.push(json!({
            "name": "name",
            "data_type": "text",
            "nullable": true,
            "ordinal": 2,
            "pk_position": 0
        }));
    }
    let value = json!({
        "version": 1,
        "dialect": "sqlite",
        "reader": "review-policy-test",
        "limitations": [],
        "context": {
            "source_id": source_id,
            "database": "review",
            "schema_filter": ["app"],
            "catalog_complete": true
        },
        "schemas": [{
            "name": "app",
            "objects": [{
                "name": "users",
                "kind": "table",
                "columns": columns,
                "constraints": [],
                "indexes": [],
                "triggers": []
            }],
            "routines": []
        }],
        "dependencies": []
    });
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn mark_incomplete(path: &Path) {
    let mut value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    value["limitations"] = json!(["catalog fixture intentionally incomplete"]);
    value["context"]["catalog_complete"] = json!(false);
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn policy(path: &Path) {
    fs::write(
        path,
        "version = 1\nfail_threshold = \"high\"\n[severity]\ncolumn-removed = \"high\"\n",
    )
    .unwrap();
}

fn low_severity_policy(path: &Path) {
    fs::write(
        path,
        "version = 1\nfail_threshold = \"high\"\n[severity]\ncolumn-removed = \"low\"\n",
    )
    .unwrap();
}

fn run(before: &Path, after: &Path, values: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_schemagraph"));
    command.arg("review").arg(before).arg(after).args(values);
    command.output().unwrap()
}

fn json_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout was not JSON: {error}; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn edit_document(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    edit(&mut value);
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn index(predicate: &str, unique: bool) -> Value {
    json!({"name":"users_idx", "unique":unique, "columns":["id"],
           "definition_complete":true, "predicate":predicate, "has_predicate":true})
}

#[test]
fn changed_index_predicate_and_unique_index_addition_require_review() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    document(&before, "prod", false);
    document(&after, "prod", false);
    edit_document(&before, |doc| {
        doc["schemas"][0]["objects"][0]["indexes"] = json!([index("id > 0", true)])
    });
    edit_document(&after, |doc| {
        doc["schemas"][0]["objects"][0]["indexes"] = json!([index("id > 1", true)])
    });
    let changed = run(&before, &after, &["--strict"]);
    assert_eq!(changed.status.code(), Some(1));
    assert_eq!(
        json_output(&changed)["changes"][0]["change"],
        "indexes-changed"
    );
    document(&before, "prod", false);
    let added = run(&before, &after, &["--strict"]);
    assert_eq!(added.status.code(), Some(1));
    assert_eq!(
        json_output(&added)["changes"][0]["change"],
        "unique-index-added"
    );
}

#[test]
fn empty_schema_removal_is_a_reviewable_change() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    document(&before, "prod", false);
    document(&after, "prod", false);
    edit_document(&before, |doc| {
        doc["schemas"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"empty.schema", "objects":[], "routines":[]}))
    });
    for path in [&before, &after] {
        edit_document(path, |doc| {
            doc["context"]
                .as_object_mut()
                .unwrap()
                .remove("schema_filter");
        });
    }
    let removed = run(&before, &after, &["--strict"]);
    assert_eq!(removed.status.code(), Some(1));
    let report = json_output(&removed);
    assert_eq!(report["totalChanges"], 1);
    assert_eq!(report["changes"][0]["change"], "schema-removed");
    assert_eq!(report["changes"][0]["id"], "empty%2Eschema");
}

#[test]
fn baseline_cannot_overwrite_its_catalog_input() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    document(&before, "prod", false);
    document(&after, "prod", true);
    let original = fs::read(&before).unwrap();
    let output = run(
        &before,
        &after,
        &["--write-baseline", before.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::read(&before).unwrap(), original);
}

#[test]
fn absent_database_identity_does_not_allow_baseline_suppression() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    document(&before, "prod", false);
    document(&after, "prod", true);
    for path in [&before, &after] {
        edit_document(path, |doc| {
            doc["context"].as_object_mut().unwrap().remove("database");
        });
    }
    let baseline = directory.path().join("baseline.json");
    let output = run(
        &before,
        &after,
        &["--write-baseline", baseline.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(!baseline.exists());
}

#[test]
fn policy_gate_counts_hidden_changes_when_max_changes_is_zero() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let policy_path = directory.path().join("review.toml");
    document(&before, "prod", false);
    document(&after, "prod", true);
    policy(&policy_path);

    let output = run(
        &before,
        &after,
        &[
            "--strict",
            "--policy",
            policy_path.to_str().unwrap(),
            "--max-changes",
            "0",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_output(&output);
    assert_eq!(value["totalChanges"], 1);
    assert_eq!(value["changes"].as_array().unwrap().len(), 0);
    assert_eq!(value["policy"]["failed"], true);
    assert_eq!(value["policy"]["findings"].as_array().unwrap().len(), 0);

    let sarif = run(
        &before,
        &after,
        &[
            "--strict",
            "--policy",
            policy_path.to_str().unwrap(),
            "--format",
            "sarif",
            "--max-changes",
            "0",
        ],
    );
    assert_eq!(sarif.status.code(), Some(1));
    let sarif_value = json_output(&sarif);
    assert_eq!(
        sarif_value["runs"][0]["results"].as_array().unwrap().len(),
        0
    );
    assert_eq!(
        sarif_value["runs"][0]["properties"]["policy"]["failedFindings"],
        1
    );
}

#[test]
fn strict_with_policy_uses_policy_threshold_instead_of_legacy_review_gate() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let policy_path = directory.path().join("review.toml");
    document(&before, "prod", false);
    document(&after, "prod", true);
    low_severity_policy(&policy_path);

    let output = run(
        &before,
        &after,
        &["--strict", "--policy", policy_path.to_str().unwrap()],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_output(&output);
    assert_eq!(value["policy"]["failed"], false);

    let report_only = directory.path().join("report-only.toml");
    policy(&report_only);
    let report_only_output = run(
        &before,
        &after,
        &["--policy", report_only.to_str().unwrap()],
    );
    assert_eq!(report_only_output.status.code(), Some(0));
    assert_eq!(json_output(&report_only_output)["policy"]["failed"], true);
}

#[test]
fn baseline_is_existing_only_for_the_same_logical_source() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let baseline = directory.path().join("review-baseline.json");
    let policy_path = directory.path().join("review.toml");
    document(&before, "prod", false);
    document(&after, "prod", true);
    policy(&policy_path);

    let write = run(
        &before,
        &after,
        &["--write-baseline", baseline.to_str().unwrap()],
    );
    assert_eq!(
        write.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&write.stderr)
    );
    let existing = run(
        &before,
        &after,
        &[
            "--policy",
            policy_path.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--strict",
        ],
    );
    assert_eq!(
        existing.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&existing.stderr)
    );
    let value = json_output(&existing);
    assert_eq!(value["policy"]["findings"][0]["baselineState"], "existing");
    assert_eq!(value["policy"]["findings"][0]["suppressed"], true);

    document(&before, "staging", false);
    document(&after, "staging", true);
    let different_source = run(
        &before,
        &after,
        &[
            "--policy",
            policy_path.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--strict",
        ],
    );
    assert_eq!(different_source.status.code(), Some(1));
    let value = json_output(&different_source);
    assert_eq!(value["policy"]["findings"][0]["baselineState"], "new");
    assert_eq!(value["policy"]["findings"][0]["suppressed"], false);
}

#[test]
fn baseline_and_waiver_cannot_suppress_an_incomplete_comparison() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let baseline = directory.path().join("review-baseline.json");
    let waiver = directory.path().join("review-waiver.toml");
    document(&before, "prod", false);
    document(&after, "prod", true);
    let write = run(
        &before,
        &after,
        &["--write-baseline", baseline.to_str().unwrap()],
    );
    assert_eq!(write.status.code(), Some(0));
    let baseline_value: Value = serde_json::from_slice(&fs::read(&baseline).unwrap()).unwrap();
    let fingerprint = baseline_value["fingerprints"][0].as_str().unwrap();
    fs::write(
        &waiver,
        format!(
            "version = 1\nfail_threshold = \"high\"\nwaivers = [{{ fingerprint = \"{fingerprint}\", reason = \"tracked\", expires = \"2026-12-31\" }}]\n"
        ),
    )
    .unwrap();
    mark_incomplete(&after);

    let baseline_output = run(&before, &after, &["--baseline", baseline.to_str().unwrap()]);
    assert_eq!(baseline_output.status.code(), Some(2));
    let waiver_output = run(
        &before,
        &after,
        &[
            "--policy",
            waiver.to_str().unwrap(),
            "--as-of",
            "2026-09-22",
        ],
    );
    assert_eq!(waiver_output.status.code(), Some(2));
}

#[test]
fn malformed_policy_is_a_cli_error_and_sarif_has_logical_locations() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let invalid = directory.path().join("invalid.toml");
    document(&before, "prod", false);
    document(&after, "prod", true);
    fs::write(
        &invalid,
        "version = 1\nfail_threshold = \"high\"\n[severity]\nmade-up-rule = \"high\"\n",
    )
    .unwrap();
    let malformed = run(&before, &after, &["--policy", invalid.to_str().unwrap()]);
    assert_eq!(malformed.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&malformed.stderr).contains("unknown review policy change kind")
    );

    let sarif = run(&before, &after, &["--format", "sarif"]);
    assert_eq!(sarif.status.code(), Some(0));
    let value = json_output(&sarif);
    assert_eq!(value["version"], "2.1.0");
    let result = &value["runs"][0]["results"][0];
    assert!(result["locations"][0]["logicalLocations"].is_array());
    assert!(result.get("physicalLocation").is_none());
}

/// review finding의 impacted도 query·impact와 같은 `via`를 싣는다.
///
/// RELEASE-NOTES와 ANALYSIS가 이 계약을 약속하므로, review 직렬화가 공용 이웃
/// 직렬화를 거치지 않게 바뀌면 여기서 드러나야 한다.
#[test]
fn review_findings_carry_via_on_impacted_objects() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    document(&before, "prod", false);
    document(&after, "prod", true);
    for path in [&before, &after] {
        edit_document(path, |doc| {
            doc["schemas"][0]["objects"]
                .as_array_mut()
                .unwrap()
                .push(json!({
                    "name": "user_names",
                    "kind": "view",
                    "body": "CREATE VIEW user_names AS SELECT name FROM users",
                    "columns": [{"name": "name", "data_type": "text", "nullable": true,
                                 "ordinal": 1, "pk_position": 0}],
                    "constraints": [],
                    "indexes": [],
                    "triggers": []
                }))
        });
    }
    let output = run(&before, &after, &[]);
    let report = json_output(&output);
    let changes = report["changes"].as_array().unwrap();
    let with_impacted: Vec<&Value> = changes
        .iter()
        .filter(|change| {
            change["impacted"]
                .as_array()
                .is_some_and(|impacted| !impacted.is_empty())
        })
        .collect();
    assert!(
        !with_impacted.is_empty(),
        "fixture must produce a finding with impacted objects: {report}"
    );
    for change in with_impacted {
        for neighbor in change["impacted"].as_array().unwrap() {
            let via = neighbor["via"]
                .as_str()
                .unwrap_or_else(|| panic!("impacted entry without via: {neighbor}"));
            assert!(!via.is_empty());
            if neighbor["distance"] == 1 {
                assert_eq!(via, change["id"].as_str().unwrap(), "{change}");
            }
        }
    }
}

/// SQLite 테이블의 COLLATE만 다른 두 변경. 컬럼 메타데이터는 같고 DDL 원문만 다르므로, 원문이
/// fingerprint에 없으면 A→B 승인이 검토하지 않은 A→C를 덮는다.
#[test]
fn a_baseline_does_not_cover_a_different_table_definition() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let ddl =
        |collation: &str| format!("CREATE TABLE users(id INTEGER, name TEXT COLLATE {collation})");
    for (name, collation) in [("a", "BINARY"), ("b", "NOCASE"), ("c", "RTRIM")] {
        document(&path(name), "prod", false);
        edit_document(&path(name), |doc| {
            doc["schemas"][0]["objects"][0]["body"] = json!(ddl(collation))
        });
    }
    let baseline = path("base.json");
    let baseline = baseline.to_str().unwrap();
    let written = run(&path("a"), &path("b"), &["--write-baseline", baseline]);
    assert_eq!(written.status.code(), Some(0));
    let strict = ["--strict", "--require-complete", "--baseline", baseline];
    let same = run(&path("a"), &path("b"), &strict);
    assert_eq!(same.status.code(), Some(0), "{same:?}");
    let other = run(&path("a"), &path("c"), &strict);
    assert_eq!(other.status.code(), Some(1), "{other:?}");

    // 새 테이블을 승인한 기준선도 같은 이름의 다른 DDL을 덮지 않는다.
    let empty = path("empty");
    document(&empty, "prod", false);
    edit_document(&empty, |doc| doc["schemas"][0]["objects"] = json!([]));
    let policy = path("policy.toml");
    fs::write(&policy, "version = 1\nfail_threshold = \"info\"\n").unwrap();
    let policy = policy.to_str().unwrap();
    let added = path("added.json");
    let added = added.to_str().unwrap();
    run(&empty, &path("b"), &["--write-baseline", added]);
    let strict = ["--strict", "--policy", policy, "--baseline", added];
    assert_eq!(run(&empty, &path("b"), &strict).status.code(), Some(0));
    assert_eq!(run(&empty, &path("c"), &strict).status.code(), Some(1));
}

/// 기본 문서의 객체를 통째로 바꾼다.
fn with_objects(path: &Path, dialect: &str, objects: Vec<Value>) {
    document(path, "prod", false);
    edit_document(path, |doc| {
        doc["dialect"] = json!(dialect);
        doc["schemas"][0]["objects"] = json!(objects);
    });
}

fn object(name: &str, kind: &str, columns: &[&str], constraints: Vec<Value>) -> Value {
    json!({
        "name": name, "kind": kind,
        "columns": columns.iter().enumerate().map(|(index, column)| json!({
            "name": column, "data_type": "integer", "nullable": true,
            "ordinal": index + 1, "pk_position": 0
        })).collect::<Vec<_>>(),
        "constraints": constraints, "indexes": [], "triggers": []
    })
}

fn view(name: &str, body: &str) -> Value {
    let mut value = object(name, "view", &["ID"], vec![]);
    value["body"] = json!(body);
    value
}

fn foreign_key(name: &str, columns: [&str; 2], parent: &str) -> Value {
    json!({"name": name, "kind": "fk", "columns": columns,
           "referenced": {"table": parent, "columns": ["a", "z"]}})
}

fn changes(report: &Value) -> Vec<String> {
    let mut found: Vec<String> = report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| {
            format!(
                "{} {} {}",
                change["change"].as_str().unwrap(),
                change["id"].as_str().unwrap(),
                change["impactSnapshot"].as_str().unwrap()
            )
        })
        .collect();
    found.sort();
    found
}

/// 이름이 같은 FK 가운데 하나의 대상이 바뀐 것을 변경 0건의 완전한 비교로 내지 않는다.
#[test]
fn foreign_keys_sharing_a_name_never_hide_a_retarget() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let write = |path: &Path, names: [&str; 2], second: &str, reversed: bool| {
        let mut keys = vec![
            foreign_key(names[0], ["x", "y"], "q"),
            foreign_key(names[1], ["u", "v"], second),
        ];
        if reversed {
            keys.reverse();
        }
        let mut objects: Vec<Value> = ["p", "q", "r"]
            .iter()
            .map(|name| object(name, "table", &["a", "z"], vec![]))
            .collect();
        objects.push(object("c", "table", &["x", "y", "u", "v"], keys));
        with_objects(path, "sqlite", objects);
    };
    let strict = ["--strict", "--require-complete"];

    // 이름이 서로 다르면 변경 한 건이다.
    write(&before, ["c_fk_0", "c_fk_2"], "p", false);
    write(&after, ["c_fk_0", "c_fk_2"], "r", false);
    let output = run(&before, &after, &strict);
    assert_eq!(output.status.code(), Some(1));
    let report = json_output(&output);
    assert_eq!(report["totalChanges"], 1);
    assert_eq!(report["complete"], true);

    // 이름이 같으면 변경을 세되, 어느 키인지 이름으로 가릴 수 없으므로 불완전한 비교다.
    for reversed in [false, true] {
        write(&before, ["c_fk_0", "c_fk_0"], "p", false);
        write(&after, ["c_fk_0", "c_fk_0"], "r", reversed);
        let output = run(&before, &after, &strict);
        assert_eq!(output.status.code(), Some(2));
        let report = json_output(&output);
        assert_eq!(report["totalChanges"], 1, "{report}");
        assert_eq!(report["complete"], false);
    }
    write(&after, ["c_fk_0", "c_fk_0"], "p", true);
    let output = run(&before, &after, &strict);
    assert_eq!(output.status.code(), Some(2));
    let report = json_output(&output);
    assert_eq!(report["totalChanges"], 0);
    assert_eq!(report["complete"], false);
}

/// 같은 이름의 객체 하나만 사라지거나 생기면 남은 객체의 id가 옮겨져도 그 하나만 변경이다.
#[test]
fn an_object_keeps_its_identity_when_its_namesake_comes_or_goes() {
    let directory = tempfile::tempdir().unwrap();
    let both = directory.path().join("both.json");
    let alone = directory.path().join("alone.json");
    let sequence = || object("Q", "sequence", &[], vec![]);
    let reader = || view("V", "SELECT Q.NEXTVAL AS ID FROM SYSIBM.SYSDUMMY1");
    with_objects(
        &both,
        "db2",
        vec![
            object("Q", "table", &["ID"], vec![]),
            sequence(),
            reader(),
            view("W", "SELECT ID FROM app.Q"),
        ],
    );
    with_objects(&alone, "db2", vec![sequence(), reader()]);
    let impacted = |report: &Value, id: &str| -> Vec<String> {
        let change = report["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|change| change["id"] == id)
            .unwrap();
        change["impacted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    };

    let removed = json_output(&run(&both, &alone, &[]));
    assert_eq!(
        changes(&removed),
        ["object-removed app.Q before", "object-removed app.W before"]
    );
    assert!(!impacted(&removed, "app.Q").contains(&"app.V".to_owned()));

    let added = json_output(&run(&alone, &both, &[]));
    assert_eq!(
        changes(&added),
        ["object-added app.Q after", "object-added app.W after"]
    );
    // 새 테이블의 영향은 이전에 그 id를 쓰던 시퀀스의 사용자가 아니다.
    assert!(!impacted(&added, "app.Q").contains(&"app.V".to_owned()));
}

/// 옮겨진 객체가 실제로 바뀌면 각 문서의 자기 id로 이전 몸체와 영향을 찾는다.
#[test]
fn a_moved_object_change_uses_the_ids_of_both_snapshots() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let typed = |columns: &[&str]| object("T", "type", columns, vec![]);
    with_objects(
        &before,
        "db2",
        vec![object("T", "table", &["A"], vec![]), typed(&["A", "B"])],
    );
    with_objects(&after, "db2", vec![typed(&["A"])]);
    let report = json_output(&run(&before, &after, &[]));
    assert_eq!(
        changes(&report),
        [
            "column-removed app.T@type.B before",
            "object-removed app.T before"
        ]
    );
}

/// MySQL 함수와 프로시저가 이름을 공유해도 지운 함수의 내용으로 지문을 만든다.
#[test]
fn a_baseline_does_not_cover_the_removal_of_a_different_function() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let write = |path: &Path, function: Option<&str>, reversed: bool| {
        let mut routines = vec![json!({
            "name": "x", "kind": "procedure", "language": "sql", "body": "BEGIN END"
        })];
        if let Some(body) = function {
            routines
                .push(json!({"name": "x", "kind": "function", "language": "sql", "body": body}));
        }
        if reversed {
            routines.reverse();
        }
        document(path, "prod", false);
        edit_document(path, |doc| {
            doc["dialect"] = json!("mysql");
            doc["schemas"][0]["routines"] = json!(routines);
        });
    };
    write(&path("alone"), None, false);
    write(&path("two"), Some("RETURN 2"), false);
    write(&path("three"), Some("RETURN 3"), false);
    write(&path("two-reversed"), Some("RETURN 2"), true);
    write(&path("three-reversed"), Some("RETURN 3"), true);

    let baseline = path("base.json");
    let baseline = baseline.to_str().unwrap();
    let written = run(
        &path("two"),
        &path("alone"),
        &["--write-baseline", baseline],
    );
    assert_eq!(written.status.code(), Some(0), "{written:?}");
    let strict = ["--strict", "--baseline", baseline];
    for (before, expected) in [
        ("two", 0),
        ("two-reversed", 0),
        ("three", 1),
        ("three-reversed", 1),
    ] {
        let output = run(&path(before), &path("alone"), &strict);
        assert_eq!(output.status.code(), Some(expected), "{before}: {output:?}");
        assert_eq!(
            changes(&json_output(&output)),
            ["object-removed app.x before"],
            "{before}"
        );
    }
}

/// 새 카탈로그 의존의 원천이 새 테이블이면, 이전에 그 id를 쓰던 시퀀스의 의존자를 영향으로 내지 않는다.
#[test]
fn a_new_dependency_is_traced_from_the_object_that_owns_it() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let kept = || {
        vec![
            object("Q", "sequence", &[], vec![]),
            object("P", "table", &["ID"], vec![]),
            view("V", "SELECT Q.NEXTVAL AS ID FROM SYSIBM.SYSDUMMY1"),
        ]
    };
    with_objects(&before, "db2", kept());
    let mut objects = kept();
    objects.extend([
        object("Q", "table", &["ID"], vec![]),
        view("W", "SELECT ID FROM \"app\".Q"),
    ]);
    with_objects(&after, "db2", objects);
    let depend = |source: Value| {
        json!({
            "source": source,
            "target": {"schema": "app", "name": "P", "kind": "table"},
            "catalog": "SYSCAT.TABDEP", "dependency_type": "n"
        })
    };
    let table = json!({"schema": "app", "name": "Q", "kind": "table"});
    edit_document(&after, |doc| doc["dependencies"] = json!([depend(table)]));
    let report = json_output(&run(&before, &after, &[]));
    assert_eq!(
        changes(&report),
        [
            "catalog-dependencies-changed app.Q after",
            "object-added app.Q after",
            "object-added app.W after"
        ]
    );
    let impacted = |report: &Value| -> Vec<String> {
        report["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|change| change["change"] == "catalog-dependencies-changed")
            .unwrap()["impacted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let found = impacted(&report);
    assert!(found.contains(&"app.W".to_owned()), "{found:?}");
    assert!(!found.contains(&"app.V".to_owned()), "{found:?}");

    // 두 스냅샷에 모두 있는 객체의 의존은 이전 그래프에서, 옮겨 간 id로 찾는다.
    let sequence = json!({"schema": "app", "name": "Q", "kind": "sequence"});
    edit_document(&after, |doc| {
        doc["dependencies"] = json!([depend(sequence)])
    });
    let report = json_output(&run(&before, &after, &[]));
    assert!(changes(&report).contains(&"catalog-dependencies-changed app.Q before".to_owned()));
    assert!(impacted(&report).contains(&"app.V".to_owned()));
}

/// 같은 이름의 다른 종류 객체에 생긴 같은 변경은 따로 승인한다. 기준선과 waiver 모두 그렇다.
#[test]
fn an_approval_never_crosses_the_kind_of_the_owning_object() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let routine = |file: &str, kind: &str, language: &str, value: u8| {
        document(&path(file), "prod", false);
        edit_document(&path(file), |doc| {
            doc["dialect"] = json!("postgres");
            doc["schemas"][0]["routines"] = json!([{
                "name": "x", "kind": kind, "language": language,
                "body": format!("INSERT INTO app.users(id) VALUES({value})")
            }]);
        });
    };
    for (prefix, kind, language) in [
        ("approved", "function", "sql"),
        ("procedure", "procedure", "sql"),
        ("language", "function", "plpgsql"),
    ] {
        routine(&format!("{prefix}-1"), kind, language, 1);
        routine(&format!("{prefix}-2"), kind, language, 2);
    }
    for (prefix, kind) in [
        ("fields", "type"),
        ("columns", "table"),
        ("aliases", "synonym"),
    ] {
        for (step, columns) in [("1", vec!["A", "B"]), ("2", vec!["A"])] {
            with_objects(
                &path(&format!("{prefix}-{step}")),
                "db2",
                vec![object("T", kind, &columns, vec![])],
            );
        }
    }
    for (approved, others) in [
        ("approved", ["procedure", "language"]),
        ("fields", ["columns", "aliases"]),
    ] {
        let pair = |name: &str| (path(&format!("{name}-1")), path(&format!("{name}-2")));
        let (before, after) = pair(approved);
        let baseline = path(&format!("{approved}.json"));
        let baseline = baseline.to_str().unwrap();
        let written = run(&before, &after, &["--write-baseline", baseline]);
        assert_eq!(written.status.code(), Some(0), "{written:?}");
        let approvals: Value = serde_json::from_slice(&fs::read(baseline).unwrap()).unwrap();
        let fingerprint = approvals["fingerprints"][0].as_str().unwrap();
        let policy = path(&format!("{approved}.toml"));
        fs::write(
            &policy,
            format!(
                "version = 1\nfail_threshold = \"info\"\n[[waivers]]\nfingerprint = \"{fingerprint}\"\nreason = \"reviewed\"\nexpires = \"2099-01-01\"\n"
            ),
        )
        .unwrap();
        let policy = policy.to_str().unwrap();
        for options in [
            ["--strict", "--baseline", baseline].as_slice(),
            &["--strict", "--policy", policy, "--as-of", "2026-12-27"],
        ] {
            let same = run(&before, &after, options);
            assert_eq!(same.status.code(), Some(0), "{approved} {same:?}");
            for other in others {
                let (before, after) = pair(other);
                let output = run(&before, &after, options);
                assert_eq!(output.status.code(), Some(1), "{other}: {output:?}");
            }
        }
    }
}

/// `approved` 비교에서 만든 기준선과 waiver가 각각 `other` 비교를 어떻게 끝내는지 본다.
fn exits_with_approvals_of(approved: [&Path; 2], other: [&Path; 2]) -> [Option<i32>; 2] {
    let directory = tempfile::tempdir().unwrap();
    let baseline = directory.path().join("baseline.json");
    let policy = directory.path().join("policy.toml");
    let baseline = baseline.to_str().unwrap();
    let written = run(approved[0], approved[1], &["--write-baseline", baseline]);
    assert_eq!(written.status.code(), Some(0), "{written:?}");
    let approvals: Value = serde_json::from_slice(&fs::read(baseline).unwrap()).unwrap();
    let mut text = "version = 1\nfail_threshold = \"info\"\n".to_owned();
    for fingerprint in approvals["fingerprints"].as_array().unwrap() {
        text.push_str(&format!(
            "[[waivers]]\nfingerprint = {fingerprint}\nreason = \"reviewed\"\nexpires = \"2099-01-01\"\n"
        ));
    }
    fs::write(&policy, text).unwrap();
    let policy = policy.to_str().unwrap();
    [
        ["--baseline", baseline].as_slice(),
        &["--policy", policy, "--as-of", "2026-12-27"],
    ]
    .map(|options| {
        let options = [&["--strict", "--require-complete"], options].concat();
        run(other[0], other[1], &options).status.code()
    })
}

/// 같은 철자의 의존 행이라도 실제로 가리키는 대상이 다르면 따로 승인한다. 추가와 삭제 모두 그렇다.
#[test]
fn an_approval_never_crosses_the_resolved_dependency_target() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let write = |name: &str, dialect: &str, target: Value, objects: Vec<Value>, routines: Value| {
        for (step, dependencies) in [
            ("without", json!([])),
            (
                "with",
                json!([{
                    "source": {"schema": "app", "name": "v", "kind": "view"},
                    "target": target, "catalog": "depend", "dependency_type": "n"
                }]),
            ),
        ] {
            let path = path(&format!("{name}-{step}"));
            let mut objects = objects.clone();
            objects.push(view("v", "SELECT 1 AS id"));
            with_objects(&path, dialect, objects);
            edit_document(&path, |doc| {
                doc["schemas"][0]["routines"] = routines.clone();
                doc["dependencies"] = dependencies;
            });
        }
    };
    let bare = |name: &str| json!({"schema": "app", "name": name});
    let member = json!({"schema": "app", "name": "T", "member": "A"});
    let function = |kind: &str, signature: Value| json!([{"name": "f", "kind": kind, "signature": signature, "language": "sql", "body": "SELECT 1"}]);
    for (name, kind, signature) in [
        ("integer", "function", json!("integer")),
        ("text", "function", json!("text")),
        ("none", "function", Value::Null),
        ("procedure", "procedure", json!("integer")),
    ] {
        write(
            name,
            "postgres",
            bare("f"),
            vec![],
            function(kind, signature),
        );
    }
    for kind in ["type", "table"] {
        let objects = vec![object("T", kind, &["A", "B"], vec![])];
        write(kind, "db2", bare("T"), objects.clone(), json!([]));
        write(
            &format!("{kind}-member"),
            "db2",
            member.clone(),
            objects,
            json!([]),
        );
    }
    for (approved, others) in [
        ("integer", ["text", "none", "procedure"].as_slice()),
        ("none", &["integer"]),
        ("type", &["table"]),
        ("table", &["type"]),
        ("type-member", &["table-member"]),
    ] {
        for (first, second) in [("without", "with"), ("with", "without")] {
            let pair = |name: &str| {
                [
                    path(&format!("{name}-{first}")),
                    path(&format!("{name}-{second}")),
                ]
            };
            let own = pair(approved);
            let own = [own[0].as_path(), own[1].as_path()];
            assert_eq!(
                exits_with_approvals_of(own, own),
                [Some(0); 2],
                "{approved} {second}"
            );
            for name in others {
                let other = pair(name);
                assert_eq!(
                    exits_with_approvals_of(own, [&other[0], &other[1]]),
                    [Some(1); 2],
                    "{approved} -> {name} {second}"
                );
            }
        }
    }
}

/// 생략한 시그니처와 빈 시그니처, 공백뿐인 시그니처는 추가·삭제·본문 변경의 같은 승인을 쓴다.
#[test]
fn a_blank_signature_shares_its_approval_with_an_omitted_one() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: String| directory.path().join(name);
    let signatures = [Value::Null, json!(""), json!(" "), json!("\t\n")];
    for (index, signature) in signatures.iter().enumerate() {
        for (state, body) in [("gone", None), ("one", Some(1)), ("two", Some(2))] {
            let path = path(format!("{state}-{index}"));
            document(&path, "prod", false);
            edit_document(&path, |doc| {
                doc["dialect"] = json!("mysql");
                doc["schemas"][0]["routines"] = body.map_or(json!([]), |body| {
                    json!([{"name": "x", "kind": "function", "language": "sql", "signature": signature,
                        "body": format!("SELECT {body}")}])
                });
            });
        }
    }
    for (before, after) in [("one", "gone"), ("gone", "one"), ("one", "two")] {
        let pair = |index: usize| {
            [
                path(format!("{before}-{index}")),
                path(format!("{after}-{index}")),
            ]
        };
        let approved = pair(0);
        for (index, signature) in signatures.iter().enumerate() {
            let other = pair(index);
            assert_eq!(
                exits_with_approvals_of([&approved[0], &approved[1]], [&other[0], &other[1]]),
                [Some(0); 2],
                "{before} -> {after} {signature}"
            );
        }
    }
    // 공백 시그니처와 생략은 한 식별자다. 둘 다 있으면 어느 것이 바뀌었는지 모르므로 완전한 비교가 아니다.
    let both = |name: &str, bodies: [u8; 2]| {
        let path = path(name.to_owned());
        document(&path, "prod", false);
        edit_document(&path, |doc| {
            doc["schemas"][0]["routines"] = json!([
                {"name": "x", "kind": "function", "language": "sql", "body": format!("SELECT {}", bodies[0])},
                {"name": "x", "kind": "function", "language": "sql", "signature": " ", "body": format!("SELECT {}", bodies[1])}
            ]);
        });
        path
    };
    let output = run(
        &both("first", [1, 2]),
        &both("second", [2, 1]),
        &["--strict", "--require-complete"],
    );
    assert_ne!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(json_output(&output)["complete"], json!(false));
}

/// 시그니처를 생략한 새 의존은 그 행이 있는 문서의 오버로드로 풀고, 이전 문서의 같은 오버로드에서 영향을 찾는다.
#[test]
fn a_dependency_without_a_signature_follows_the_overload_it_names() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let function = |signature: &str| json!({"name": "f", "kind": "function", "signature": signature, "language": "sql", "body": "SELECT 1"});
    let depend = |source: Value, target: Value| {
        json!({
            "source": source, "target": target,
            "catalog": "pg_depend", "dependency_type": "n"
        })
    };
    let text = json!({"schema": "app", "name": "f", "kind": "function", "signature": "text"});
    let named = |name: &str, kind: &str| json!({"schema": "app", "name": name, "kind": kind});
    let write = |path: &Path, signatures: &[&str], reader: &str, added: Option<Value>| {
        with_objects(
            path,
            "postgres",
            vec![
                object("p", "table", &["id"], vec![]),
                view(reader, "SELECT 1 AS id"),
            ],
        );
        edit_document(path, |doc| {
            doc["schemas"][0]["routines"] = json!(signatures
                .iter()
                .map(|text| function(text))
                .collect::<Vec<_>>());
            let mut rows = vec![depend(named(reader, "view"), text.clone())];
            rows.extend(added.map(|source| depend(source, named("p", "table"))));
            doc["dependencies"] = json!(rows);
        });
    };
    write(&before, &["integer", "text"], "v", None);
    for source in [
        named("f", "function"),
        json!({"schema": "app", "name": "f"}),
        text.clone(),
    ] {
        write(&after, &["text"], "w", Some(source.clone()));
        let report = json_output(&run(&before, &after, &[]));
        let change = report["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|change| {
                change["change"] == "catalog-dependencies-changed" && change["id"] == "app.f(text)"
            })
            .unwrap_or_else(|| panic!("{source}: {report}"));
        assert_eq!(change["impactSnapshot"], "before", "{source}");
        let impacted: Vec<_> = change["impacted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(impacted, ["app.v"], "{source}");
    }
}

/// 생략한 시그니처와 빈 시그니처는 같다. 남은 프로시저가 아니라 지운 함수만 삭제로 보고한다.
#[test]
fn an_empty_signature_is_the_same_as_an_omitted_one() {
    let directory = tempfile::tempdir().unwrap();
    let both = directory.path().join("both.json");
    let alone = directory.path().join("alone.json");
    let routine = |kind: &str, signature: Option<&str>| {
        let mut value = json!({"name": "x", "kind": kind, "language": "sql", "body": kind});
        if let Some(signature) = signature {
            value["signature"] = json!(signature);
        }
        value
    };
    for (first, second) in [(None, Some("")), (Some(""), None)] {
        for (path, routines) in [
            (
                &both,
                vec![routine("function", first), routine("procedure", first)],
            ),
            (&alone, vec![routine("procedure", second)]),
        ] {
            document(path, "prod", false);
            edit_document(path, |doc| {
                doc["dialect"] = json!("mysql");
                doc["schemas"][0]["routines"] = json!(routines);
            });
        }
        let report = json_output(&run(&both, &alone, &[]));
        assert_eq!(changes(&report), ["object-removed app.x before"]);
        let report = json_output(&run(&alone, &both, &[]));
        assert_eq!(changes(&report), ["object-added app.x after"]);
    }
}

/// 읽지 못했거나 모호한 DEFAULT가 있으면 완전한 비교가 아니다. 기준선을 만들지도, 완전성 검사를 통과하지도 못한다.
#[test]
fn an_incomplete_column_default_blocks_baselines_and_completeness() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let baseline = directory.path().join("baseline.json");
    let baseline = baseline.to_str().unwrap();
    let write = |path: &Path, default: &str, routines: Value| {
        with_objects(
            path,
            "postgres",
            vec![
                object("i", "table", &["id"], vec![]),
                object("q", "sequence", &[], vec![]),
            ],
        );
        edit_document(path, |doc| {
            doc["schemas"][0]["objects"][0]["columns"][0]["default"] = json!(default);
            doc["schemas"][0]["routines"] = routines;
        });
    };
    let nextval = || {
        json!([{"name": "nextval", "kind": "function", "signature": "VARIADIC regclass[]",
                "language": "sql", "body": "SELECT 1"}])
    };
    for (default, complete) in [
        ("nextval('app.q'::regclass)", false),
        ("app.f(1 ~~~ (", false),
        ("nextval('app.q'::pg_catalog.regclass, 1, 2)", true),
        ("7", true),
    ] {
        write(&before, default, nextval());
        write(&after, default, json!([]));
        // 함수가 사라진 뒤에도 문서에 같은 식이 남으면 그 호출은 풀리지 않는다.
        if complete {
            write(&after, "7", json!([]));
        }
        let report = json_output(&run(&before, &after, &[]));
        assert_eq!(report["analysisPartial"], json!(!complete), "{default}");
        assert_eq!(report["complete"], json!(complete), "{default}");
        let checked = run(&before, &after, &["--require-complete"]);
        assert_eq!(
            checked.status.code(),
            Some(if complete { 0 } else { 2 }),
            "{default}"
        );
        let written = run(&before, &after, &["--write-baseline", baseline]);
        assert_eq!(written.status.success(), complete, "{default}");
        assert_eq!(Path::new(baseline).exists(), complete, "{default}");
        if complete {
            fs::remove_file(baseline).unwrap();
        }
    }
}

/// 하나뿐인 대상을 가리키는 의존 행은 서명을 생략하든 비우든 같은 의존이다. 오버로드가 있으면 다르다.
#[test]
fn a_dependency_row_is_compared_by_the_target_it_resolves_to() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let write = |path: &Path, routines: &[Option<&str>], target: Option<&str>| {
        with_objects(path, "postgres", vec![view("v", "SELECT 1 AS id")]);
        edit_document(path, |doc| {
            let signed = |mut value: Value, signature: Option<&str>| {
                if let Some(signature) = signature {
                    value["signature"] = json!(signature);
                }
                value
            };
            doc["schemas"][0]["routines"] = routines
                .iter()
                .map(|signature| {
                    signed(
                        json!({"name": "f", "kind": "function", "language": "sql", "body": "SELECT 1"}),
                        *signature,
                    )
                })
                .collect();
            doc["dependencies"] = json!([{
                "source": {"schema": "app", "name": "v", "kind": "view"},
                "target": signed(json!({"schema": "app", "name": "f", "kind": "function"}), target),
                "catalog": "pg_depend", "dependency_type": "n"
            }]);
        });
    };
    let spellings = [None, Some(""), Some(" ")];
    for old in spellings {
        for new in spellings {
            for routine in spellings {
                write(&before, &[routine], old);
                write(&after, &[routine], new);
                let output = run(&before, &after, &["--strict"]);
                assert_eq!(output.status.code(), Some(0), "{old:?} -> {new:?}");
                let found = changes(&json_output(&output));
                assert!(found.is_empty(), "{old:?} -> {new:?}: {found:?}");
            }
            // 오버로드가 있으면 생략은 어느 것인지 모르고, 빈 서명은 인자 없는 것이다.
            let overloads = [Some(""), Some("integer")];
            write(&before, &overloads, old);
            write(&after, &overloads, new);
            let report = json_output(&run(&before, &after, &[]));
            assert_eq!(
                changes(&report).is_empty(),
                old.is_some() == new.is_some(),
                "{old:?} -> {new:?}: {report}"
            );
        }
    }
    // 생략한 이름이 다른 오버로드로 풀리게 되면 행의 글자가 같아도 대상이 바뀐 것이다.
    for target in [None, Some("text")] {
        write(&before, &[Some("integer")], None);
        write(&after, &[Some("text")], target);
        let report = json_output(&run(&before, &after, &[]));
        assert!(
            changes(&report)
                .iter()
                .any(|change| change.starts_with("catalog-dependencies-changed")),
            "{target:?}: {report}"
        );
        assert_eq!(changes(&report).len(), 3, "{target:?}: {report}");
    }
}

/// 괄호가 든 MySQL 문자열 기본값은 분석 공백이 아니다.
#[test]
fn a_mysql_string_default_with_parentheses_is_complete() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("catalog.json");
    for dialect in ["mysql", "mariadb"] {
        for (data_type, default, code) in [
            ("varchar(80)", "pending review (manual)", 0),
            ("varchar(80)", "'pending review (manual)'", 0),
            ("varchar(36)", "uuid()", 0),
            ("bigint(20)", "nextval(`app`.`q`)", 0),
            ("bigint(20)", "nextval(`app`.`gone`)", 2),
        ] {
            with_objects(
                &path,
                dialect,
                vec![
                    object("i", "table", &["id"], vec![]),
                    object("q", "sequence", &[], vec![]),
                ],
            );
            edit_document(&path, |doc| {
                let column = &mut doc["schemas"][0]["objects"][0]["columns"][0];
                column["data_type"] = json!(data_type);
                column["default"] = json!(default);
            });
            let output = run(&path, &path, &["--require-complete"]);
            assert_eq!(output.status.code(), Some(code), "{dialect} {default}");
        }
    }
}

/// 주석 안의 백틱은 MySQL 문자열 기본값을 MariaDB의 식으로 만들지 않는다.
#[test]
fn a_backtick_in_a_comment_does_not_make_a_mysql_default_incomplete() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("catalog.json");
    for (default, code) in [
        ("lastval() /* ` */", 0),
        ("lastval() -- `\n", 0),
        ("lastval(`app`.`q`)", 2),
    ] {
        with_objects(&path, "mysql", vec![object("i", "table", &["id"], vec![])]);
        edit_document(&path, |doc| {
            let column = &mut doc["schemas"][0]["objects"][0]["columns"][0];
            column["data_type"] = json!("varchar(80)");
            column["default"] = json!(default);
        });
        let output = run(&path, &path, &["--require-complete"]);
        assert_eq!(output.status.code(), Some(code), "{default:?}");
    }
}

/// 이름이 같은 테이블이 뷰로 바뀌면 의존 행이 종류를 적었든 생략했든 대상이 바뀐 것이다.
#[test]
fn a_dependency_follows_the_kind_of_the_object_it_resolves_to() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let write = |path: &Path, kind: &str, target: Option<&str>| {
        with_objects(
            path,
            "postgres",
            vec![
                view("v", "SELECT 1 AS id"),
                object("t", kind, &["id"], vec![]),
            ],
        );
        edit_document(path, |doc| {
            let mut end = json!({"schema": "app", "name": "t"});
            if let Some(kind) = target {
                end["kind"] = json!(kind);
            }
            doc["dependencies"] = json!([{
                "source": {"schema": "app", "name": "v", "kind": "view"},
                "target": end, "catalog": "pg_depend", "dependency_type": "n"
            }]);
        });
    };
    for (old, new) in [
        (None, None),
        (Some("table"), Some("view")),
        (None, Some("view")),
        (Some("table"), None),
    ] {
        write(&before, "table", old);
        write(&after, "view", new);
        let found = changes(&json_output(&run(&before, &after, &[])));
        assert_eq!(
            found,
            [
                "catalog-dependencies-changed app.v before",
                "object-kind-changed app.t before"
            ],
            "{old:?} -> {new:?}"
        );
    }
    // 대상이 그대로면 종류를 적기만 한 것은 변경이 아니다.
    for (old, new) in [(None, Some("table")), (Some("table"), None)] {
        write(&before, "table", old);
        write(&after, "table", new);
        let found = changes(&json_output(&run(&before, &after, &[])));
        assert!(found.is_empty(), "{old:?} -> {new:?}: {found:?}");
    }
}

/// 반복문 안의 임시 테이블 계보는 확정이 아니다. 완전 분석을 요구한 검토가 그것을 기준선으로 승인하지 않는다.
#[test]
fn a_repeat_loop_over_a_temporary_table_does_not_approve_a_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("catalog.json");
    let baseline = directory.path().join("baseline.json");
    for (open, close, code) in [("lp: REPEAT", "UNTIL x > 1 END REPEAT lp;", 2), ("", "", 0)] {
        with_objects(
            &path,
            "mysql",
            vec![
                object("t1", "table", &["id", "a"], vec![]),
                object("t2", "table", &["id", "a"], vec![]),
            ],
        );
        edit_document(&path, |doc| {
            doc["schemas"][0]["routines"] = json!([{
                "name": "p", "kind": "procedure", "language": "sql",
                "body": format!("BEGIN DECLARE x INT DEFAULT 0; CREATE TEMPORARY TABLE tmp AS SELECT id FROM t1; {open} INSERT INTO t2(id) SELECT id FROM tmp; INSERT INTO tmp(id) SELECT a FROM t1; SET x = x + 1; {close} END")
            }]);
        });
        let target = baseline.to_str().unwrap();
        let output = run(
            &path,
            &path,
            &["--require-complete", "--write-baseline", target],
        );
        assert_eq!(output.status.code(), Some(code), "{open:?}: {output:?}");
        assert_eq!(baseline.exists(), code == 0, "{open:?}");
    }
}

/// `ON CONFLICT DO UPDATE`만 쓰는 컬럼을 지우면 그 루틴이 영향에 든다.
#[test]
fn removing_a_column_written_only_by_an_upsert_reports_the_routine() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("before.json");
    let after = directory.path().join("after.json");
    let write = |path: &Path, columns: &[&str], action: &str| {
        with_objects(
            path,
            "postgres",
            vec![object("t1", "table", columns, vec![])],
        );
        edit_document(path, |doc| {
            doc["schemas"][0]["routines"] = json!([{
                "name": "p", "kind": "procedure", "language": "sql",
                "body": format!("INSERT INTO app.t1(id) VALUES (1) ON CONFLICT (id) {action}")
            }]);
        });
    };
    for (action, impacted) in [("DO UPDATE SET a = 1", true), ("DO NOTHING", false)] {
        write(&before, &["id", "a"], action);
        write(&after, &["id"], action);
        let report = json_output(&run(&before, &after, &[]));
        let removed = report["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|change| change["change"] == "column-removed")
            .unwrap_or_else(|| panic!("{report}"));
        assert_eq!(
            removed["impacted"].to_string().contains("app.p"),
            impacted,
            "{action}: {report}"
        );
    }
}
