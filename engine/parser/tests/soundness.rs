//! 몸체가 실제로 하는 일과 다른 간선을 `complete`로 보고하던 사례를 고정한다.
//!
//! 각 테스트는 간선(또는 간선이 없음)과 분석 상태를 함께 본다 — 확정할 수 없는 참조는 간선을
//! 빼는 것만으로 부족하고 `partial`이어야 소비자가 결과를 전부라고 읽지 않는다.

use schemagraph_core::{AnalysisState, EdgeKind, Graph, VertexId};
use schemagraph_parser::enrich_from_document;
use schemagraph_source::codec::document_from_value;
use schemagraph_source::graph::document_to_graph;
use serde_json::{json, Value};

fn object(name: &str, kind: &str, columns: &[&str]) -> Value {
    json!({
        "name": name,
        "kind": kind,
        "columns": columns.iter().enumerate().map(|(i, column)| json!({
            "name": column, "data_type": "integer", "nullable": true,
            "ordinal": i + 1, "pk_position": 0
        })).collect::<Vec<_>>(),
        "constraints": [], "indexes": [], "triggers": []
    })
}

fn table(name: &str) -> Value {
    object(name, "table", &["id", "name"])
}

fn sequence(name: &str) -> Value {
    object(name, "sequence", &[])
}

fn view(name: &str, body: &str) -> Value {
    let mut value = object(name, "view", &["id"]);
    value["body"] = json!(body);
    value
}

fn procedure(name: &str, language: &str, body: &str) -> Value {
    json!({"name": name, "kind": "procedure", "language": language, "body": body})
}

fn function(name: &str, body: &str) -> Value {
    json!({"name": name, "kind": "function", "language": "sql", "body": body})
}

struct Fixture {
    document: Value,
}

impl Fixture {
    fn new(dialect: &str) -> Self {
        Self {
            document: json!({
                "version": 1, "dialect": dialect, "reader": "soundness-test",
                "limitations": [], "schemas": []
            }),
        }
    }

    fn schema(mut self, name: &str, objects: Vec<Value>, routines: Vec<Value>) -> Self {
        let schemas = self.document["schemas"].as_array_mut().unwrap();
        schemas.push(json!({"name": name, "objects": objects, "routines": routines}));
        self
    }

    fn context(mut self, context: Value) -> Self {
        self.document["context"] = context;
        self
    }

    fn graph(self) -> Graph {
        let document = document_from_value(self.document).expect("test catalog must decode");
        let mut graph = document_to_graph(&document);
        let (_, notes) = enrich_from_document(&mut graph, &document);
        for note in notes {
            graph.add_limitation(note);
        }
        graph
    }
}

/// 한 스키마에 테이블들과 프로시저 `p` 하나를 둔 문서를 분석한다.
fn body(dialect: &str, schema: &str, tables: &[&str], name: &str, sql: &str) -> Graph {
    Fixture::new(dialect)
        .schema(
            schema,
            tables.iter().map(|name| table(name)).collect(),
            vec![procedure(name, "sql", sql)],
        )
        .graph()
}

/// `from`에서 나가는 테이블·루틴·시퀀스 간선. 컬럼 간선은 뺀다.
fn edges(graph: &Graph, from: &str) -> Vec<String> {
    let mut found: Vec<String> = graph
        .outgoing(&VertexId::from_raw(from))
        .iter()
        .filter(|edge| {
            graph
                .vertex(&edge.to)
                .is_some_and(|vertex| vertex.kind != schemagraph_core::VertexKind::Column)
        })
        .map(|edge| format!("{:?} {}", edge.kind, edge.to))
        .collect();
    found.sort();
    found.dedup();
    found
}

fn state(graph: &Graph, owner: &str) -> AnalysisState {
    graph.analysis()[&VertexId::from_raw(owner)].state
}

fn candidates(graph: &Graph, owner: &str) -> Vec<String> {
    let mut found: Vec<String> = graph.analysis()[&VertexId::from_raw(owner)]
        .diagnostics
        .iter()
        .flat_map(|diagnostic| &diagnostic.candidates)
        .map(|id| id.to_string())
        .collect();
    found.sort();
    found.dedup();
    found
}

#[test]
fn dynamic_sql_output_targets_forget_their_constant_value() {
    let tables = ["audit_log", "job_queue"];
    for sql in [
        "DECLARE sql_cmd text := 'UPDATE audit_log SET name = 1'; BEGIN EXECUTE 'SELECT name FROM job_queue WHERE id = $1' INTO sql_cmd USING 1; EXECUTE sql_cmd; END;",
        "DECLARE sql_cmd text := 'UPDATE audit_log SET name = 1'; BEGIN EXECUTE 'SELECT name FROM job_queue' INTO STRICT sql_cmd; EXECUTE sql_cmd; END;",
    ] {
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                tables.iter().map(|name| table(name)).collect(),
                vec![procedure("p", "plpgsql", sql)],
            )
            .graph();
        assert_eq!(edges(&graph, "s.p"), ["Reads s.job_queue"], "{sql}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{sql}");
    }
    let oracle = |tail: &str| {
        format!("PROCEDURE P IS sql_cmd VARCHAR2(99) := 'UPDATE AUDIT_LOG SET NAME = 1'; BEGIN {tail} EXECUTE IMMEDIATE sql_cmd; END;")
    };
    for binding in [
        "EXECUTE IMMEDIATE 'BEGIN q(:1, :2); END;' USING IN 1, OUT sql_cmd;",
        "EXECUTE IMMEDIATE 'BEGIN q(:1); END;' USING IN OUT sql_cmd;",
        "EXECUTE IMMEDIATE 'SELECT NAME FROM JOB_QUEUE' BULK COLLECT INTO sql_cmd;",
        "EXECUTE IMMEDIATE 'DELETE FROM JOB_QUEUE RETURNING NAME INTO :1' RETURNING INTO sql_cmd;",
    ] {
        let graph = body(
            "oracle",
            "APP",
            &["AUDIT_LOG", "JOB_QUEUE"],
            "P",
            &oracle(binding),
        );
        assert!(
            !edges(&graph, "APP.P").contains(&"Writes APP.AUDIT_LOG".to_owned()),
            "{binding}: {:?}",
            edges(&graph, "APP.P")
        );
        assert_eq!(state(&graph, "APP.P"), AnalysisState::Partial, "{binding}");
    }
    // 입력으로만 쓴 변수의 상수 값은 그대로 유효하다.
    let kept = body(
        "oracle",
        "APP",
        &["AUDIT_LOG", "JOB_QUEUE"],
        "P",
        &oracle("EXECUTE IMMEDIATE 'DELETE FROM JOB_QUEUE WHERE NAME = :1' USING IN sql_cmd;"),
    );
    assert_eq!(
        edges(&kept, "APP.P"),
        ["Writes APP.AUDIT_LOG", "Writes APP.JOB_QUEUE"]
    );
}

#[test]
fn explicit_cursor_queries_are_read_dependencies() {
    for declaration in [
        "CURSOR c IS SELECT id FROM orders;",
        "CURSOR c(p_id NUMBER) IS SELECT id FROM orders WHERE id = p_id;",
        "CURSOR c RETURN orders%ROWTYPE IS SELECT * FROM orders;",
    ] {
        let sql = format!("PROCEDURE P IS {declaration} BEGIN FOR r IN c LOOP DELETE FROM audit WHERE id = r.id; END LOOP; END;");
        let graph = body("oracle", "APP", &["ORDERS", "AUDIT"], "P", &sql);
        assert_eq!(
            edges(&graph, "APP.P"),
            ["Reads APP.ORDERS", "Writes APP.AUDIT"],
            "{declaration}"
        );
    }
    for declaration in [
        "c CURSOR IS SELECT id FROM orders;",
        "c NO SCROLL CURSOR (p integer) FOR SELECT id FROM orders WHERE id = p;",
    ] {
        let sql = format!("DECLARE {declaration} BEGIN OPEN c; END;");
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                vec![table("orders")],
                vec![procedure("p", "plpgsql", &sql)],
            )
            .graph();
        assert_eq!(edges(&graph, "s.p"), ["Reads s.orders"], "{declaration}");
    }
    // 읽지 못한 커서 질의는 조용히 지나가지 않는다.
    let broken = body(
        "oracle",
        "APP",
        &["ORDERS"],
        "P",
        "PROCEDURE P IS CURSOR c IS SELECT FROM WHERE; BEGIN NULL; END;",
    );
    assert_eq!(state(&broken, "APP.P"), AnalysisState::Partial);
}

#[test]
fn sqlite_trigger_when_condition_is_analyzed() {
    let with_trigger = |condition: &str| {
        let mut owner = table("inp");
        owner["triggers"] = json!([{
            "name": "guard", "timing": "AFTER", "events": ["INSERT"], "enabled": true,
            "body": format!("CREATE TRIGGER guard AFTER INSERT ON inp WHEN {condition} BEGIN INSERT INTO log(id) VALUES(42); END")
        }]);
        Fixture::new("sqlite")
            .schema(
                "main",
                vec![owner, table("log"), table("allow_list")],
                vec![],
            )
            .graph()
    };
    let graph = with_trigger("EXISTS (SELECT 1 FROM allow_list WHERE id = NEW.id)");
    let found = edges(&graph, "main.inp.guard");
    assert!(
        found.contains(&"Reads main.allow_list".to_owned()),
        "{found:?}"
    );
    assert!(found.contains(&"Writes main.log".to_owned()), "{found:?}");
    assert!(graph
        .outgoing(&VertexId::from_raw("main.inp.guard"))
        .iter()
        .any(|edge| edge.kind == EdgeKind::Reads && edge.to.as_str() == "main.inp.id"));

    let broken = with_trigger("NEW.id = = 1");
    assert!(edges(&broken, "main.inp.guard").contains(&"Writes main.log".to_owned()));
    assert_eq!(state(&broken, "main.inp.guard"), AnalysisState::Partial);
}

#[test]
fn mysql_comments_and_escapes_do_not_become_statements() {
    let tables = ["audit", "orders", "customers"];
    for dialect in ["mysql", "mariadb"] {
        let graph = body(dialect, "s", &tables, "p",
            "BEGIN DECLARE v INT DEFAULT 0; # disabled; DELETE FROM audit;\nSELECT id INTO v FROM orders; END");
        assert_eq!(edges(&graph, "s.p"), ["Reads s.orders"], "{dialect}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);

        let graph = body(
            dialect,
            "s",
            &tables,
            "p",
            r"BEGIN INSERT INTO customers(name) VALUES('don\'t; DELETE FROM audit; x'); END",
        );
        assert_eq!(edges(&graph, "s.p"), ["Writes s.customers"], "{dialect}");

        let graph = body(
            dialect,
            "s",
            &tables,
            "p",
            "BEGIN # don't\nDELETE FROM audit; END",
        );
        assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"], "{dialect}");

        // 두 sql_mode에서 문장 경계가 갈린다.
        let graph = body(
            dialect,
            "s",
            &tables,
            "p",
            r"BEGIN INSERT INTO customers(name) VALUES('a\'); DELETE FROM audit; \''); END",
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{dialect}");
    }
    for comment in ["/*!50000 JOIN customers */", "/*M!100100 JOIN customers */"] {
        let graph = Fixture::new("mysql")
            .schema(
                "s",
                vec![
                    table("orders"),
                    table("customers"),
                    view("v", &format!("SELECT id FROM `s`.`orders` {comment}")),
                ],
                vec![],
            )
            .graph();
        assert_eq!(edges(&graph, "s.v"), ["Reads s.orders"]);
        assert_eq!(state(&graph, "s.v"), AnalysisState::Partial, "{comment}");
    }
}

#[test]
fn quoted_and_folded_names_name_different_tables() {
    let two = |name: &str, sql: &str| body("oracle", "APP", &["T", "t"], name, sql);
    assert_eq!(
        edges(&two("P", "BEGIN UPDATE t SET id = 1; END;"), "APP.P"),
        ["Writes APP.T"]
    );
    assert_eq!(
        edges(&two("P", "BEGIN UPDATE \"t\" SET id = 1; END;"), "APP.P"),
        ["Writes APP.t"]
    );
    for (dialect, head) in [
        ("oracle", ""),
        ("db2", "CREATE PROCEDURE APP.P () LANGUAGE SQL "),
    ] {
        let sql = format!("{head}BEGIN UPDATE \"orders\" SET id = 1; END");
        let graph = body(dialect, "APP", &["ORDERS"], "P", &sql);
        assert!(edges(&graph, "APP.P").is_empty(), "{dialect}");
        assert_eq!(state(&graph, "APP.P"), AnalysisState::Partial, "{dialect}");

        let sql = format!("{head}BEGIN INSERT INTO audit(id) WITH recent AS (SELECT id FROM orders) SELECT id FROM RECENT; END");
        let graph = body(dialect, "APP", &["ORDERS", "RECENT", "AUDIT"], "P", &sql);
        assert_eq!(
            edges(&graph, "APP.P"),
            ["Reads APP.ORDERS", "Writes APP.AUDIT"],
            "{dialect}"
        );
    }
    // PostgreSQL은 ASCII만 접는다 — `É`는 인용하지 않아도 그대로다.
    let graph = Fixture::new("postgres")
        .schema(
            "s",
            vec![table("Étudiants"), table("étudiants")],
            vec![procedure("p", "sql", "UPDATE ÉTUDIANTS SET id = 1")],
        )
        .graph();
    assert_eq!(edges(&graph, "s.p"), ["Writes s.Étudiants"]);
}

#[test]
fn sibling_ctes_hide_physical_tables_where_forward_references_work() {
    let sql = "WITH a AS (SELECT id FROM tapped), tapped AS (SELECT id FROM src) SELECT id FROM a";
    let graph = Fixture::new("sqlite")
        .schema(
            "main",
            vec![table("tapped"), table("src"), view("v", sql)],
            vec![],
        )
        .graph();
    assert_eq!(edges(&graph, "main.v"), ["Reads main.src"]);

    let folded = Fixture::new("mysql")
        .context(json!({
            "source_id": "test", "catalog_complete": true, "lower_case_table_names": 1
        }))
        .schema(
            "s",
            vec![
                table("orders"),
                table("recent"),
                view(
                    "v",
                    "WITH Recent AS (SELECT id FROM orders) SELECT id FROM recent",
                ),
            ],
            vec![],
        )
        .graph();
    assert_eq!(edges(&folded, "s.v"), ["Reads s.orders"]);
}

#[test]
fn relations_and_functions_with_one_name_do_not_shadow_each_other() {
    let sql =
        "CREATE PROCEDURE s.p() LANGUAGE sql SET search_path TO s, x AS $$ UPDATE t SET id = 1 $$";
    let graph = Fixture::new("postgres")
        .schema(
            "s",
            vec![],
            vec![function("t", "SELECT 1"), procedure("p", "sql", sql)],
        )
        .schema("x", vec![table("t")], vec![])
        .graph();
    assert_eq!(edges(&graph, "s.p"), ["Writes x.t"]);

    let graph = Fixture::new("postgres")
        .schema(
            "s",
            vec![table("orders")],
            vec![
                function("get_orders", "SELECT 1"),
                procedure(
                    "p",
                    "sql",
                    "INSERT INTO orders(id) SELECT id FROM get_orders(1)",
                ),
            ],
        )
        .graph();
    assert_eq!(
        edges(&graph, "s.p"),
        ["Calls s.get_orders", "Writes s.orders"]
    );

    for from in [
        "dbo.fn_orders()",
        "orders o CROSS APPLY dbo.fn_orders(o.id) f",
    ] {
        let sql = format!("CREATE PROCEDURE dbo.p AS BEGIN SELECT 1 FROM {from} END");
        let graph = Fixture::new("sqlserver")
            .schema(
                "dbo",
                vec![table("orders")],
                vec![
                    function("fn_orders", "RETURN 1"),
                    procedure("p", "sql", &sql),
                ],
            )
            .graph();
        assert!(
            edges(&graph, "dbo.p").contains(&"Calls dbo.fn_orders".to_owned()),
            "{from}: {:?} {:?}",
            edges(&graph, "dbo.p"),
            graph.limitations()
        );
    }
}

#[test]
fn colliding_tsql_variables_are_not_folded_to_a_constant() {
    let sql = "CREATE PROCEDURE dbo.p AS BEGIN DECLARE @s nvarchar(99) = 'UPDATE orders SET id = 1'; DECLARE @S nvarchar(99) = 'UPDATE audit SET id = 1'; EXEC(@s); END";
    let graph = body("sqlserver", "dbo", &["orders", "audit"], "p", sql);
    assert!(
        edges(&graph, "dbo.p").is_empty(),
        "{:?}",
        edges(&graph, "dbo.p")
    );
    assert_eq!(state(&graph, "dbo.p"), AnalysisState::Partial);
}

#[test]
fn postgres_trigger_functions_keep_quoted_names() {
    for (call, target) in [
        ("\"foo bar\"()", "s.foo bar"),
        ("\"foo.bar\"('a')", "s.foo.bar"),
        ("s.\"Foo\"()", "s.Foo"),
    ] {
        let mut owner = table("inp");
        owner["triggers"] = json!([{
            "name": "g", "timing": "AFTER", "events": ["INSERT"], "enabled": true,
            "body": format!("CREATE TRIGGER g AFTER INSERT ON s.inp FOR EACH ROW EXECUTE FUNCTION {call}")
        }]);
        let functions = ["foo bar", "foo.bar", "Foo"].map(|name| function(name, "SELECT 1"));
        let graph = Fixture::new("postgres")
            .schema("s", vec![owner], functions.to_vec())
            .graph();
        let called = graph
            .outgoing(&VertexId::from_raw("s.inp.g"))
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .filter_map(|edge| graph.vertex(&edge.to))
            .map(|vertex| format!("{}.{}", vertex.schema, vertex.name))
            .collect::<Vec<_>>();
        assert_eq!(called, [target], "{call}");
    }
}

#[test]
fn changing_the_search_path_in_a_body_unsettles_later_names() {
    for change in [
        "SET LOCAL search_path = other;",
        "SET search_path TO other;",
        "PERFORM set_config('search_path', 'other', true);",
    ] {
        let sql = format!("BEGIN DELETE FROM orders; {change} DELETE FROM audit; END;");
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                vec![table("audit"), table("orders")],
                vec![procedure("p", "plpgsql", &sql)],
            )
            .graph();
        assert_eq!(edges(&graph, "s.p"), ["Writes s.orders"], "{change}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{change}");
        assert_eq!(candidates(&graph, "s.p"), ["s.audit"], "{change}");
    }
}

#[test]
fn a_temporary_table_hides_only_later_statements() {
    let run = |sql: &str| {
        Fixture::new("postgres")
            .schema(
                "s",
                vec![table("audit"), table("orders")],
                vec![procedure("p", "plpgsql", sql)],
            )
            .graph()
    };
    let graph = run("BEGIN INSERT INTO orders(id) VALUES (1); CREATE TEMP TABLE orders (id integer); DELETE FROM orders; END;");
    assert_eq!(edges(&graph, "s.p"), ["Writes s.orders"]);

    let graph = run("BEGIN CREATE TEMP TABLE orders (id integer); DELETE FROM orders; END;");
    assert!(edges(&graph, "s.p").is_empty());

    let graph =
        run("BEGIN DELETE FROM audit; CREATE TEMP TABLE audit AS SELECT id FROM orders; END;");
    assert_eq!(edges(&graph, "s.p"), ["Reads s.orders", "Writes s.audit"]);

    let graph = run(
        "BEGIN IF true THEN CREATE TEMP TABLE audit (id integer); END IF; DELETE FROM audit; END;",
    );
    assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
}

#[test]
fn ddl_in_a_body_changes_its_table() {
    for (dialect, sql) in [
        ("postgres", "BEGIN DROP TABLE audit; END;"),
        ("postgres", "BEGIN EXECUTE 'DROP TABLE audit'; END;"),
        (
            "postgres",
            "BEGIN ALTER TABLE audit ADD COLUMN x integer; END;",
        ),
        ("mysql", "BEGIN RENAME TABLE audit TO audit_old; END"),
    ] {
        let graph = Fixture::new(dialect)
            .schema(
                "s",
                vec![table("audit")],
                vec![procedure("p", "plpgsql", sql)],
            )
            .graph();
        assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"], "{sql}");
    }
}

#[test]
fn sequences_are_used_not_called() {
    for (dialect, schema, sql) in [
        ("postgres", "s", "INSERT INTO orders(id) VALUES (nextval('s.q'))"),
        ("sqlserver", "s", "CREATE PROCEDURE s.p AS BEGIN INSERT INTO orders(id) VALUES (NEXT VALUE FOR s.q) END"),
        ("oracle", "S", "BEGIN INSERT INTO orders(id) VALUES (q.NEXTVAL); END;"),
        ("db2", "S", "CREATE PROCEDURE S.P () LANGUAGE SQL BEGIN INSERT INTO orders(id) VALUES (NEXT VALUE FOR q); END"),
    ] {
        let upper = schema == "S";
        let name = |text: &str| if upper { text.to_uppercase() } else { text.to_owned() };
        let graph = Fixture::new(dialect)
            .schema(
                schema,
                vec![table(&name("orders")), sequence(&name("q"))],
                vec![procedure(&name("p"), "sql", sql)],
            )
            .graph();
        assert_eq!(
            edges(&graph, &format!("{schema}.{}", name("p"))),
            [
                format!("UsesSequence {schema}.{}", name("q")),
                format!("Writes {schema}.{}", name("orders"))
            ],
            "{dialect}"
        );
    }
    let missing = Fixture::new("postgres")
        .schema(
            "s",
            vec![table("orders")],
            vec![procedure(
                "p",
                "sql",
                "INSERT INTO orders(id) VALUES (nextval('s.gone'))",
            )],
        )
        .graph();
    assert_eq!(edges(&missing, "s.p"), ["Writes s.orders"]);
    assert_eq!(state(&missing, "s.p"), AnalysisState::Partial);
}

#[test]
fn oracle_and_standard_sequence_defaults_link_to_the_sequence() {
    for (dialect, default) in [
        ("oracle", "\"APP\".\"Q\".\"NEXTVAL\""),
        ("db2", "NEXT VALUE FOR APP.Q"),
        ("sqlserver", "(NEXT VALUE FOR [APP].[Q])"),
    ] {
        let mut orders = table("ORDERS");
        orders["columns"][0]["default"] = json!(default);
        let graph = Fixture::new(dialect)
            .schema("APP", vec![orders, sequence("Q")], vec![])
            .graph();
        assert_eq!(
            edges(&graph, "APP.ORDERS.id"),
            ["UsesSequence APP.Q"],
            "{dialect}"
        );
    }
}
