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

/// `from`이 읽는 컬럼.
fn column_reads(graph: &Graph, from: &str) -> Vec<String> {
    let mut found: Vec<String> = graph
        .outgoing(&VertexId::from_raw(from))
        .iter()
        .filter(|edge| {
            edge.kind == EdgeKind::Reads
                && graph
                    .vertex(&edge.to)
                    .is_some_and(|vertex| vertex.kind == schemagraph_core::VertexKind::Column)
        })
        .map(|edge| edge.to.to_string())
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
    assert_eq!(
        column_reads(&graph, "main.inp.guard"),
        ["main.allow_list.id", "main.inp.id"]
    );
    assert_eq!(state(&graph, "main.inp.guard"), AnalysisState::Complete);

    // 조인·별칭·OLD를 섞어도 각 하위 질의의 컬럼이 제 테이블에 붙는다.
    let graph = with_trigger(
        "NEW.name <> 'x' AND NOT EXISTS (SELECT 1 FROM allow_list a JOIN log l ON l.id = a.id WHERE a.name = NEW.name)",
    );
    assert_eq!(
        column_reads(&graph, "main.inp.guard"),
        [
            "main.allow_list.id",
            "main.allow_list.name",
            "main.inp.name",
            "main.log.id"
        ]
    );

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

/// 방향 단어 앞의 주석은 인자의 일부가 아니다. 입력 전용 인자는 값을 유지한다.
#[test]
fn comments_before_a_binding_mode_do_not_hide_the_output() {
    let run = |binding: &str| {
        body(
            "oracle",
            "APP",
            &["AUDIT_LOG"],
            "P",
            &format!("PROCEDURE P IS sql_cmd VARCHAR2(99) := 'UPDATE audit_log SET id = 1'; BEGIN EXECUTE IMMEDIATE 'BEGIN q(:1,:2); END;' USING IN 1, {binding} sql_cmd; EXECUTE IMMEDIATE sql_cmd; END;"),
        )
    };
    for binding in [
        "/* result */ OUT",
        "-- result\n OUT",
        "/* a */ /* b */ IN /* c */ OUT",
        "/* , IN */ IN OUT",
    ] {
        let graph = run(binding);
        assert!(edges(&graph, "APP.P").is_empty(), "{binding}");
        assert_eq!(state(&graph, "APP.P"), AnalysisState::Partial, "{binding}");
    }
    for binding in ["/* input */ IN", "/* input */", ""] {
        assert_eq!(
            edges(&run(binding), "APP.P"),
            ["Writes APP.AUDIT_LOG"],
            "{binding}"
        );
    }
}

/// 매개변수의 값은 모른다. 대소문자만 다른 지역 변수의 상수로 접으면 실행되지 않는 문장이 간선이 된다.
#[test]
fn a_tsql_parameter_is_not_folded_to_a_local_with_another_spelling() {
    for header in [
        "CREATE PROCEDURE dbo.p @S nvarchar(99) AS",
        "CREATE PROCEDURE dbo.p (@S nvarchar(99)) AS",
        "CREATE PROC [dbo].[p x] @a int, @S nvarchar(99) = N'x' OUTPUT AS",
        "CREATE OR ALTER PROCEDURE dbo.p @a AS int, @S AS nvarchar(99) WITH RECOMPILE AS",
    ] {
        let sql = format!(
            "{header} BEGIN DECLARE @s nvarchar(99) = N'UPDATE audit SET id = 1'; EXEC(@S); END"
        );
        let graph = Fixture::new("sqlserver")
            .schema(
                "dbo",
                vec![table("audit")],
                vec![procedure("p", "sql", &sql)],
            )
            .context(json!({"source_id": "t", "catalog_complete": true, "collation": "Latin1_General_100_CS_AS"}))
            .graph();
        assert!(edges(&graph, "dbo.p").is_empty(), "{header}");
        assert_eq!(state(&graph, "dbo.p"), AnalysisState::Partial, "{header}");
    }
    // 철자가 겹치지 않는 지역 변수는 그대로 접는다.
    let sql = "CREATE PROCEDURE dbo.p @other int AS BEGIN DECLARE @s nvarchar(99) = N'UPDATE audit SET id = 1'; EXEC(@s); END";
    let graph = body("sqlserver", "dbo", &["audit"], "p", sql);
    assert_eq!(edges(&graph, "dbo.p"), ["Writes dbo.audit"]);
    // `@sé`는 `@s`가 아니다.
    let sql = "CREATE PROCEDURE dbo.p @s nvarchar(99) AS BEGIN DECLARE @sé nvarchar(99) = N'UPDATE audit SET id = 1'; EXEC(@s); END";
    let graph = body("sqlserver", "dbo", &["audit"], "p", sql);
    assert!(edges(&graph, "dbo.p").is_empty());
}

#[test]
fn quoted_and_non_ascii_cursor_names_keep_their_query() {
    for (name, query) in [
        ("\"Order Cursor\"", "IS SELECT id FROM orders"),
        (
            "\"a\"\"b\"",
            "(p_id NUMBER) IS SELECT id FROM orders WHERE id = p_id",
        ),
        ("주문", "IS SELECT id FROM orders"),
        ("\"IS\"", "RETURN orders%ROWTYPE IS SELECT * FROM orders"),
    ] {
        let sql =
            format!("PROCEDURE P IS CURSOR {name} {query}; BEGIN OPEN {name}; CLOSE {name}; END;");
        let graph = body("oracle", "APP", &["ORDERS"], "P", &sql);
        assert_eq!(edges(&graph, "APP.P"), ["Reads APP.ORDERS"], "{name}");
    }
    let sql = "DECLARE \"my cur\" CURSOR FOR SELECT id FROM orders; BEGIN NULL; END;";
    let graph = Fixture::new("postgres")
        .schema(
            "s",
            vec![table("orders")],
            vec![procedure("p", "plpgsql", sql)],
        )
        .graph();
    assert_eq!(edges(&graph, "s.p"), ["Reads s.orders"]);
    // 이름이나 질의를 읽지 못한 선언은 미추출로 센다.
    for declaration in [
        "CURSOR \"open IS SELECT id FROM orders;",
        "CURSOR ? IS SELECT id FROM orders;",
        "CURSOR c AS SELECT id FROM orders;",
    ] {
        let sql = format!("PROCEDURE P IS {declaration} BEGIN NULL; END;");
        let graph = body("oracle", "APP", &["ORDERS"], "P", &sql);
        assert_eq!(
            state(&graph, "APP.P"),
            AnalysisState::Partial,
            "{declaration}"
        );
    }
}

/// 접은 이름 `ORDERS`는 인용으로 만든 소문자 객체 `"orders"`가 아니다. 서버는 이 문장을 실행하지 못한다.
#[test]
fn oracle_and_db2_names_match_the_catalog_spelling_exactly() {
    for dialect in ["oracle", "db2"] {
        for name in ["\"ORDERS\"", "orders", "APP.orders", "app.\"ORDERS\""] {
            let mut owner = table("INP");
            owner["triggers"] = json!([{
                "name": "T", "timing": "AFTER", "events": ["INSERT"], "enabled": true,
                "body": format!("CREATE TRIGGER T AFTER INSERT ON INP FOR EACH ROW BEGIN DELETE FROM {name}; END")
            }]);
            let sql = format!("CREATE PROCEDURE P () LANGUAGE SQL BEGIN DELETE FROM {name}; END");
            let routine = if dialect == "oracle" {
                format!("PROCEDURE P IS BEGIN DELETE FROM {name}; END;")
            } else {
                sql
            };
            let graph = Fixture::new(dialect)
                .schema(
                    "APP",
                    vec![table("orders"), owner],
                    vec![procedure("P", "sql", &routine)],
                )
                .graph();
            for owner in ["APP.P", "APP.INP.T"] {
                assert!(
                    !edges(&graph, owner)
                        .iter()
                        .any(|edge| edge.starts_with("Writes")),
                    "{dialect} {owner} {name}: {:?}",
                    edges(&graph, owner)
                );
                assert_eq!(
                    state(&graph, owner),
                    AnalysisState::Partial,
                    "{dialect} {owner} {name}"
                );
            }
        }
        // 인용한 소문자 이름은 그 객체다.
        let graph = body(
            dialect,
            "APP",
            &["orders"],
            "P",
            "CREATE PROCEDURE P () LANGUAGE SQL BEGIN DELETE FROM \"orders\"; END",
        );
        assert_eq!(edges(&graph, "APP.P"), ["Writes APP.orders"], "{dialect}");
    }
}

/// 미인용 `:NEW.id`는 컬럼 `ID`를, 인용한 `:NEW."id"`는 컬럼 `id`를 읽는다.
#[test]
fn oracle_row_references_fold_like_other_names() {
    let mut owner = object("INP", "table", &["ID", "id"]);
    owner["triggers"] = json!([{
        "name": "T", "timing": "AFTER", "events": ["INSERT"], "enabled": true,
        "body": "BEGIN INSERT INTO log(id) VALUES (:NEW.id); END;"
    }]);
    let graph = Fixture::new("oracle")
        .schema("APP", vec![owner, object("LOG", "table", &["ID"])], vec![])
        .graph();
    assert_eq!(column_reads(&graph, "APP.INP.T"), ["APP.INP.ID"]);
}

/// 임시 테이블은 만든 뒤에야 같은 이름의 실제 테이블을 가린다. 만드는 문장의 원천은 실제 테이블이다.
#[test]
fn a_temporary_table_reads_the_table_it_is_named_after() {
    for sql in [
        "BEGIN CREATE TEMP TABLE t AS SELECT * FROM t; END;",
        "BEGIN CREATE TEMP TABLE t AS SELECT * FROM t; DELETE FROM t; END;",
        "BEGIN CREATE TEMP TABLE t AS SELECT * FROM s.t; END;",
        "BEGIN CREATE TEMP TABLE t AS WITH x AS (SELECT * FROM t) SELECT * FROM x; END;",
    ] {
        let graph = Fixture::new("postgres")
            .schema("s", vec![table("t")], vec![procedure("p", "plpgsql", sql)])
            .graph();
        assert_eq!(edges(&graph, "s.p"), ["Reads s.t"], "{sql}");
        assert_eq!(column_reads(&graph, "s.p"), ["s.t.id", "s.t.name"], "{sql}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{sql}");
    }
}

/// 사용자 스키마로 한정한 이름은 내장 함수가 아니다.
#[test]
fn a_schema_qualified_call_is_not_a_builtin() {
    let overload = |signature: &str| {
        let mut routine = function("generate_series", "SELECT 1");
        routine["signature"] = json!(signature);
        routine
    };
    let run = |sql: &str, routines: Vec<Value>| {
        let mut routines = routines;
        routines.push(procedure("p", "plpgsql", sql));
        Fixture::new("postgres")
            .schema("s", vec![table("t")], routines)
            .graph()
    };
    for sql in [
        "BEGIN PERFORM * FROM s.generate_series(1); END;",
        "BEGIN PERFORM s.generate_series(1); END;",
        "BEGIN DELETE FROM t WHERE id = s.generate_series(1); END;",
    ] {
        let graph = run(sql, vec![overload("integer")]);
        assert!(
            edges(&graph, "s.p").contains(&"Calls s.generate_series(integer)".to_owned()),
            "{sql}: {:?}",
            edges(&graph, "s.p")
        );
        let graph = run(sql, vec![overload("integer"), overload("bigint")]);
        assert_eq!(
            candidates(&graph, "s.p"),
            ["s.generate_series(bigint)", "s.generate_series(integer)"],
            "{sql}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{sql}");
    }
    for sql in [
        "BEGIN PERFORM * FROM generate_series(1, 2); END;",
        "BEGIN PERFORM * FROM pg_catalog.generate_series(1, 2); END;",
    ] {
        let graph = run(sql, vec![overload("integer")]);
        assert!(edges(&graph, "s.p").is_empty(), "{sql}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{sql}");
    }
    // 뷰도 같은 규칙이다.
    let graph = Fixture::new("postgres")
        .schema(
            "s",
            vec![view("v", "SELECT g.id FROM s.generate_series(1) AS g(id)")],
            vec![overload("integer")],
        )
        .graph();
    assert_eq!(edges(&graph, "s.v"), ["Calls s.generate_series(integer)"]);
}

/// `NEXT VALUE FOR`를 읽으려고 바꿔 쓴 호출과 사용자가 적은 호출은 이름이 같아도 구분된다.
#[test]
fn a_user_function_is_never_taken_for_the_rewritten_sequence_call() {
    for name in ["sg_next_val", "sg_next_va"] {
        for argument in ["'z'", "'\u{1}z'"] {
            let mut routine = function(name, "SELECT 1");
            routine["signature"] = json!("text");
            let graph = Fixture::new("postgres")
                .schema(
                    "s",
                    vec![
                        sequence("z"),
                        view("v", &format!("SELECT {name}({argument}) AS id")),
                    ],
                    vec![
                        routine,
                        procedure("p", "sql", &format!("SELECT {name}({argument})")),
                    ],
                )
                .graph();
            for owner in ["s.v", "s.p"] {
                assert_eq!(
                    edges(&graph, owner),
                    [format!("Calls s.{name}(text)")],
                    "{owner}"
                );
            }
        }
    }
}

/// 블록 레이블이나 routine 이름으로 한정한 출력 대상도 그 변수를 바꾼다.
#[test]
fn qualified_output_targets_forget_their_constant_value() {
    let run = |dialect: &str, schema: &str, names: [&str; 2], sql: &str| {
        Fixture::new(dialect)
            .schema(
                schema,
                names.iter().map(|name| table(name)).collect(),
                vec![procedure(
                    "p",
                    if dialect == "postgres" {
                        "plpgsql"
                    } else {
                        "plsql"
                    },
                    sql,
                )],
            )
            .graph()
    };
    let postgres = |write: &str| {
        format!("<<blk>> DECLARE sql_cmd text := 'UPDATE audit SET id=1'; other text; BEGIN {write} EXECUTE sql_cmd; END;")
    };
    for write in [
        "EXECUTE 'SELECT ''DELETE FROM actual''' INTO blk.sql_cmd;",
        "EXECUTE 'SELECT ''DELETE FROM actual''' INTO STRICT blk . sql_cmd;",
        "EXECUTE 'SELECT 1, ''DELETE FROM actual''' INTO other, \"blk\".\"sql_cmd\";",
        "SELECT 'DELETE FROM actual' INTO blk.sql_cmd;",
        "UPDATE actual SET id = 2 RETURNING 'DELETE FROM actual' INTO blk.sql_cmd;",
        "blk.sql_cmd := 'DELETE FROM ' || other;",
        "sql_cmd = 'DELETE FROM ' || other;",
        "CALL q(blk.sql_cmd);",
    ] {
        let graph = run("postgres", "s", ["audit", "actual"], &postgres(write));
        let found = edges(&graph, "s.p");
        assert!(
            !found.contains(&"Writes s.audit".to_owned()),
            "{write}: {found:?}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{write}");
    }
    // 다른 변수를 바꾸는 대상은 상수 값을 버리지 않는다.
    let graph = run(
        "postgres",
        "s",
        ["audit", "actual"],
        &postgres("SELECT 'x' INTO blk.other;"),
    );
    assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"]);

    for target in ["P.sql_cmd", "\"P\".sql_cmd", "sql_cmd"] {
        let sql = format!("PROCEDURE P IS sql_cmd VARCHAR2(99) := 'UPDATE AUDIT SET ID=1'; BEGIN EXECUTE IMMEDIATE 'SELECT ''DELETE FROM ACTUAL'' FROM DUAL' INTO {target}; EXECUTE IMMEDIATE sql_cmd; END;");
        let graph = run("oracle", "APP", ["AUDIT", "ACTUAL"], &sql);
        assert!(
            !edges(&graph, "APP.p").contains(&"Writes APP.AUDIT".to_owned()),
            "{target}"
        );
        assert_eq!(state(&graph, "APP.p"), AnalysisState::Partial, "{target}");
    }
}

/// `DECLARE` 하나로 선언한 변수도 저마다 철자와 초기값을 갖는다.
#[test]
fn every_tsql_declarator_registers_its_variable() {
    let run = |sql: &str| {
        body(
            "sqlserver",
            "dbo",
            &["actual", "audit"],
            "p",
            &format!("CREATE PROCEDURE dbo.p AS BEGIN {sql} END"),
        )
    };
    for declarations in [
        "DECLARE @a int, @S nvarchar(99)=N'UPDATE actual SET id=1'; DECLARE @s nvarchar(99)=N'UPDATE audit SET id=1';",
        "DECLARE @a decimal(10,2) = 1, @S nvarchar(99)=N'UPDATE actual SET id=1'\nDECLARE @s nvarchar(99)=N'UPDATE audit SET id=1'",
        "DECLARE @S nvarchar(99)=N'UPDATE actual SET id=1', @s nvarchar(99)=N'UPDATE audit SET id=1';",
    ] {
        let graph = run(&format!("{declarations} EXEC(@S);"));
        assert!(
            edges(&graph, "dbo.p").is_empty(),
            "{declarations}: {:?}",
            edges(&graph, "dbo.p")
        );
        assert_eq!(state(&graph, "dbo.p"), AnalysisState::Partial, "{declarations}");
    }
    // 겹치지 않는 두 번째 변수의 초기값은 그대로 접는다. 문자열 안의 쉼표는 구분자가 아니다.
    let graph = run("DECLARE @a nvarchar(9)=N'a,b', @q nvarchar(99)=N'UPDATE actual SET id=1, name=2'; EXEC(@q);");
    assert_eq!(edges(&graph, "dbo.p"), ["Writes dbo.actual"]);
    assert_eq!(state(&graph, "dbo.p"), AnalysisState::Complete);
}

fn generate_series(signature: &str) -> Value {
    let mut routine = function("generate_series", "SELECT 1");
    routine["signature"] = json!(signature);
    routine
}

/// 내장 함수와 이름만 같은 사용자 함수의 호출을 내장 호출로 넘기지 않는다.
#[test]
fn a_reachable_user_function_is_not_dismissed_as_a_builtin() {
    // `sys`는 PostgreSQL의 시스템 스키마가 아니다.
    for sql in [
        "BEGIN PERFORM * FROM sys.generate_series(1); END;",
        "BEGIN PERFORM sys.generate_series(1); END;",
    ] {
        let graph = Fixture::new("postgres")
            .schema("s", vec![], vec![procedure("p", "plpgsql", sql)])
            .schema("sys", vec![], vec![generate_series("integer")])
            .graph();
        assert_eq!(
            edges(&graph, "s.p"),
            ["Calls sys.generate_series(integer)"],
            "{sql}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{sql}");
    }

    let run = |path: &str, call: &str, routines: Vec<Value>| {
        let mut routines = routines;
        let head = if path.is_empty() {
            String::new()
        } else {
            format!(" SET search_path TO {path}")
        };
        routines.push(procedure(
            "p",
            "plpgsql",
            &format!("CREATE PROCEDURE s.p() LANGUAGE plpgsql{head} AS $$ BEGIN {call}; END; $$"),
        ));
        Fixture::new("postgres")
            .schema("s", vec![], routines)
            .graph()
    };
    for path in ["s, pg_catalog", "s", ""] {
        for call in [
            "PERFORM * FROM generate_series(1)",
            "PERFORM generate_series(1)",
        ] {
            let graph = run(path, call, vec![generate_series("integer")]);
            assert_eq!(
                edges(&graph, "s.p"),
                ["Calls s.generate_series(integer)"],
                "{path} {call}"
            );
            assert_eq!(
                state(&graph, "s.p"),
                AnalysisState::Complete,
                "{path} {call}"
            );
        }
        // 인자 수가 같은 사용자 오버로드가 여럿이거나 내장 함수도 받을 수 있으면 후보로 남긴다.
        for (call, signatures) in [
            ("PERFORM generate_series(1)", ["integer", "bigint"]),
            (
                "PERFORM generate_series(1, 2)",
                ["integer, integer", "text, text"],
            ),
        ] {
            let routines = signatures
                .iter()
                .map(|text| generate_series(text))
                .collect();
            let graph = run(path, call, routines);
            assert!(edges(&graph, "s.p").is_empty(), "{path} {call}");
            assert_eq!(
                state(&graph, "s.p"),
                AnalysisState::Partial,
                "{path} {call}"
            );
            assert_eq!(candidates(&graph, "s.p").len(), 2, "{path} {call}");
        }
        // 인자를 받을 수 없는 사용자 함수는 부르지 않는다.
        let graph = run(
            path,
            "PERFORM generate_series(1, 2)",
            vec![generate_series("integer")],
        );
        assert!(edges(&graph, "s.p").is_empty(), "{path}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{path}");
    }
    // PostgreSQL에 없는 내장 이름은 사용자 함수다.
    let mut nvl = function("nvl", "SELECT 1");
    nvl["signature"] = json!("text, text");
    let graph = run("s", "PERFORM nvl('a', 'b')", vec![nvl]);
    assert_eq!(edges(&graph, "s.p"), ["Calls s.nvl(text, text)"]);
    // 몸체가 경로를 바꾼 뒤에는 어느 스키마의 함수인지 모른다. 사용자 함수가 없는 이름은 그대로 내장이다.
    let after = "SET search_path TO x; PERFORM generate_series(1)";
    let graph = run("s", after, vec![generate_series("integer")]);
    assert_eq!(candidates(&graph, "s.p"), ["s.generate_series(integer)"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    let builtin = "SET search_path TO x; PERFORM generate_series(1, 2)";
    let graph = run("s", builtin, vec![]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
    // 내장 함수가 받지 못하는 인자 수면 문서에 없는 함수를 부르는 것이다.
    let graph = run("s", after, vec![]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    assert!(candidates(&graph, "s.p").is_empty());
}

/// 인용한 소문자 `"nextval"`은 언제나 컬럼이고, 의사 열 철자도 별칭의 관계에 그 컬럼이 있으면 컬럼이다.
#[test]
fn a_column_named_like_a_sequence_attribute_is_a_column() {
    for dialect in ["oracle", "db2"] {
        let run = |column: &str, sql: &str| {
            let mut v = object("V", "view", &["ID"]);
            v["body"] = json!(sql);
            let write =
                format!("CREATE PROCEDURE P () LANGUAGE SQL BEGIN INSERT INTO LOG(ID) {sql}; END");
            Fixture::new(dialect)
                .schema(
                    "APP",
                    vec![
                        object("T", "table", &[column]),
                        object("LOG", "table", &["ID"]),
                        sequence("Q"),
                        v,
                    ],
                    vec![procedure("P", "sql", &write)],
                )
                .graph()
        };
        for (column, sql) in [
            ("nextval", "SELECT q.\"nextval\" AS ID FROM APP.T q"),
            ("NEXTVAL", "SELECT q.NEXTVAL AS ID FROM APP.T q"),
            ("CURRVAL", "SELECT q.\"CURRVAL\" AS ID FROM APP.T q"),
        ] {
            let graph = run(column, sql);
            let read = format!("APP.T.{column}");
            assert_eq!(edges(&graph, "APP.V"), ["Reads APP.T"], "{dialect} {sql}");
            assert_eq!(
                column_reads(&graph, "APP.V"),
                std::slice::from_ref(&read),
                "{dialect} {sql}"
            );
            assert!(
                graph
                    .outgoing(&VertexId::from_raw("APP.V.ID"))
                    .iter()
                    .any(|edge| edge.to.as_str() == read),
                "{dialect} {sql}: no lineage"
            );
            assert_eq!(
                state(&graph, "APP.V"),
                AnalysisState::Complete,
                "{dialect} {sql}"
            );
            assert!(
                !edges(&graph, "APP.P").contains(&"UsesSequence APP.Q".to_owned()),
                "{dialect} {sql}: {:?}",
                edges(&graph, "APP.P")
            );
            assert!(
                column_reads(&graph, "APP.P").contains(&read),
                "{dialect} {sql}"
            );
        }
        // 실제 의사 열은 한정 방식과 인용 철자에 관계없이 시퀀스 사용이다.
        for sql in [
            "SELECT Q.NEXTVAL AS ID FROM APP.T",
            "SELECT app.q.nextval AS ID FROM APP.T q",
            "SELECT \"APP\".\"Q\".\"NEXTVAL\" AS ID FROM APP.T",
            "SELECT q.NEXTVAL AS ID FROM APP.T q",
        ] {
            let graph = run("ID", sql);
            for owner in ["APP.V", "APP.P"] {
                assert!(
                    edges(&graph, owner).contains(&"UsesSequence APP.Q".to_owned()),
                    "{dialect} {owner} {sql}: {:?}",
                    edges(&graph, owner)
                );
            }
        }
    }
}

/// `cursor` 같은 단어가 테이블이나 컬럼 이름이면 몸체를 절차형으로 돌리지 않는다.
#[test]
fn a_table_named_cursor_is_not_a_cursor_declaration() {
    let trigger = |dialect: &str, sql: &str| {
        let mut owner = object("inp", "table", &["id"]);
        owner["triggers"] = json!([{
            "name": "t", "timing": "AFTER", "events": ["INSERT"], "enabled": true, "body": sql
        }]);
        Fixture::new(dialect)
            .schema(
                "main",
                ["cursor", "execute", "declare"]
                    .iter()
                    .map(|name| object(name, "table", &["id", "cursor"]))
                    .chain([owner])
                    .collect(),
                vec![],
            )
            .graph()
    };
    for (sql, target) in [
        ("INSERT INTO cursor(id) VALUES (NEW.id);", "cursor"),
        ("UPDATE cursor SET cursor = NEW.id;", "cursor"),
        ("INSERT INTO execute(id) VALUES (NEW.id);", "execute"),
        ("DELETE FROM declare WHERE cursor = NEW.id;", "declare"),
    ] {
        let sql = format!("CREATE TRIGGER t AFTER INSERT ON inp BEGIN {sql} END");
        let graph = trigger("sqlite", &sql);
        assert!(
            edges(&graph, "main.inp.t").contains(&format!("Writes main.{target}")),
            "{sql}: {:?}",
            edges(&graph, "main.inp.t")
        );
        assert_eq!(
            state(&graph, "main.inp.t"),
            AnalysisState::Complete,
            "{sql}"
        );
    }
    let graph = body(
        "postgres",
        "s",
        &["cursor", "t"],
        "p",
        "INSERT INTO cursor(id) SELECT id FROM t",
    );
    assert_eq!(edges(&graph, "s.p"), ["Reads s.t", "Writes s.cursor"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
}

/// FROM의 이름은 같은 이름의 시퀀스가 있어도 테이블이다.
#[test]
fn a_relation_position_prefers_the_table_over_a_sequence() {
    let run = |objects: Vec<Value>, sql: &str| {
        let mut v = object("V", "view", &["ID"]);
        v["body"] = json!(sql);
        let mut objects = objects;
        objects.push(v);
        Fixture::new("db2").schema("S", objects, vec![]).graph()
    };
    for kind in ["table", "view", "materialized-view"] {
        for reversed in [false, true] {
            let mut objects = vec![object("Q", kind, &["ID"]), sequence("Q")];
            if reversed {
                objects.reverse();
            }
            let graph = run(objects, "SELECT ID FROM S.Q");
            assert_eq!(edges(&graph, "S.V"), ["Reads S.Q"], "{kind}");
            assert_eq!(column_reads(&graph, "S.V"), ["S.Q.ID"], "{kind}");
            assert_eq!(state(&graph, "S.V"), AnalysisState::Complete, "{kind}");
        }
    }
    // 시퀀스만 있으면 예전처럼 그 시퀀스를 읽는다.
    let graph = run(vec![sequence("Q")], "SELECT * FROM S.Q");
    assert_eq!(edges(&graph, "S.V"), ["Reads S.Q"]);
}

/// 한 스키마 `s`에 audit·actual 테이블과 PL/pgSQL 몸체 `p`를 둔다.
fn plpgsql(sql: &str) -> Graph {
    Fixture::new("postgres")
        .schema(
            "s",
            vec![table("audit"), table("actual")],
            vec![procedure("p", "plpgsql", sql)],
        )
        .graph()
}

/// PL/pgSQL은 인용하지 않은 이름만 접으므로 `sql_cmd`와 `"SQL_CMD"`는 다른 변수다.
#[test]
fn quoted_variables_keep_their_exact_spelling() {
    let run = |body: &str| {
        plpgsql(&format!(
            "DECLARE sql_cmd text := 'UPDATE audit SET id=1'; \"SQL_CMD\" text; BEGIN {body} END;"
        ))
    };
    for (body, expected) in [
        (
            "\"SQL_CMD\" := 'DELETE FROM actual'; EXECUTE sql_cmd;",
            "Writes s.audit",
        ),
        (
            "\"SQL_CMD\" := 'DELETE FROM actual'; EXECUTE \"sql_cmd\";",
            "Writes s.audit",
        ),
        (
            "\"SQL_CMD\" := 'DELETE FROM actual'; EXECUTE \"SQL_CMD\";",
            "Writes s.actual",
        ),
        (
            "\"sql_cmd\" := 'DELETE FROM actual'; EXECUTE SQL_CMD;",
            "Writes s.actual",
        ),
        (
            "U&\"sql\\005fcmd\" := 'DELETE FROM actual'; EXECUTE sql_cmd;",
            "Writes s.actual",
        ),
        (
            "U&\"SQL!005fCMD\" UESCAPE '!' := 'DELETE FROM actual'; EXECUTE sql_cmd;",
            "Writes s.audit",
        ),
        (
            "sql_cmd := 'DELETE FROM actual'; EXECUTE U&\"sql\\005fcmd\";",
            "Writes s.actual",
        ),
        (
            "SELECT 'x' INTO \"SQL_CMD\"; EXECUTE sql_cmd;",
            "Writes s.audit",
        ),
        ("CALL q(\"SQL_CMD\"); EXECUTE sql_cmd;", "Writes s.audit"),
    ] {
        let graph = run(body);
        let found = edges(&graph, "s.p");
        assert!(found.contains(&expected.to_owned()), "{body}: {found:?}");
        assert_eq!(
            found
                .iter()
                .filter(|edge| edge.starts_with("Writes"))
                .count(),
            1,
            "{body}: {found:?}"
        );
    }
    // 어느 이름인지 읽지 못하거나 값을 모르는 변수는 상수로 접지 않는다.
    for body in [
        "\"SQL_CMD\" := 'x'; SELECT 'x' INTO \"SQL_CMD\"; EXECUTE \"SQL_CMD\";",
        "SELECT 'x' INTO \"sql_cmd\"; EXECUTE sql_cmd;",
        "U&\"sql\\00zzcmd\" := 'DELETE FROM actual'; EXECUTE sql_cmd;",
        "blk.U&\"sql\\005fcmd\" := 'DELETE FROM actual'; EXECUTE sql_cmd;",
    ] {
        let graph = run(body);
        assert!(edges(&graph, "s.p").is_empty(), "{body}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{body}");
    }
    // Oracle은 대문자로 접는다.
    for (name, expected) in [
        ("\"sql_cmd\"", "Writes APP.AUDIT"),
        ("\"SQL_CMD\"", "Writes APP.ACTUAL"),
    ] {
        let sql = format!("PROCEDURE P IS sql_cmd VARCHAR2(99) := 'UPDATE AUDIT SET ID=1'; \"sql_cmd\" VARCHAR2(99); BEGIN {name} := 'DELETE FROM ACTUAL'; EXECUTE IMMEDIATE sql_cmd; END;");
        let graph = Fixture::new("oracle")
            .schema(
                "APP",
                vec![table("AUDIT"), table("ACTUAL")],
                vec![procedure("P", "plsql", &sql)],
            )
            .graph();
        assert_eq!(edges(&graph, "APP.P"), [expected], "{name}");
    }
}

/// 이름으로 넘긴 출력 인자가 바꾸는 것은 오른쪽의 실제 변수다.
#[test]
fn named_output_arguments_forget_the_actual_variable() {
    for call in [
        "CALL s.mutate(output_arg => blk.sql_cmd);",
        "CALL s.mutate(output_arg => sql_cmd);",
        "CALL s.mutate(1, output_arg /* 결과 */ => /* 변수 */ \"sql_cmd\");",
        "CALL s.mutate(output_arg := sql_cmd);",
        "CALL s.mutate(output_arg => (sql_cmd));",
        "CALL s.mutate((( /* 변수 */ blk.sql_cmd )));",
        "CALL s.mutate(U&\"sql\\005fcmd\");",
        "CALL s.mutate(output_arg => blk.U&\"sql\\005fcmd\");",
        "CALL s.mutate((U&\"sql!005fcmd\" UESCAPE '!'));",
        "CALL s.mutate(U&\"sql\\zzzzcmd\");",
        "CALL s.mutate(output_arg => U&\"sql!005fcmd\" UESCAPE E'!');",
        "CALL s.mutate(output_arg => blk.U&\"sql!005fcmd\" UESCAPE $a$!$a$);",
        "SELECT 'DELETE FROM actual' INTO U&\"sql!005fcmd\" UESCAPE E'!';",
        "CALL s.mutate(U&\"sql!005fcmd\" UESCAPE '!!');",
        "CALL s.mutate(U&\"sql!005fcmd\" UESCAPE ''\n'!');",
        "CALL s.mutate(elsewhere);",
        "SELECT 'x' INTO elsewhere.part;",
        "CALL s.mutate((rec).field);",
        "SELECT 'DELETE FROM actual' INTO blk.U&\"sql\\005fcmd\";",
        "EXECUTE 'SELECT 1' INTO U&\"sql\\005fcmd\";",
    ] {
        let graph = plpgsql(&format!(
            "<<blk>> DECLARE sql_cmd text := 'UPDATE audit SET id=1'; BEGIN {call} EXECUTE sql_cmd; END;"
        ));
        let found = edges(&graph, "s.p");
        assert!(
            !found.contains(&"Writes s.audit".to_owned()),
            "{call}: {found:?}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{call}");
    }
    // 왼쪽은 부르는 routine의 매개변수 이름이다.
    let graph = plpgsql("DECLARE sql_cmd text := 'UPDATE audit SET id=1'; other text; BEGIN CALL s.mutate(sql_cmd => other); EXECUTE sql_cmd; END;");
    assert!(edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()));

    // 값을 돌려받을 수 없는 인자와 다른 변수는 상수를 버리지 않는다.
    for call in [
        "CALL s.log('x', 1, -2, E'y', lower(other));",
        "CALL s.mutate((other));",
        "CALL s.mutate(U&\"oth\\0065r\");",
    ] {
        let graph = plpgsql(&format!("DECLARE sql_cmd text := 'UPDATE audit SET id=1'; other text; BEGIN {call} EXECUTE sql_cmd; END;"));
        assert!(
            edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()),
            "{call}"
        );
    }

    let sql = "PROCEDURE P IS sql_cmd VARCHAR2(99) := 'UPDATE AUDIT SET ID=1'; BEGIN MUTATE(output_arg => P.sql_cmd); EXECUTE IMMEDIATE sql_cmd; END;";
    let graph = Fixture::new("oracle")
        .schema(
            "APP",
            vec![table("AUDIT")],
            vec![procedure("P", "plsql", sql)],
        )
        .graph();
    assert!(!edges(&graph, "APP.P").contains(&"Writes APP.AUDIT".to_owned()));
    assert_eq!(state(&graph, "APP.P"), AnalysisState::Partial);

    let sql = "CREATE PROCEDURE dbo.p AS BEGIN DECLARE @s nvarchar(99) = N'UPDATE audit SET id=1'; EXEC dbo.mutate @out = @s OUTPUT; EXEC(@s); END";
    let graph = body("sqlserver", "dbo", &["audit"], "p", sql);
    assert!(!edges(&graph, "dbo.p").contains(&"Writes dbo.audit".to_owned()));
}

/// PL/pgSQL `ALIAS FOR`의 두 이름은 한 변수다. 어느 쪽에 쓰든 옛 SQL을 확정하지 않는다.
#[test]
fn an_alias_and_its_target_share_one_value() {
    let run = |declarations: &str, body: &str| {
        plpgsql(&format!(
            "<<blk>> DECLARE sql_cmd text := 'UPDATE audit SET id=1'; {declarations} BEGIN {body} END;"
        ))
    };
    let alias = "alt ALIAS FOR sql_cmd; again /* 둘째 */ ALIAS FOR \"alt\";";
    for (declarations, write) in [
        (alias, "CALL s.mutate(output_arg => (blk.alt));"),
        (alias, "CALL s.mutate(alt);"),
        (alias, "CALL s.mutate((alt));"),
        (alias, "CALL s.mutate(again);"),
        (alias, "SELECT 'x' INTO alt;"),
        (alias, "EXECUTE 'SELECT 1' INTO again;"),
        (alias, "GET DIAGNOSTICS alt = ROW_COUNT;"),
        (alias, "blk.alt := 'DELETE FROM actual';"),
        // 문장 머리와 같은 이름, 한정한 대상, 읽지 못하는 이름.
        ("open ALIAS FOR sql_cmd;", "CALL s.mutate(open);"),
        ("alt ALIAS FOR blk.sql_cmd;", "alt := 'DELETE FROM actual';"),
        ("alt ALIAS FOR blk.sql_cmd;", "CALL s.mutate(alt);"),
        (
            "alt ALIAS FOR U&\"sql!005fcmd\" UESCAPE '!!';",
            "CALL s.mutate(alt);",
        ),
        (
            "U&\"al!0074\" UESCAPE '!!' ALIAS FOR sql_cmd;",
            "CALL s.mutate(alt);",
        ),
    ] {
        let graph = run(declarations, &format!("{write} EXECUTE sql_cmd;"));
        let found = edges(&graph, "s.p");
        assert!(
            !found.contains(&"Writes s.audit".to_owned()),
            "{declarations} {write}: {found:?}"
        );
        assert_eq!(
            state(&graph, "s.p"),
            AnalysisState::Partial,
            "{declarations} {write}"
        );
    }
    // 반대로 원 변수에 쓰면 별칭으로도 옛 값을 읽지 않고, 확정한 대입은 어느 이름으로든 읽힌다.
    let graph = run(alias, "CALL s.mutate(sql_cmd); EXECUTE alt;");
    assert!(!edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()));
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    for (body, expected) in [
        ("EXECUTE alt;", "Writes s.audit"),
        (
            "alt := 'DELETE FROM actual'; EXECUTE sql_cmd;",
            "Writes s.actual",
        ),
        (
            "sql_cmd := 'DELETE FROM actual'; EXECUTE again;",
            "Writes s.actual",
        ),
    ] {
        assert_eq!(edges(&run(alias, body), "s.p"), [expected], "{body}");
    }
    // 추적하지 않는 매개변수의 별칭에 쓰는 것은 상수를 바꾸지 않는다.
    let graph = run(
        "other ALIAS FOR $1;",
        "CALL s.mutate(other); EXECUTE sql_cmd;",
    );
    assert!(edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()));
}

/// 감싼 괄호가 아무리 많아도 한 번 훑어 벗긴다. 짝이 맞지 않으면 추적 값을 버린다.
#[test]
fn deeply_wrapped_output_arguments_are_unwrapped_once() {
    let layers = 100_000;
    for (open, close) in [(layers, layers), (layers, layers - 1)] {
        let argument = format!("{}sql_cmd{}", "(".repeat(open), ")".repeat(close));
        let graph = plpgsql(&format!(
            "DECLARE sql_cmd text := 'UPDATE audit SET id=1'; BEGIN SELECT 1 INTO {argument}; EXECUTE sql_cmd; END;"
        ));
        assert!(!edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()));
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    }
}

/// 형제 블록과 하위 질의의 별칭은 바깥 식에서 보이지 않는다.
#[test]
fn an_alias_in_another_query_block_does_not_hide_a_sequence() {
    for dialect in ["oracle", "db2"] {
        let run = |sql: &str| {
            Fixture::new(dialect)
                .schema(
                    "APP",
                    vec![
                        object("T", "table", &["NEXTVAL", "ID"]),
                        table("U"),
                        object("LOG", "table", &["ID"]),
                        sequence("Q"),
                    ],
                    vec![procedure(
                        "P",
                        "sql",
                        &format!("CREATE PROCEDURE P () LANGUAGE SQL BEGIN {sql}; END"),
                    )],
                )
                .graph()
        };
        let sequence = "UsesSequence APP.Q".to_owned();
        for sql in [
            "INSERT INTO LOG(ID) SELECT Q.NEXTVAL FROM APP.U WHERE EXISTS (SELECT 1 FROM APP.T q)",
            "INSERT INTO LOG(ID) SELECT Q.NEXTVAL FROM APP.U UNION ALL SELECT q.ID FROM APP.T q",
            "INSERT INTO LOG(ID) SELECT Q.NEXTVAL FROM APP.U, (SELECT q.ID FROM APP.T q) d",
            "UPDATE LOG SET ID = Q.NEXTVAL WHERE EXISTS (SELECT 1 FROM APP.T q)",
        ] {
            let graph = run(sql);
            assert!(
                edges(&graph, "APP.P").contains(&sequence),
                "{dialect} {sql}: {:?}",
                edges(&graph, "APP.P")
            );
            assert_eq!(
                state(&graph, "APP.P"),
                AnalysisState::Complete,
                "{dialect} {sql}"
            );
        }
        // 같은 블록과 감싼 블록의 별칭은 보인다.
        for sql in [
            "INSERT INTO LOG(ID) SELECT q.NEXTVAL FROM APP.T q WHERE EXISTS (SELECT 1 FROM APP.U q)",
            "INSERT INTO LOG(ID) SELECT q.ID FROM APP.T q WHERE EXISTS (SELECT 1 FROM APP.U WHERE q.NEXTVAL = 1)",
            "DELETE FROM APP.T q WHERE q.NEXTVAL = 1",
        ] {
            let graph = run(sql);
            assert!(
                !edges(&graph, "APP.P").contains(&sequence),
                "{dialect} {sql}: {:?}",
                edges(&graph, "APP.P")
            );
        }
    }
}

fn overload(name: &str, signature: &str) -> Value {
    let mut routine = function(name, "SELECT 1");
    routine["signature"] = json!(signature);
    routine
}

/// 인자 수만 같은 사용자 함수를 내장 함수 대신 확정하지 않는다. 뷰와 인용 이름도 같다.
#[test]
fn a_builtin_call_is_not_bound_to_an_incompatible_user_function() {
    let run = |call: &str, routine: Value| {
        let body = format!(
            "CREATE PROCEDURE s.p() LANGUAGE plpgsql SET search_path TO pg_catalog, s, pg_temp AS $$ BEGIN PERFORM {call}; END; $$"
        );
        Fixture::new("postgres")
            .schema(
                "s",
                vec![view("v", &format!("SELECT {call} AS id"))],
                vec![routine, procedure("p", "plpgsql", &body)],
            )
            .graph()
    };
    for (call, name) in [
        ("decode('41'::text, 'hex'::text)", "decode"),
        ("encode('a'::bytea, 'hex'::text)", "encode"),
    ] {
        let graph = run(call, overload(name, "integer, integer"));
        for owner in ["s.p", "s.v"] {
            assert!(edges(&graph, owner).is_empty(), "{owner} {call}");
            assert_eq!(
                state(&graph, owner),
                AnalysisState::Partial,
                "{owner} {call}"
            );
            assert_eq!(
                candidates(&graph, owner),
                [format!("s.{name}(integer, integer)")],
                "{owner} {call}"
            );
        }
    }
    // 두 인자 호출은 한 인자 사용자 함수를 부를 수 없고, 한 인자 호출은 그 함수만 부를 수 있다.
    for name in ["generate_series", "\"generate_series\""] {
        for (arguments, expected) in [
            ("1, 2", vec![]),
            ("1", vec!["Calls s.generate_series(integer)".to_owned()]),
        ] {
            let call = format!("{name}({arguments})");
            let graph = run(&call, generate_series("integer"));
            for owner in ["s.p", "s.v"] {
                assert_eq!(edges(&graph, owner), expected, "{owner} {call}");
                assert_eq!(
                    state(&graph, owner),
                    AnalysisState::Complete,
                    "{owner} {call}"
                );
            }
        }
    }
    // 접은 이름과 다른 인용 이름은 내장 함수가 아니다.
    let graph = run("\"DECODE\"('a', 'b')", overload("DECODE", "text, text"));
    for owner in ["s.p", "s.v"] {
        assert_eq!(
            edges(&graph, owner),
            ["Calls s.DECODE(text, text)"],
            "{owner}"
        );
    }
}

/// `nextval`은 인자를 하나만 받는다. 인자 수가 다른 호출은 같은 이름의 사용자 함수다.
#[test]
fn sequence_builtins_are_told_apart_from_user_functions_by_arity() {
    let run = |signature: &str, call: &str| {
        let mut orders = table("orders");
        orders["columns"][0]["default"] = json!("nextval('s.q'::regclass)");
        Fixture::new("postgres")
            .schema(
                "s",
                vec![
                    orders,
                    sequence("q"),
                    view("v", &format!("SELECT {call} AS id")),
                ],
                vec![
                    overload("nextval", signature),
                    // 경로를 고정하지 않으면 `regclass`가 `pg_catalog`의 타입인지 모른다.
                    procedure(
                        "p",
                        "plpgsql",
                        &format!("CREATE PROCEDURE s.p() LANGUAGE plpgsql SET search_path TO pg_catalog, s, pg_temp AS $$ BEGIN PERFORM {call}; END; $$"),
                    ),
                ],
            )
            .graph()
    };
    let graph = run("text, integer", "nextval('q', 1)");
    for owner in ["s.p", "s.v"] {
        assert_eq!(
            edges(&graph, owner),
            ["Calls s.nextval(text, integer)"],
            "{owner}"
        );
    }
    assert_eq!(edges(&graph, "s.orders.id"), ["UsesSequence s.q"]);

    let graph = run("text", "nextval('s.q'::regclass)");
    for owner in ["s.p", "s.v", "s.orders.id"] {
        assert!(
            !edges(&graph, owner)
                .iter()
                .any(|edge| edge.contains("nextval")),
            "{owner}"
        );
    }
    assert_eq!(edges(&graph, "s.p"), ["UsesSequence s.q"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
    assert_eq!(edges(&graph, "s.orders.id"), ["UsesSequence s.q"]);

    // `regclass`를 받지 못한다고 증명되는 매개변수만 후보에서 뺀다.
    for signature in [
        "value text",
        "VARIADIC text[]",
        "regclass[]",
        "x character varying",
    ] {
        let graph = run(signature, "nextval('s.q'::regclass)");
        assert_eq!(edges(&graph, "s.p"), ["UsesSequence s.q"], "{signature}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{signature}");
    }

    // 타입을 적지 않은 리터럴은 사용자 함수도 받을 수 있어 후보로 남긴다.
    let graph = run("text", "nextval('s.q')");
    for owner in ["s.p", "s.v"] {
        assert_eq!(candidates(&graph, owner), ["s.nextval(text)"], "{owner}");
        assert_eq!(state(&graph, owner), AnalysisState::Partial, "{owner}");
    }
}

/// 다형 매개변수는 `regclass`도 받는다. 내장 함수가 받을 수 없는 호출은 그 사용자 함수의 호출이다.
#[test]
fn a_polymorphic_user_function_sharing_a_builtin_name_stays_reachable() {
    let run = |call: &str, name: &str, signature: &str| {
        let body = format!(
            "CREATE PROCEDURE s.p() LANGUAGE plpgsql SET search_path TO pg_catalog, s, pg_temp AS $$ BEGIN PERFORM {call}; END; $$"
        );
        let mut orders = table("orders");
        orders["columns"][0]["default"] = json!(call);
        Fixture::new("postgres")
            .schema(
                "s",
                vec![
                    sequence("q"),
                    orders,
                    view("v", &format!("SELECT {call} AS id")),
                ],
                vec![overload(name, signature), procedure("p", "plpgsql", &body)],
            )
            .graph()
    };
    for (call, name, signature) in [
        (
            "generate_series('s.q'::regclass)",
            "generate_series",
            "anyelement",
        ),
        (
            "generate_series('s.q'::regclass)",
            "generate_series",
            "value anycompatible",
        ),
        (
            "nextval('s.q'::regclass, 1)",
            "nextval",
            "anyelement, integer",
        ),
        ("nextval('s.q'::regclass, 1)", "nextval", "VARIADIC \"any\""),
        // `regclass → bigint`는 암시 변환이 아니라 내장 `setval`이 받지 못한다.
        (
            "setval('s.q'::regclass, 's.q'::regclass)",
            "setval",
            "VARIADIC regclass[]",
        ),
        (
            "setval('s.q'::regclass, ('s.q'::pg_catalog.regclass))",
            "setval",
            "VARIADIC items regclass[]",
        ),
        (
            "setval('s.q'::regclass, 's.q'::regclass)",
            "setval",
            "seq_ref, seq_ref",
        ),
        (
            "setval('s.q'::regclass, 1, 's.q'::regclass)",
            "setval",
            "regclass, integer, VARIADIC s.seq_ref[]",
        ),
    ] {
        let graph = run(call, name, signature);
        for owner in ["s.p", "s.v"] {
            assert_eq!(
                edges(&graph, owner)
                    .into_iter()
                    .filter(|edge| !edge.starts_with("UsesSequence"))
                    .collect::<Vec<_>>(),
                [format!("Calls s.{name}({})", signature.replace('.', "%2E"))],
                "{owner} {call}"
            );
            assert_eq!(
                state(&graph, owner),
                AnalysisState::Complete,
                "{owner} {call}"
            );
        }
        assert_eq!(
            edges(&graph, "s.orders.id")
                .into_iter()
                .filter(|edge| !edge.starts_with("UsesSequence"))
                .collect::<Vec<_>>(),
            [format!(
                "DependsOn s.{name}({})",
                signature.replace('.', "%2E")
            )],
            "{call}"
        );
    }
    // 내장 함수도 받을 수 있으면 후보로 남긴다. `lower(text)`는 `regclass`를 받지 않지만 확정하지 않는다.
    for (call, name, signature) in [
        ("lower('s.q'::regclass)", "lower", "anyelement"),
        ("lower('s.q'::regclass)", "lower", "text"),
        (
            "setval('s.q'::regclass, 1)",
            "setval",
            "anyelement, integer",
        ),
        ("nextval('s.q'::regclass)", "nextval", "anynonarray"),
        ("nextval('s.q'::regclass)", "nextval", "oid"),
        ("nextval('s.q'::regclass)", "nextval", "VARIADIC regclass[]"),
        ("nextval('s.q'::regclass)", "nextval", "VARIADIC anyarray"),
        ("nextval('s.q'::regclass)", "nextval", "value seq_ref"),
        ("nextval('s.q'::regclass)", "nextval", "s.seq_ref"),
        (
            "setval('s.q'::regclass, 1)",
            "setval",
            "seq_ref, VARIADIC integer[]",
        ),
    ] {
        let graph = run(call, name, signature);
        for owner in ["s.p", "s.v", "s.orders.id"] {
            assert_eq!(
                candidates(&graph, owner),
                [format!("s.{name}({})", signature.replace('.', "%2E"))],
                "{owner} {call}"
            );
            assert_eq!(
                state(&graph, owner),
                AnalysisState::Partial,
                "{owner} {call}"
            );
        }
    }
}

/// `"user"`로 선언한 변수는 쓰기 자리에서 `user`로도 가리킨다. 값 키워드라는 이유로 옛 값을 남기지 않는다.
#[test]
fn a_variable_named_like_a_value_keyword_loses_its_value_when_written() {
    for name in [
        "user",
        "current_date",
        "current_user",
        "session_user",
        "current_schema",
    ] {
        for write in [
            format!("SELECT 'DELETE FROM actual' INTO {name};"),
            format!("CALL s.fill({name});"),
            format!("CALL s.fill(({name}));"),
            format!("{name} := lower('DELETE FROM actual');"),
            format!("{name} = lower('DELETE FROM actual');"),
        ] {
            let graph = plpgsql(&format!(
                "DECLARE \"{name}\" text := 'UPDATE audit SET id = 1'; BEGIN {write} EXECUTE \"{name}\"; END;"
            ));
            assert!(
                !edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()),
                "{write}"
            );
            assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{write}");
        }
        // 별칭의 대상도 그 변수다.
        let graph = plpgsql(&format!(
            "DECLARE \"{name}\" text := 'UPDATE audit SET id = 1'; alt ALIAS FOR {name}; BEGIN SELECT 'x' INTO alt; EXECUTE \"{name}\"; END;"
        ));
        assert!(edges(&graph, "s.p").is_empty(), "{name}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{name}");
        // 식 안의 `user`는 변수가 아니라 SQL 값이다.
        let graph = plpgsql(&format!(
            "DECLARE \"{name}\" text := 'UPDATE audit SET id = 1'; BEGIN EXECUTE {name}; END;"
        ));
        assert!(edges(&graph, "s.p").is_empty(), "{name}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{name}");
    }
    // 대입한 값은 그 변수로 따라간다. 선언하지 않은 키워드 인자는 추적 값을 버리게 하지 않는다.
    let graph = plpgsql(
        "DECLARE \"user\" text; sql_cmd text := 'UPDATE audit SET id = 1'; BEGIN user := 'DELETE FROM actual'; CALL s.log(current_date); EXECUTE \"user\"; EXECUTE sql_cmd; END;",
    );
    let found = edges(&graph, "s.p");
    for expected in ["Writes s.actual", "Writes s.audit"] {
        assert!(found.contains(&expected.to_owned()), "{found:?}");
    }
}

/// 점이 든 인용 이름 하나와 레이블로 한정한 이름은 다른 변수다.
#[test]
fn a_quoted_name_with_a_dot_is_not_a_qualified_variable() {
    for body in [
        "<<blk>> DECLARE \"blk.sql_cmd\" text := 'UPDATE audit SET id = 1'; sql_cmd text := 'DELETE FROM actual'; BEGIN EXECUTE blk.sql_cmd; END;",
        "<<blk>> DECLARE \"blk.sql_cmd\" text := 'UPDATE audit SET id = 1'; sql_cmd text := 'DELETE FROM actual'; BEGIN EXECUTE blk . sql_cmd; END;",
        "<<blk>> DECLARE sql_cmd text := 'DELETE FROM actual'; BEGIN \"blk.sql_cmd\" := 'UPDATE audit SET id = 1'; EXECUTE blk.sql_cmd; END;",
    ] {
        let graph = plpgsql(body);
        assert!(
            !edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()),
            "{body}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{body}");
    }
    // 인용 이름 자체는 여전히 따라간다.
    let graph = plpgsql(
        "DECLARE \"blk.sql_cmd\" text := 'UPDATE audit SET id = 1'; BEGIN EXECUTE \"blk.sql_cmd\"; END;",
    );
    assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
}

/// 문장 머리와 같은 단어인 이름의 대입과, 중첩 주석 뒤의 별칭 선언을 읽는다.
#[test]
fn an_alias_named_like_a_statement_or_after_a_nested_comment_is_followed() {
    for (declare, write) in [
        ("open ALIAS FOR sql_cmd;", "open := 'DELETE FROM actual';"),
        ("open ALIAS FOR sql_cmd;", "open = 'DELETE FROM actual';"),
        (
            "open ALIAS FOR sql_cmd;",
            "open /* a /* b */ c */ := 'DELETE FROM actual';",
        ),
        (
            "\"select\" ALIAS FOR sql_cmd;",
            "select := 'DELETE FROM actual';",
        ),
        (
            "alt /* a /* b */ c */ ALIAS FOR sql_cmd;",
            "alt := 'DELETE FROM actual';",
        ),
        (
            "alt ALIAS /* a /* b */ */ FOR /* /* */ */ sql_cmd;",
            "alt := 'DELETE FROM actual';",
        ),
    ] {
        let graph = plpgsql(&format!(
            "DECLARE sql_cmd text := 'UPDATE audit SET id = 1'; {declare} BEGIN {write} EXECUTE sql_cmd; END;"
        ));
        assert_eq!(
            edges(&graph, "s.p"),
            ["Writes s.actual"],
            "{declare} {write}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{declare}");
    }
    // 레이블로 한정하면 어느 변수인지 정하지 않고 값을 버린다.
    let graph = plpgsql(
        "<<blk>> DECLARE sql_cmd text := 'UPDATE audit SET id = 1'; open ALIAS FOR sql_cmd; BEGIN blk.open := 'DELETE FROM actual'; EXECUTE sql_cmd; END;",
    );
    assert!(edges(&graph, "s.p").is_empty());
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    // 상수 식 안의 중첩 주석도 같은 자리에서 끝난다.
    let graph =
        plpgsql("BEGIN EXECUTE 'UPDATE audit' /* a /* b */ || ' SET x' */ || ' SET id = 1'; END;");
    assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"]);
}

/// `pg_catalog`가 뒤에 있는 경로에서는 앞 스키마의 도메인이 `regclass`일 수 있다.
#[test]
fn an_unqualified_type_may_be_shadowed_when_pg_catalog_comes_late() {
    let run = |path: &str, call: &str, signature: &str| {
        let name = call.split('(').next().unwrap();
        let body = format!(
            "CREATE PROCEDURE s.p() LANGUAGE plpgsql SET search_path TO {path} AS $$ BEGIN PERFORM {call}; END; $$"
        );
        Fixture::new("postgres")
            .schema(
                "s",
                vec![sequence("q")],
                vec![overload(name, signature), procedure("p", "plpgsql", &body)],
            )
            .graph()
    };
    // `pg_temp`를 적지 않으면 서버가 `pg_catalog`보다도 먼저 찾는다. 세션의 임시 도메인이 타입을 가릴 수 있다.
    for path in [
        "s, pg_catalog",
        "s, pg_catalog, pg_temp",
        "pg_temp, pg_catalog, s",
        "pg_temp_3, pg_catalog, s, pg_temp",
        "pg_catalog, s",
        "pg_catalog, s, pg_temp_3",
        "s",
    ] {
        for call in [
            "nextval('s.q'::regclass)",
            "nextval(('s.q'::regclass))",
            "nextval(regclass 's.q')",
        ] {
            let graph = run(path, call, "text");
            assert_eq!(
                candidates(&graph, "s.p"),
                ["s.nextval(text)"],
                "{path} {call}"
            );
            assert_eq!(
                state(&graph, "s.p"),
                AnalysisState::Partial,
                "{path} {call}"
            );
        }
    }
    for (path, call) in [
        ("s, pg_catalog", "nextval('s.q'::pg_catalog.regclass)"),
        ("pg_catalog, s", "nextval('s.q'::pg_catalog.regclass)"),
        ("pg_catalog, s, pg_temp", "nextval('s.q'::regclass)"),
        ("pg_catalog, pg_temp, s", "nextval('s.q'::regclass)"),
        // `pg_catalog`를 적지 않으면 적은 스키마보다 먼저 찾는다.
        ("pg_temp, s", "nextval('s.q'::regclass)"),
        ("s, pg_temp", "nextval('s.q'::regclass)"),
        ("pg_catalog", "nextval('s.q'::regclass)"),
    ] {
        let graph = run(path, call, "text");
        assert_eq!(edges(&graph, "s.p"), ["UsesSequence s.q"], "{path} {call}");
        assert_eq!(
            state(&graph, "s.p"),
            AnalysisState::Complete,
            "{path} {call}"
        );
    }
    // 가려질 수 있는 `text`로는 내장 `setval`을 제외하지 못한다.
    for (path, sequence) in [("s, pg_catalog", true), ("s, pg_temp", false)] {
        let graph = run(path, "setval('s.q', '1'::text)", "text, text");
        assert_eq!(
            edges(&graph, "s.p").contains(&"UsesSequence s.q".to_owned()),
            sequence,
            "{path}"
        );
    }
}

/// 내장 시퀀스 함수가 받지 못하는 호출의 문자열은 시퀀스 이름이 아니다.
#[test]
fn a_user_setval_does_not_use_the_sequence_its_text_names() {
    let run = |call: &str, signature: &str| {
        let mut orders = table("orders");
        orders["columns"][0]["default"] = json!(call);
        Fixture::new("postgres")
            .schema(
                "s",
                vec![
                    sequence("q"),
                    orders,
                    view("v", &format!("SELECT {call} AS id")),
                ],
                vec![
                    overload("setval", signature),
                    procedure("p", "plpgsql", &format!("BEGIN PERFORM {call}; END;")),
                ],
            )
            .graph()
    };
    let graph = run("setval('s.q', true)", "text, boolean");
    for owner in ["s.p", "s.v"] {
        assert_eq!(
            edges(&graph, owner),
            ["Calls s.setval(text, boolean)"],
            "{owner}"
        );
        assert_eq!(state(&graph, owner), AnalysisState::Complete, "{owner}");
    }
    assert_eq!(
        edges(&graph, "s.orders.id"),
        ["DependsOn s.setval(text, boolean)"]
    );
    // 형을 적은 이름은 사용자 함수에 넘겨도 그 시퀀스를 가리킨다.
    let graph = run("setval('s.q'::regclass, true)", "regclass, boolean");
    for owner in ["s.p", "s.v", "s.orders.id"] {
        let mut found = edges(&graph, owner);
        found.sort();
        let verb = if owner == "s.orders.id" {
            "DependsOn"
        } else {
            "Calls"
        };
        assert_eq!(
            found,
            [
                format!("{verb} s.setval(regclass, boolean)"),
                "UsesSequence s.q".to_owned()
            ],
            "{owner}"
        );
    }
}

/// 다른 스키마의 함수와 `VARIADIC` 인자를 쓰는 DEFAULT도 간선이나 후보를 남긴다.
#[test]
fn a_default_reaches_functions_outside_its_schema_and_variadic_calls() {
    let run = |default: &str, routines: Vec<Value>, elsewhere: Vec<Value>| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        Fixture::new("postgres")
            .schema("d", vec![orders], vec![])
            .schema("s", vec![sequence("q"), sequence("r")], routines)
            .schema("t", vec![], elsewhere)
            .graph()
    };
    let sorted = |graph: &schemagraph_core::Graph| {
        let mut found = edges(graph, "d.i.id");
        found.sort();
        found
    };
    let variadic = || overload("setval", "VARIADIC regclass[]");
    for (default, routines) in [
        (
            "s.setval(VARIADIC ARRAY['s.q'::regclass, 's.r'::regclass])",
            vec![variadic()],
        ),
        (
            "s.setval(VARIADIC ARRAY['s.q'::regclass, 's.r'::regclass])",
            vec![variadic(), overload("setval", "text, boolean")],
        ),
        (
            "setval( variadic ARRAY['s.q'::regclass, 's.r'::regclass])",
            vec![variadic()],
        ),
    ] {
        let graph = run(default, routines, vec![]);
        assert_eq!(
            sorted(&graph),
            [
                "DependsOn s.setval(VARIADIC regclass[])",
                "UsesSequence s.q",
                "UsesSequence s.r"
            ],
            "{default}"
        );
        assert!(!graph.analysis().contains_key(&VertexId::from_raw("d.i.id")));
    }
    let graph = run("make_id()", vec![function("make_id", "SELECT 1")], vec![]);
    assert_eq!(sorted(&graph), ["DependsOn s.make_id"]);
    assert!(!graph.analysis().contains_key(&VertexId::from_raw("d.i.id")));
    // 두 스키마에 있으면 어느 쪽인지 모른다. 둘 다 후보로 남긴다.
    for (default, name) in [
        ("make_id()", "make_id"),
        ("nextval('q'::regclass, 1)", "nextval"),
    ] {
        let routine = || {
            if name == "nextval" {
                overload(name, "regclass, integer")
            } else {
                function(name, "SELECT 1")
            }
        };
        let graph = run(default, vec![routine()], vec![routine()]);
        assert!(
            !sorted(&graph).iter().any(|edge| edge.contains(name)),
            "{default}"
        );
        assert_eq!(state(&graph, "d.i.id"), AnalysisState::Partial, "{default}");
        assert_eq!(candidates(&graph, "d.i.id").len(), 2, "{default}");
    }
    // `VARIADIC`이라는 단어가 문자열이나 이름이면 바꾸지 않는다.
    let graph = run("lower('(VARIADIC x')", vec![], vec![]);
    assert!(sorted(&graph).is_empty());
    assert!(!graph.analysis().contains_key(&VertexId::from_raw("d.i.id")));
}

/// 읽지 못한 DEFAULT는 컬럼의 분석에 남는다. 객체를 가리키지 않는 값과 다른 방언의 내장 함수는 남기지 않는다.
#[test]
fn an_unreadable_default_is_recorded_on_its_column() {
    let run = |dialect: &str, default: &str| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        let graph = Fixture::new(dialect)
            .schema("s", vec![orders], vec![])
            .graph();
        let id = graph
            .vertices()
            .find(|vertex| vertex.name == "id")
            .unwrap()
            .id
            .clone();
        graph.analysis().get(&id).map(|analysis| {
            assert_eq!(analysis.scope, "column-default");
            assert!(analysis
                .diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("secret")));
            analysis.state
        })
    };
    for (dialect, default, expected) in [
        (
            "postgres",
            "s.f('secret' ~~~ (",
            Some(AnalysisState::Unsupported),
        ),
        ("postgres", "s.missing(1)", Some(AnalysisState::Partial)),
        (
            "postgres",
            "nextval('s.gone'::regclass)",
            Some(AnalysisState::Partial),
        ),
        (
            "postgres",
            "nextval(lower('S.Q')::regclass)",
            Some(AnalysisState::Partial),
        ),
        ("postgres", "now()", None),
        ("postgres", "'secret'::text", None),
        ("mysql", "two words here", None),
        ("sqlserver", "(getdate())", None),
    ] {
        assert_eq!(run(dialect, default), expected, "{dialect} {default}");
    }
}

/// 서로 다른 내장 호출이 많아도 모두 한 번씩만 해석한다.
#[test]
fn many_distinct_builtin_calls_are_each_resolved_once() {
    let calls: String = (1..=300)
        .chain(1..=300)
        .map(|count| format!("PERFORM concat({});", vec!["TRUE"; count].join(", ")))
        .collect();
    let graph = Fixture::new("postgres")
        .schema(
            "s",
            vec![],
            vec![
                overload("concat", "VARIADIC \"any\""),
                procedure("p", "plpgsql", &format!("BEGIN {calls} END;")),
            ],
        )
        .graph();
    let analysis = &graph.analysis()[&VertexId::from_raw("s.p")];
    let mut counts: Vec<usize> = analysis
        .diagnostics
        .iter()
        .filter_map(|diagnostic| {
            let (_, rest) = diagnostic.message.split_once("calls concat with ")?;
            rest.split(' ').next()?.parse().ok()
        })
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, (1..=300).collect::<Vec<_>>());
}

const OLD_WRITE: &str = "sql_cmd text := 'UPDATE audit SET id = 1';";
const OLD_READ: &str = "sql_cmd text := 'SELECT count(*) FROM s.audit';";

/// 절 머리와 같은 단어인 출력 대상과 `$`가 든 이름도 옛 값을 버린다.
#[test]
fn an_output_target_is_read_before_the_next_clause() {
    let value = "'DELETE FROM actual'";
    for (alias, statement) in [
        ("\"returning\"", format!("SELECT {value} INTO returning;")),
        (
            "\"returning\"",
            format!("SELECT {value} INTO STRICT returning;"),
        ),
        (
            "\"returning\"",
            format!("SELECT {value}, 1 INTO returning, n;"),
        ),
        (
            "\"returning\"",
            format!("SELECT 1, {value} INTO n, returning;"),
        ),
        (
            "\"using\"",
            format!("SELECT {value} INTO \"using\" FROM actual;"),
        ),
        ("from$alt", format!("SELECT {value} INTO from$alt;")),
        (
            "using$alt",
            format!("SELECT {value} INTO using$alt FROM actual;"),
        ),
        ("into$x", format!("SELECT {value} INTO into$x;")),
        ("alt", format!("SELECT INTO alt {value} FROM actual;")),
        (
            "\"returning\"",
            format!("INSERT INTO audit(id) VALUES (1) RETURNING {value} INTO returning;"),
        ),
        (
            "\"returning\"",
            format!("EXECUTE 'SELECT ' || quote_literal({value}) INTO returning;"),
        ),
        (
            "using$alt",
            format!("EXECUTE 'SELECT $1' INTO using$alt USING {value};"),
        ),
    ] {
        let graph = plpgsql(&format!(
            "DECLARE n int; {OLD_WRITE} {alias} ALIAS FOR sql_cmd; BEGIN {statement} EXECUTE sql_cmd; END;"
        ));
        let writes_audit = statement.starts_with("INSERT INTO audit");
        assert_eq!(
            edges(&graph, "s.p").contains(&"Writes s.audit".to_owned()),
            writes_audit,
            "{statement}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{statement}");
    }
    // `$`가 든 이름은 값을 바꾸지 않은 다른 변수의 키워드로도 읽지 않는다.
    let graph = plpgsql(&format!(
        "DECLARE {OLD_WRITE} from$alt int; into$x int; BEGIN from$alt := 1; into$x := from$alt; EXECUTE sql_cmd; END;"
    ));
    assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
}

/// `INTO` 대상 뒤에 적은 식도 읽는다.
#[test]
fn an_expression_after_the_into_target_is_still_read() {
    let graph = Fixture::new("postgres")
        .schema(
            "s",
            vec![table("audit")],
            vec![
                overload("f", "integer"),
                procedure(
                    "p",
                    "plpgsql",
                    "DECLARE v int; BEGIN SELECT INTO STRICT v s.f(1) FROM s.audit; END;",
                ),
            ],
        )
        .graph();
    assert_eq!(
        edges(&graph, "s.p"),
        ["Calls s.f(integer)", "Reads s.audit"]
    );
}

/// 홀로 선 CR도 줄 주석을 끝내고, 긴 중첩 주석도 짝이 맞는 곳에서 끝난다.
#[test]
fn comment_boundaries_do_not_hide_an_alias_or_a_statement() {
    let long = "x".repeat(65_537);
    let nested = format!("/* a /* b */ {long} */");
    for comment in ["-- comment\r", "-- comment\r\n", "-- comment\n", &nested] {
        let block = format!(
            "DECLARE {OLD_WRITE} alt {comment} ALIAS FOR sql_cmd; BEGIN alt {comment} := 'DELETE FROM actual'; {comment} EXECUTE sql_cmd; END;"
        );
        for sql in [
            block.clone(),
            format!("CREATE PROCEDURE s.p() LANGUAGE plpgsql AS $$ {block} $$"),
        ] {
            let graph = plpgsql(&sql);
            let label = &comment[..comment.len().min(20)];
            assert_eq!(edges(&graph, "s.p"), ["Writes s.actual"], "{label:?}");
            assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{label:?}");
        }
    }
    // 주석 뒤 같은 줄의 문장이 주석으로 사라지지 않는다.
    let graph = plpgsql(
        "BEGIN UPDATE audit SET id = 1 -- note\r WHERE id IN (SELECT id FROM actual); END;",
    );
    assert_eq!(edges(&graph, "s.p"), ["Reads s.actual", "Writes s.audit"]);
    // DO 블록의 몸체도 같은 규칙으로 읽는다.
    let graph = plpgsql(&format!(
        "BEGIN DO $d$ BEGIN UPDATE audit SET id = 1 -- note\r WHERE id = 2; {nested} DELETE FROM actual; END; $d$; END;"
    ));
    assert_eq!(edges(&graph, "s.p"), ["Writes s.actual", "Writes s.audit"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
    // 닫히지 않은 주석 뒤는 읽지 못했다.
    let graph = plpgsql(&format!(
        "DECLARE {OLD_WRITE} alt /* a /* b ALIAS FOR sql_cmd; BEGIN EXECUTE sql_cmd; END;"
    ));
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    let graph = plpgsql("BEGIN /* a /* b */ UPDATE audit SET id = 1; END;");
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    // Oracle의 주석은 중첩하지 않는다.
    let graph = body(
        "oracle",
        "S",
        &["T"],
        "P",
        "BEGIN /* a /* b */ DELETE FROM T; -- c */\n NULL; END;",
    );
    assert_eq!(edges(&graph, "S.P"), ["Writes S.T"]);
}

/// 경로를 선언하지 않은 루틴의 한정하지 않은 타입은 호출 세션의 도메인일 수 있다.
#[test]
fn an_undeclared_path_does_not_prove_a_builtin_type() {
    let run = |header: &str, call: &str| {
        Fixture::new("postgres")
            .schema(
                "s",
                vec![sequence("q")],
                vec![
                    overload("nextval", "text"),
                    procedure(
                        "p",
                        "plpgsql",
                        &format!("CREATE PROCEDURE s.p() LANGUAGE plpgsql{header} AS $$ BEGIN PERFORM {call}; END; $$"),
                    ),
                ],
            )
            .graph()
    };
    for call in ["nextval(('s.q'::regclass))", "nextval('s.q'::regclass)"] {
        let graph = run("", call);
        assert_eq!(candidates(&graph, "s.p"), ["s.nextval(text)"], "{call}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{call}");
    }
    for (header, call) in [
        ("", "nextval('s.q'::pg_catalog.regclass)"),
        ("", "nextval(('s.q'::pg_catalog.regclass))"),
        (" SET search_path = pg_catalog", "nextval('s.q'::regclass)"),
    ] {
        let graph = run(header, call);
        assert_eq!(
            edges(&graph, "s.p"),
            ["UsesSequence s.q"],
            "{header} {call}"
        );
        assert_eq!(
            state(&graph, "s.p"),
            AnalysisState::Complete,
            "{header} {call}"
        );
    }
}

/// 문구가 같은 두 호출도 후보가 다르면 모두 남긴다.
#[test]
fn default_calls_with_the_same_message_keep_their_own_candidates() {
    let calls = [
        "setval('q'::regclass, 5::bigint)",
        "setval('s.q'::text, 5::bigint, true)",
    ];
    for [first, second] in [calls, [calls[1], calls[0]]] {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(format!("({first} + {second})"));
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                vec![orders, sequence("q")],
                vec![
                    overload("setval", "regclass, bigint"),
                    overload("setval", "text, bigint, boolean"),
                ],
            )
            .graph();
        let mut reached = candidates(&graph, "s.i.id");
        reached.extend(
            edges(&graph, "s.i.id")
                .iter()
                .filter_map(|edge| edge.strip_prefix("DependsOn ").map(str::to_owned)),
        );
        reached.sort();
        assert_eq!(
            reached,
            [
                "s.setval(regclass, bigint)",
                "s.setval(text, bigint, boolean)"
            ],
            "{first}"
        );
        assert_eq!(state(&graph, "s.i.id"), AnalysisState::Partial, "{first}");
        // 같은 호출을 되풀이해도 진단은 늘지 않는다.
        let count = graph.analysis()[&VertexId::from_raw("s.i.id")]
            .diagnostics
            .len();
        assert!(count <= 2, "{first}: {count}");
    }
}

/// 한정하지 않은 시퀀스 이름은 소유 스키마의 것이라고 볼 수 없다.
#[test]
fn an_unqualified_default_sequence_keeps_every_schema_that_has_it() {
    let run = |default: &str, own: bool| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        let mut objects = vec![orders];
        if own {
            objects.push(sequence("q"));
        }
        Fixture::new("postgres")
            .schema("d", objects, vec![])
            .schema("s", vec![sequence("q")], vec![])
            .graph()
    };
    let graph = run("nextval('q'::regclass)", true);
    assert_eq!(
        edges(&graph, "d.i.id"),
        ["UsesSequence d.q", "UsesSequence s.q"]
    );
    assert_eq!(state(&graph, "d.i.id"), AnalysisState::Partial);
    assert_eq!(candidates(&graph, "d.i.id"), ["d.q", "s.q"]);
    for (default, own) in [
        ("nextval('q'::regclass)", false),
        ("nextval('s.q'::regclass)", true),
    ] {
        let graph = run(default, own);
        assert_eq!(edges(&graph, "d.i.id"), ["UsesSequence s.q"], "{default}");
        assert!(!graph.analysis().contains_key(&VertexId::from_raw("d.i.id")));
    }
}

/// 내장 함수가 받을 수 없는 호출은 문서에 없는 사용자 함수다.
#[test]
fn a_default_call_the_builtin_cannot_take_is_a_gap() {
    let run = |dialect: &str, default: &str| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        let graph = Fixture::new(dialect)
            .schema("s", vec![orders], vec![])
            .graph();
        graph
            .analysis()
            .get(&VertexId::from_raw("s.i.id"))
            .map(|analysis| analysis.state)
    };
    for (dialect, default, expected) in [
        ("postgres", "nvl(1, 2)", Some(AnalysisState::Partial)),
        (
            "postgres",
            "lower('x'::text, 2)",
            Some(AnalysisState::Partial),
        ),
        (
            "postgres",
            "pg_catalog.lower('x'::text, 2)",
            Some(AnalysisState::Partial),
        ),
        ("postgres", "lower('X'::text)", None),
        ("postgres", "pg_catalog.lower('X'::text)", None),
        ("postgres", "gen_random_uuid()", None),
        ("postgres", "(now() + '1 day'::interval)", None),
        ("postgres", "COALESCE(NULL::integer, 1)", None),
        ("oracle", "nvl(1, 2)", None),
    ] {
        assert_eq!(run(dialect, default), expected, "{dialect} {default}");
    }
}

/// MySQL·MariaDB의 문자열 기본값은 식이 아니고, 생성식은 식으로 읽는다.
#[test]
fn mysql_string_defaults_are_not_expressions() {
    let run = |dialect: &str, data_type: &str, default: &str| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        orders["columns"][0]["data_type"] = json!(data_type);
        let graph = Fixture::new(dialect)
            .schema(
                "s",
                vec![orders, sequence("q")],
                vec![overload("pending", "integer")],
            )
            .graph();
        (
            edges(&graph, "s.i.id"),
            graph
                .analysis()
                .get(&VertexId::from_raw("s.i.id"))
                .map(|analysis| analysis.state),
        )
    };
    for dialect in ["mysql", "mariadb"] {
        for (data_type, default) in [
            ("varchar(80)", "pending review (manual)"),
            ("VARCHAR", "pending review (manual)"),
            ("char(30)", "a (b"),
            ("text", "it's (not) an expression"),
            ("enum('n/a (none yet)','b')", "n/a (none yet)"),
            ("set('x (y z)')", "x (y z)"),
            // 호출처럼 생긴 문자열도 같은 이름의 함수에 잇지 않는다.
            ("varchar(80)", "pending(1)"),
            ("varchar(80)", "'pending review (manual)'"),
            ("varchar(36)", "uuid()"),
            ("varchar(36)", "(uuid())"),
            ("datetime(6)", "CURRENT_TIMESTAMP(6)"),
            ("timestamp", "current_timestamp()"),
        ] {
            assert_eq!(
                run(dialect, data_type, default),
                (vec![], None),
                "{dialect} {data_type} {default}"
            );
        }
        for default in [
            "nextval(`s`.`q`)",
            "nextval(`q`)",
            "(nextval(s.q) + 1)",
            "NEXT VALUE FOR s.q",
            "setval(s.q, 5)",
            "lastval(s.q)",
        ] {
            assert_eq!(
                run(dialect, "bigint(20)", default),
                (vec!["UsesSequence s.q".to_owned()], None),
                "{dialect} {default}"
            );
        }
        assert_eq!(
            run(dialect, "bigint(20)", "nextval(`s`.`gone`)"),
            (vec![], Some(AnalysisState::Partial)),
            "{dialect}"
        );
        // 숫자 컬럼의 읽지 못한 식은 여전히 공백이다.
        assert_eq!(
            run(dialect, "bigint(20)", "f(1 ~~~ ("),
            (vec![], Some(AnalysisState::Unsupported)),
            "{dialect}"
        );
    }
}

/// 줄 주석이 끝나는 글자는 방언마다 다르다. SQLite는 LF, PostgreSQL과 SQL Server는 CR에서도 끝난다.
#[test]
fn a_bare_carriage_return_ends_a_line_comment_except_in_sqlite() {
    let run = |dialect: &str, body: &str| {
        let graph = Fixture::new(dialect)
            .schema(
                "main",
                vec![
                    table("audit"),
                    table("actual"),
                    view(
                        "v",
                        &format!("CREATE VIEW v AS SELECT id FROM audit {body}"),
                    ),
                ],
                vec![],
            )
            .graph();
        (edges(&graph, "main.v"), state(&graph, "main.v"))
    };
    let both = ["Reads main.actual", "Reads main.audit"];
    let audit = ["Reads main.audit"];
    let opened = "-- note\r /*\nUNION ALL SELECT id FROM actual -- */\n";
    let hidden = "-- note\r UNION ALL SELECT id FROM actual\n";
    assert_eq!(run("sqlite", opened).0, both);
    assert_eq!(run("sqlite", hidden).0, audit);
    assert_eq!(run("sqlite", hidden).1, AnalysisState::Complete);
    for dialect in ["postgres", "sqlserver", "mssql"] {
        assert_eq!(run(dialect, hidden).0, both, "{dialect}");
        assert_eq!(run(dialect, hidden).1, AnalysisState::Complete, "{dialect}");
        assert_eq!(run(dialect, opened).0, audit, "{dialect}");
    }
    // T-SQL 프로시저의 문장 경계와 동적 SQL 안의 주석도 같다.
    for sql in [
        "CREATE PROCEDURE s.p AS BEGIN SELECT id FROM audit; -- note\r DELETE FROM actual;\n END",
        "CREATE PROCEDURE s.p AS BEGIN SELECT id FROM audit; EXEC(N'-- note\r DELETE FROM actual'); END",
    ] {
        let graph = body("sqlserver", "s", &["audit", "actual"], "p", sql);
        assert_eq!(
            edges(&graph, "s.p"),
            ["Reads s.audit", "Writes s.actual"],
            "{sql:?}"
        );
    }
    for (dialect, reads) in [("sqlite", false), ("postgres", true)] {
        // 트리거와 루틴 몸체도 같은 규칙이다.
        let statement = "UPDATE audit SET id = 1 -- note\r WHERE id IN (SELECT id FROM actual)\n;";
        let graph = if dialect == "postgres" {
            plpgsql(&format!(
                "CREATE PROCEDURE s.p() LANGUAGE plpgsql -- head\r AS $$ BEGIN {statement} END; $$"
            ))
        } else {
            let mut orders = table("orders");
            orders["triggers"] = json!([{
                "name": "p", "timing": "AFTER", "events": ["INSERT"],
                "body": format!("CREATE TRIGGER p AFTER INSERT ON orders BEGIN {statement} END")
            }]);
            Fixture::new("sqlite")
                .schema("s", vec![orders, table("audit"), table("actual")], vec![])
                .graph()
        };
        let owner = if dialect == "postgres" {
            "s.p"
        } else {
            "s.orders.p"
        };
        let found = edges(&graph, owner);
        assert!(found.contains(&"Writes s.audit".to_owned()), "{found:?}");
        assert_eq!(
            found.contains(&"Reads s.actual".to_owned()),
            reads,
            "{dialect}"
        );
    }
}

/// PL/pgSQL의 출력 대상 뒤 괄호는 첨자가 아니라 SELECT 목록의 식이다.
#[test]
fn a_parenthesized_expression_after_into_is_not_part_of_the_target() {
    let run = |statement: &str| {
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                vec![table("actual")],
                vec![
                    overload("f", "integer"),
                    procedure(
                        "p",
                        "plpgsql",
                        &format!("DECLARE v int; r record; BEGIN {statement} END;"),
                    ),
                ],
            )
            .graph();
        (edges(&graph, "s.p"), state(&graph, "s.p"))
    };
    for (plain, wrapped) in [
        ("SELECT INTO v s.f(1) + 1;", "SELECT INTO v (s.f(1)) + 1;"),
        (
            "SELECT INTO v s.f(1) + 1;",
            "SELECT INTO STRICT v(s.f(1)) + 1;",
        ),
        (
            "SELECT INTO r.id s.f(1) + 1;",
            "SELECT INTO r.id (s.f(1)) + 1;",
        ),
        (
            "SELECT INTO v 1 + (SELECT count(*) FROM s.actual);",
            "SELECT INTO v (SELECT count(*) FROM s.actual) + 1;",
        ),
    ] {
        let expected = run(plain);
        assert_eq!(expected.0.len(), 1, "{plain}");
        assert_eq!(run(wrapped), expected, "{wrapped}");
    }
    // Oracle의 컬렉션 첨자는 그대로 대상의 일부다.
    let graph = body(
        "oracle",
        "S",
        &["T"],
        "P",
        "BEGIN SELECT ID INTO V(1) FROM T; END;",
    );
    assert_eq!(edges(&graph, "S.P"), ["Reads S.T"]);
}

/// `INTO` 절을 벗겨도 앞의 줄 주석은 제자리에서 끝난다.
#[test]
fn stripping_an_into_clause_keeps_the_line_break_that_ends_a_comment() {
    for newline in ["\n", "\r\n", "\r"] {
        for statement in [
            format!("SELECT 53 -- note{newline} INTO v FROM s.actual;"),
            format!("SELECT 53 -- note{newline}INTO v -- more{newline} FROM s.actual;"),
            format!("SELECT 53 INTO v -- note{newline} FROM s.actual;"),
            format!("SELECT 53 INTO -- note{newline} v FROM s.actual;"),
        ] {
            let graph = plpgsql(&format!("DECLARE v int; BEGIN {statement} END;"));
            assert_eq!(edges(&graph, "s.p"), ["Reads s.actual"], "{statement:?}");
            assert_eq!(
                state(&graph, "s.p"),
                AnalysisState::Complete,
                "{statement:?}"
            );
        }
    }
    let graph = body(
        "oracle",
        "S",
        &["T"],
        "P",
        "BEGIN SELECT 53 -- note\n INTO v FROM T; END;",
    );
    assert_eq!(edges(&graph, "S.P"), ["Reads S.T"]);
}

/// 이름의 글자 바로 뒤에 온 `$`는 인용을 열지 않는다.
#[test]
fn a_dollar_inside_a_name_does_not_open_a_quote() {
    for name in ["from$alt$", "alt$x$", "alt$$", "a$$b$$", "한$x$"] {
        let graph = plpgsql(&format!(
            "DECLARE {OLD_WRITE} {name} ALIAS FOR sql_cmd; BEGIN SELECT 'DELETE FROM actual' INTO {name}; EXECUTE sql_cmd; END;"
        ));
        assert!(edges(&graph, "s.p").is_empty(), "{name}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{name}");
        let graph = plpgsql(&format!(
            "DECLARE {OLD_WRITE} {name} ALIAS FOR sql_cmd; BEGIN {name} := 'DELETE FROM actual'; EXECUTE sql_cmd; END;"
        ));
        assert_eq!(edges(&graph, "s.p"), ["Writes s.actual"], "{name}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{name}");
    }
    // 이름 뒤가 아닌 곳의 `$tag$`는 인용이다.
    for value in [
        "v :=$$DELETE FROM actual; $$",
        "v :=($q$DELETE FROM actual; $q$)",
        "v := $태그$DELETE FROM actual; $태그$",
        "v := 'DELETE '||$$FROM actual$$",
    ] {
        let graph = plpgsql(&format!(
            "DECLARE v text; BEGIN {value}; EXECUTE v; UPDATE audit SET id = 1; END;"
        ));
        assert_eq!(
            edges(&graph, "s.p"),
            ["Writes s.actual", "Writes s.audit"],
            "{value}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{value}");
    }
    let graph = plpgsql(
        "DECLARE v text; BEGIN SELECT $$DELETE; FROM actual$$ INTO v; UPDATE audit SET id = 1; END;",
    );
    assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
}

/// 하나뿐인 함수라도 호출의 인자 수를 받지 못하면 잇지 않는다.
#[test]
fn a_default_does_not_bind_the_only_function_when_it_cannot_take_the_call() {
    let run = |default: &str, signature: Option<&str>, name: &str| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        let mut routine = function(name, "SELECT 1");
        if let Some(signature) = signature {
            routine["signature"] = json!(signature);
        }
        let graph = Fixture::new("postgres")
            .schema("s", vec![orders], vec![routine])
            .graph();
        let state = graph
            .analysis()
            .get(&VertexId::from_raw("s.i.id"))
            .map(|analysis| analysis.state);
        (edges(&graph, "s.i.id"), state)
    };
    let gap = (vec![], Some(AnalysisState::Partial));
    for (default, signature, name) in [
        ("s.lower('x'::text, 2)", Some("text"), "lower"),
        ("s.f('x'::text, 2)", Some("text"), "f"),
        ("f(1, 2, 3)", Some("a integer, OUT b integer"), "f"),
        ("s.f(1)", Some(""), "f"),
        // 내장 함수와 이름이 같아도 마찬가지다.
        ("lower('x'::text, 2)", Some(""), "lower"),
        ("s.lower('x'::text, 2)", Some(""), "lower"),
        // 문서에 없는 `"LOWER"`는 내장 `lower`가 아니다.
        ("\"LOWER\"('x'::text)", Some("text"), "other"),
        ("pg_catalog.\"LOWER\"('x'::text)", Some("text"), "other"),
    ] {
        assert_eq!(
            run(default, signature, name),
            gap,
            "{default} {signature:?}"
        );
    }
    for (default, signature, name, target) in [
        ("s.f('x'::text)", Some("text"), "f", "s.f(text)"),
        // 나머지 매개변수는 기본값이 있을 수 있다.
        (
            "s.f('x'::text)",
            Some("text, integer"),
            "f",
            "s.f(text, integer)",
        ),
        (
            "s.f(1, 2, 3)",
            Some("VARIADIC integer[]"),
            "f",
            "s.f(VARIADIC integer[])",
        ),
        ("s.f()", Some(""), "f", "s.f"),
        ("s.f(1)", None, "f", "s.f"),
        (
            "\"LOWER\"('x'::text)",
            Some("text"),
            "LOWER",
            "s.LOWER(text)",
        ),
    ] {
        assert_eq!(
            run(default, signature, name),
            (vec![format!("DependsOn {target}")], None),
            "{default} {signature:?}"
        );
    }
    // 같은 이름의 테이블이 있어 정점 id가 갈라져도 인자가 없다는 사실은 남는다.
    let beside_table = |default: &str, signature: Option<&str>| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        let mut routine = function("f", "SELECT 1");
        if let Some(signature) = signature {
            routine["signature"] = json!(signature);
        }
        let graph = Fixture::new("postgres")
            .schema("s", vec![orders, table("f")], vec![routine])
            .graph();
        let state = graph
            .analysis()
            .get(&VertexId::from_raw("s.i.id"))
            .map(|analysis| analysis.state);
        (edges(&graph, "s.i.id"), state)
    };
    let bound = (vec!["DependsOn s.f@function".to_owned()], None);
    assert_eq!(beside_table("s.f(1)", Some("")), gap);
    assert_eq!(beside_table("s.f()", Some("")), bound);
    assert_eq!(beside_table("s.f(1)", None), bound);
    // 접은 철자와 같은 인용 이름은 내장 함수일 수 있다.
    assert_eq!(
        run("\"lower\"('x'::text)", Some("text"), "other"),
        (vec![], None)
    );
    assert_eq!(run("\"lower\"('x'::text)", Some("text"), "lower"), gap);
}

/// MySQL에는 시퀀스가 없으므로 시퀀스 함수처럼 생긴 문자열도 리터럴이다. MariaDB의 잘린 시퀀스 식은 공백이다.
#[test]
fn a_sequence_call_in_a_mysql_default_depends_on_the_server() {
    let run = |dialect: &str, sequences: bool, data_type: &str, default: &str| {
        let mut orders = table("i");
        orders["columns"][0]["default"] = json!(default);
        orders["columns"][0]["data_type"] = json!(data_type);
        let mut objects = vec![orders];
        if sequences {
            objects.push(sequence("q"));
        }
        let graph = Fixture::new(dialect).schema("s", objects, vec![]).graph();
        let state = graph
            .analysis()
            .get(&VertexId::from_raw("s.i.id"))
            .map(|analysis| analysis.state);
        (edges(&graph, "s.i.id"), state)
    };
    for default in [
        "nextval(manual)",
        "lastval()",
        "setval(q,5)",
        "nextval(manual) + (",
        "NEXT VALUE FOR q",
        "nextval",
    ] {
        assert_eq!(
            run("mysql", false, "varchar(80)", default),
            (vec![], None),
            "{default}"
        );
    }
    for (dialect, sequences) in [("mariadb", false), ("mariadb", true), ("mysql", true)] {
        for data_type in ["varchar(80)", "bigint(20)"] {
            for default in [
                "nextval(s.q) + (",
                "setval(s.q,5) + (",
                "lastval(s.q) + (",
                "setval (`s`.`q`, 5) + (",
            ] {
                assert_eq!(
                    run(dialect, sequences, data_type, default),
                    (vec![], Some(AnalysisState::Unsupported)),
                    "{dialect} {data_type} {default}"
                );
            }
            // 인용한 문자열 안의 이름은 호출이 아니다.
            assert_eq!(
                run(dialect, sequences, data_type, "'nextval(s.q)'"),
                (vec![], None),
                "{dialect} {data_type}"
            );
            if sequences {
                assert_eq!(
                    run(dialect, sequences, data_type, "setval(s.q,5)"),
                    (vec!["UsesSequence s.q".to_owned()], None),
                    "{dialect} {data_type}"
                );
            }
        }
    }
    // 주석이나 문자열 안의 백틱은 인용한 이름이 아니다.
    for default in [
        "lastval() /* ` */",
        "lastval() -- `\n",
        "lastval() # `",
        "lastval() + '`'",
        "nextval(manual) + ( /* `s` */",
    ] {
        assert_eq!(
            run("mysql", false, "varchar(80)", default),
            (vec![], None),
            "{default}"
        );
    }
    // 백틱은 서버가 식을 풀어 쓴 표시라, 시퀀스를 수집하지 못한 문서에서도 식으로 읽는다.
    assert_eq!(
        run("mysql", false, "varchar(80)", "nextval(`s`.`q`)"),
        (vec![], Some(AnalysisState::Partial))
    );
}

/// PL/pgSQL은 `INTO v`를 식의 가운데에도 받는다. DML의 `RETURNING`도 대상만 지우고 뒤의 식을 남긴다.
#[test]
fn an_expression_after_a_returning_target_is_still_read() {
    let run = |statement: &str| {
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                vec![table("audit"), table("actual")],
                vec![
                    overload("f", "integer"),
                    procedure(
                        "p",
                        "plpgsql",
                        &format!("DECLARE v int; w int; BEGIN {statement} END;"),
                    ),
                ],
            )
            .graph();
        (edges(&graph, "s.p"), state(&graph, "s.p"))
    };
    let query = "(SELECT count(*) FROM s.actual)";
    for head in [
        "INSERT INTO s.audit (id) VALUES (1)",
        "UPDATE s.audit SET id = 1",
        "DELETE FROM s.audit",
        "WITH x AS (SELECT 1) INSERT INTO s.audit (id) SELECT 1 FROM x",
    ] {
        for (tail, target) in [("s.f(1)", "Calls s.f(integer)"), (query, "Reads s.actual")] {
            let expected = run(&format!("{head} RETURNING 1 + {tail} INTO v;"));
            assert_eq!(
                expected,
                (
                    vec![target.to_owned(), "Writes s.audit".to_owned()],
                    AnalysisState::Complete
                ),
                "{head} {tail}"
            );
            for statement in [
                format!("{head} RETURNING 1 INTO v + {tail};"),
                format!("{head} RETURNING 1 -- note\n INTO STRICT v -- note\r + {tail};"),
                format!("{head} RETURNING 1, 2 INTO v, w + {tail};"),
            ] {
                assert_eq!(run(&statement), expected, "{statement}");
            }
        }
    }
}

/// 바인딩 인자 끝의 줄 주석이 다음 인자를 삼키지 않는다.
#[test]
fn a_comment_after_a_binding_argument_does_not_hide_the_next_one() {
    for newline in ["\n", "\r", "\r\n"] {
        for note in ["-- note", "/* note */"] {
            let graph = Fixture::new("postgres")
                .schema(
                    "s",
                    vec![table("audit")],
                    vec![
                        overload("f", "integer"),
                        procedure(
                            "p",
                            "plpgsql",
                            &format!("DECLARE v int; BEGIN EXECUTE 'SELECT $1 + $2' INTO v USING 1 {note}{newline}, s.f(1); END;"),
                        ),
                    ],
                )
                .graph();
            assert_eq!(
                edges(&graph, "s.p"),
                ["Calls s.f(integer)"],
                "{note}{newline:?}"
            );
        }
    }
}

/// PostgreSQL의 이름에는 결합 문자와 이모지도 든다. 중간에서 끊으면 다른 변수로 읽힌다.
#[test]
fn postgres_names_keep_every_character_outside_ascii() {
    for name in ["alte\u{301}$x$", "😀", "v\u{200d}w", "é", "가\u{301}"] {
        let graph = plpgsql(&format!(
            "DECLARE {OLD_READ} {name} ALIAS FOR sql_cmd; BEGIN {name} := 'SELECT count(*) FROM s.actual'; EXECUTE sql_cmd; END;"
        ));
        assert_eq!(edges(&graph, "s.p"), ["Reads s.actual"], "{name}");
        // ASCII 밖 이름의 변수는 값을 추적하지 않으므로 공백으로 남는다.
        let graph = plpgsql(&format!(
            "DECLARE {name} text := 'SELECT count(*) FROM s.actual'; BEGIN EXECUTE {name} || ' WHERE id = 1'; END;"
        ));
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{name}");
        for statement in [
            format!("SELECT 1 INTO {name} + s.f(1);"),
            format!("INSERT INTO s.audit (id) VALUES (1) RETURNING 1 INTO {name} + s.f(1);"),
        ] {
            let graph = Fixture::new("postgres")
                .schema(
                    "s",
                    vec![table("audit")],
                    vec![
                        overload("f", "integer"),
                        procedure(
                            "p",
                            "plpgsql",
                            &format!("DECLARE {name} int; BEGIN {statement} END;"),
                        ),
                    ],
                )
                .graph();
            let found = edges(&graph, "s.p");
            assert!(
                found.contains(&"Calls s.f(integer)".to_owned()),
                "{statement}: {found:?}"
            );
            assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{statement}");
        }
    }
}

/// `INTO`의 대상을 읽지 못하면 잘라 낸 SQL을 완전한 분석으로 내지 않고, 추적하던 값도 버린다.
#[test]
fn an_unreadable_into_target_leaves_the_routine_partial() {
    for statement in [
        "SELECT 1 INTO ?v + s.f(1);",
        "INSERT INTO s.actual (id) VALUES (1) RETURNING 1 INTO ?v + s.f(1);",
    ] {
        let graph = plpgsql(&format!(
            "DECLARE {OLD_READ} BEGIN {statement} EXECUTE sql_cmd; END;"
        ));
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{statement}");
        assert!(
            !edges(&graph, "s.p").contains(&"Reads s.audit".to_owned()),
            "{statement}"
        );
    }
}

/// `[이름]`은 SQL Server와 SQLite에서만 인용이다. 다른 방언의 `[`는 배열이라 뒤 문장을 삼키면 안 된다.
#[test]
fn square_brackets_quote_names_only_in_sql_server_and_sqlite() {
    for declaration in [
        "x int[][] := ARRAY[[1]];",
        "x int[][] := ARRAY[[1, 2], [3, 4]]; y int := x[1][x[1][1]];",
        "x text[] := ARRAY['[', ']]'];",
    ] {
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                vec![table("actual")],
                vec![json!({
                    "name": "p", "kind": "function", "language": "plpgsql",
                    "signature": "OUT v integer",
                    "body": format!("DECLARE {declaration} BEGIN SELECT id INTO v FROM s.actual; END;")
                })],
            )
            .graph();
        let owner = "s.p(OUT v integer)";
        assert_eq!(edges(&graph, owner), ["Reads s.actual"], "{declaration}");
        assert_eq!(
            state(&graph, owner),
            AnalysisState::Complete,
            "{declaration}"
        );
    }
    // 대괄호 안의 쉼표와 키워드는 절을 나누지 않는다.
    let graph = plpgsql(
        "DECLARE v int; BEGIN EXECUTE 'SELECT $1' INTO v USING ARRAY[1, 2]; SELECT (ARRAY[id, 2])[1] INTO v FROM s.actual; END;",
    );
    assert_eq!(edges(&graph, "s.p"), ["Reads s.actual"]);
    // SQL Server의 이름 안에 든 `;`와 `]]`는 여전히 이름의 일부다.
    let graph = body(
        "sqlserver",
        "s",
        &["a;b]c", "actual"],
        "p",
        "CREATE PROCEDURE s.p AS BEGIN DELETE FROM s.[a;b]]c]; SELECT id FROM s.actual; END",
    );
    assert_eq!(edges(&graph, "s.p"), ["Reads s.actual", "Writes s.a;b]c"]);
}

/// 대입 대상의 첨자도 실행할 때 평가하는 식이다.
#[test]
fn subscripts_of_an_assignment_target_are_read() {
    let run = |statement: &str| {
        let graph = Fixture::new("postgres")
            .schema(
                "s",
                vec![table("actual")],
                vec![
                    overload("f", "integer"),
                    procedure(
                        "p",
                        "plpgsql",
                        &format!("DECLARE v int[]; m int[][]; BEGIN {statement} END;"),
                    ),
                ],
            )
            .graph();
        (edges(&graph, "s.p"), state(&graph, "s.p"))
    };
    let call = "Calls s.f(integer)".to_owned();
    let read = "Reads s.actual".to_owned();
    for (statement, expected) in [
        ("v[s.f(1)] := 22;", vec![call.clone()]),
        ("v[s.f(1)] = 22;", vec![call.clone()]),
        ("v [ s.f(1) ] := 22;", vec![call.clone()]),
        ("v[(ARRAY[1, s.f(1)])[2]] := 22;", vec![call.clone()]),
        ("v[1:s.f(1)::int] := ARRAY[22];", vec![call.clone()]),
        (
            "v[(SELECT id FROM s.actual LIMIT 1)] := 22;",
            vec![read.clone()],
        ),
        (
            "m[(SELECT id FROM s.actual)][s.f(1)] := 22;",
            vec![call, read],
        ),
        ("v[1] := 22; v[v[1] + 1] := 3;", vec![]),
    ] {
        assert_eq!(
            run(statement),
            (expected, AnalysisState::Complete),
            "{statement}"
        );
    }
    for statement in ["v[s.f(1] := 22;", "v[(SELECT FROM WHERE)] := 22;"] {
        assert_eq!(run(statement).1, AnalysisState::Partial, "{statement}");
    }
    // PL/SQL은 컬렉션의 첨자를 괄호로 적는다.
    let graph = body(
        "oracle",
        "S",
        &["T"],
        "P",
        "BEGIN V((SELECT ID FROM T)) := 1; END;",
    );
    assert_eq!(edges(&graph, "S.P"), ["Reads S.T"]);
}

/// `search_path`를 선언한 PL/pgSQL 함수 `s.p`가 `routines`가 있는 스키마들에서 부르는 대상.
fn calls_through(path: &str, statement: &str, routines: &[(&str, Value)]) -> Graph {
    let body = format!(
        "CREATE FUNCTION s.p() RETURNS void LANGUAGE plpgsql SET search_path = {path} AS $$ BEGIN {statement}; END $$"
    );
    let mut fixture =
        Fixture::new("postgres").schema("s", vec![], vec![procedure("p", "plpgsql", &body)]);
    let mut names: Vec<&str> = routines.iter().map(|(schema, _)| *schema).collect();
    names.dedup();
    for name in names {
        let owned = routines.iter().filter(|(schema, _)| *schema == name);
        fixture = fixture.schema(
            name,
            vec![],
            owned.map(|(_, routine)| routine.clone()).collect(),
        );
    }
    fixture.graph()
}

fn signed(name: &str, signature: Option<&str>) -> Value {
    let mut value = function(name, "SELECT 1");
    if let Some(signature) = signature {
        value["signature"] = json!(signature);
    }
    value
}

/// 뷰를 만든 세션의 경로는 문서에 없다. 소유 스키마의 함수가 인자 수로 걸러져도 다른 스키마의 오버로드는 남는다.
#[test]
fn a_view_collects_overloads_from_every_schema() {
    let run = |body: &str, app: Value, public: Value| {
        Fixture::new("postgres")
            .schema("app", vec![view("items_b", body)], vec![app])
            .schema("public", vec![], vec![public])
            .graph()
    };
    let graph = run(
        "SELECT lower(1) AS id",
        signed("lower", Some("")),
        signed("lower", Some("integer")),
    );
    assert!(edges(&graph, "app.items_b").is_empty());
    assert_eq!(candidates(&graph, "app.items_b"), ["public.lower(integer)"]);
    assert_eq!(state(&graph, "app.items_b"), AnalysisState::Partial);
    // 내장 함수가 아닌 이름도 같다.
    let calc = |app: &str, public: &str| {
        run(
            "SELECT calc(1) AS id",
            signed("calc", Some(app)),
            signed("calc", Some(public)),
        )
    };
    let graph = calc("", "integer");
    assert_eq!(edges(&graph, "app.items_b"), ["Calls public.calc(integer)"]);
    assert_eq!(state(&graph, "app.items_b"), AnalysisState::Complete);
    let graph = calc("integer", "bigint");
    assert!(edges(&graph, "app.items_b").is_empty());
    assert_eq!(
        candidates(&graph, "app.items_b"),
        ["app.calc(integer)", "public.calc(bigint)"]
    );
    let graph = calc("", "");
    assert!(edges(&graph, "app.items_b").is_empty());
    assert!(candidates(&graph, "app.items_b").is_empty());
    assert_eq!(state(&graph, "app.items_b"), AnalysisState::Partial);
}

/// 시그니처를 모르는 함수는 인자 없는 함수와 같다고 증명되지 않아 서로를 가리지 않는다.
#[test]
fn an_unknown_signature_neither_hides_nor_is_hidden() {
    for (a, b) in [(Some(""), None), (None, Some("")), (None, None)] {
        let graph = calls_through(
            "a, b, pg_catalog",
            "PERFORM lower()",
            &[("a", signed("lower", a)), ("b", signed("lower", b))],
        );
        assert_eq!(
            candidates(&graph, "s.p"),
            ["a.lower", "b.lower"],
            "{a:?} {b:?}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    }
    let graph = calls_through(
        "a, b, pg_catalog",
        "PERFORM lower(1)",
        &[
            ("a", signed("lower", Some(""))),
            ("b", signed("lower", None)),
        ],
    );
    assert_eq!(candidates(&graph, "s.p"), ["b.lower"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    // 둘 다 인자가 없다고 밝혔으면 앞 스키마가 가린다.
    for (signature, call, target) in [
        ("", "calc()", "Calls a.calc"),
        ("integer", "calc(1)", "Calls a.calc(integer)"),
    ] {
        let graph = calls_through(
            "a, b",
            &format!("PERFORM {call}"),
            &[
                ("a", signed("calc", Some(signature))),
                ("b", signed("calc", Some(signature))),
            ],
        );
        assert_eq!(edges(&graph, "s.p"), [target]);
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
    }
}

/// `agg(*)`는 인자 없는 집계를 부른다. `agg(식)`은 인자 하나다.
#[test]
fn a_star_argument_calls_the_aggregate_without_parameters() {
    let zero = [("app", signed("count", Some("")))];
    let graph = calls_through("app, pg_catalog", "PERFORM count(*)", &zero);
    assert_eq!(candidates(&graph, "s.p"), ["app.count"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    let graph = calls_through("app, pg_catalog", "PERFORM count(1)", &zero);
    assert!(candidates(&graph, "s.p").is_empty());
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);

    let tally = [
        ("app", signed("tally", Some(""))),
        ("app", signed("tally", Some("integer"))),
    ];
    let graph = calls_through("app", "PERFORM tally(1), app.tally(1)", &tally);
    assert_eq!(edges(&graph, "s.p"), ["Calls app.tally(integer)"]);
    let graph = calls_through("app", "PERFORM app.tally(*)", &tally[..1]);
    assert_eq!(edges(&graph, "s.p"), ["Calls app.tally"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);

    let graph = Fixture::new("postgres")
        .schema(
            "app",
            vec![table("t"), view("v", "SELECT count(*) AS id FROM app.t")],
            vec![signed("count", Some(""))],
        )
        .graph();
    assert_eq!(candidates(&graph, "app.v"), ["app.count"]);
}

/// 스키마로 한정한 호출도 인자 수를 받지 못하는 함수에 잇지 않는다.
#[test]
fn a_call_no_overload_can_take_is_unresolved() {
    let only = |name: &str| [("app", signed(name, Some("")))];
    for (name, call) in [
        ("lower", "app.lower(1, 2)"),
        ("lower", "lower(1, 2)"),
        ("calc", "app.calc(1, 2)"),
        ("calc", "calc(1, 2)"),
    ] {
        let graph = calls_through("app", &format!("PERFORM {call}"), &only(name));
        assert!(edges(&graph, "s.p").is_empty(), "{call}");
        assert!(candidates(&graph, "s.p").is_empty(), "{call}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{call}");
    }
    let graph = calls_through("app", "PERFORM app.calc()", &only("calc"));
    assert_eq!(edges(&graph, "s.p"), ["Calls app.calc"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
    // 기본값이 있을 수 있는 매개변수는 생략할 수 있고, 프로시저의 OUT 자리는 호출에 적는다.
    let graph = calls_through(
        "app",
        "PERFORM app.calc(1)",
        &[("app", signed("calc", Some("integer, integer")))],
    );
    assert_eq!(edges(&graph, "s.p"), ["Calls app.calc(integer, integer)"]);
    let mut out = procedure("save", "sql", "SELECT 1");
    out["signature"] = json!("IN a integer, OUT b integer");
    let graph = calls_through("app", "CALL app.save(1, NULL)", &[("app", out)]);
    assert_eq!(
        edges(&graph, "s.p"),
        ["Calls app.save(IN a integer, OUT b integer)"]
    );
}

/// PostgreSQL의 공백은 ASCII뿐이다. 이름 끝의 U+00A0을 잘라 내면 다른 변수가 된다.
#[test]
fn a_no_break_space_stays_part_of_a_postgres_name() {
    let run = |alias: &str, target: &str| {
        let body = format!(
            "CREATE PROCEDURE s.p() LANGUAGE plpgsql AS $$ DECLARE sql_cmd text := 'UPDATE s.audit SET id = 1'; {alias} ALIAS FOR sql_cmd; BEGIN {target} := 'SELECT id FROM s.orders'; EXECUTE sql_cmd; END $$"
        );
        Fixture::new("postgres")
            .schema(
                "s",
                vec![table("audit"), table("orders")],
                vec![procedure("p", "plpgsql", &body)],
            )
            .graph()
    };
    for (alias, target) in [
        ("\"alt\u{a0}\"", "alt\u{a0}"),
        ("alt\u{a0}", "\"alt\u{a0}\""),
        ("\"\u{a0}alt\"", "\u{a0}alt"),
    ] {
        // 별칭으로 넣은 새 값이 원래 변수에 보인다.
        let graph = run(alias, target);
        assert_eq!(
            edges(&graph, "s.p"),
            ["Reads s.orders"],
            "{alias:?} {target:?}"
        );
    }
    // U+00A0이 붙은 이름은 `alt`와 다른 변수다.
    let graph = run("alt", "alt\u{a0}");
    assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"]);
}

/// 몸체 `statement`가 닿는 대상. `s.f(integer)`, 커서 `c`, 테이블 `orders`·`audit`가 있다.
fn loop_body(statement: &str) -> Graph {
    let body = format!(
        "CREATE PROCEDURE s.p() LANGUAGE plpgsql AS $$ DECLARE c CURSOR (p integer) FOR SELECT p; r record; i integer; BEGIN {statement} END $$"
    );
    let named = |name: &str| signed(name, Some("integer"));
    Fixture::new("postgres")
        .schema(
            "s",
            vec![table("orders"), table("audit")],
            vec![
                named("f"),
                named("g"),
                named("h"),
                procedure("p", "plpgsql", &body),
            ],
        )
        .graph()
}

#[test]
fn every_kind_of_for_loop_source_is_read() {
    for (statement, expected) in [
        (
            "FOR r IN DELETE FROM s.orders WHERE id = 1 RETURNING id LOOP NULL; END LOOP;",
            vec!["Writes s.orders"],
        ),
        (
            "FOR r IN UPDATE s.orders SET id = s.f(1) RETURNING id LOOP NULL; END LOOP;",
            vec!["Calls s.f(integer)", "Writes s.orders"],
        ),
        (
            "FOR r IN INSERT INTO s.audit (id) SELECT id FROM s.orders RETURNING id LOOP NULL; END LOOP;",
            vec!["Reads s.orders", "Writes s.audit"],
        ),
        (
            "FOR r IN VALUES (s.f(1)) LOOP NULL; END LOOP;",
            vec!["Calls s.f(integer)"],
        ),
        (
            "FOR i IN s.f(1) .. s.g(2) BY s.h(3) LOOP NULL; END LOOP;",
            vec!["Calls s.f(integer)", "Calls s.g(integer)", "Calls s.h(integer)"],
        ),
        (
            "FOR i IN REVERSE (SELECT max(id) FROM s.orders)..s.f(1) LOOP NULL; END LOOP;",
            vec!["Calls s.f(integer)", "Reads s.orders"],
        ),
        (
            "FOR r IN c(p := s.f(1)) LOOP NULL; END LOOP;",
            vec!["Calls s.f(integer)"],
        ),
        (
            "FOREACH i IN ARRAY ARRAY[s.f(1)] LOOP DELETE FROM s.audit; END LOOP;",
            vec!["Calls s.f(integer)", "Writes s.audit"],
        ),
        ("FOR i IN 1..10 LOOP NULL; END LOOP;", vec![]),
        ("FOR r IN c LOOP NULL; END LOOP;", vec![]),
    ] {
        let graph = loop_body(statement);
        assert_eq!(edges(&graph, "s.p"), expected, "{statement}");
        assert_eq!(
            state(&graph, "s.p"),
            AnalysisState::Complete,
            "{statement}"
        );
    }
    // MERGE의 대상과 원천도 남는다.
    let graph = loop_body(
        "FOR r IN MERGE INTO s.audit a USING s.orders o ON a.id = o.id WHEN MATCHED THEN DELETE RETURNING a.id LOOP NULL; END LOOP;",
    );
    let found = edges(&graph, "s.p");
    assert!(
        found.contains(&"Writes s.audit".to_owned())
            || state(&graph, "s.p") == AnalysisState::Partial,
        "{found:?}"
    );
    for unread in [
        "FOR r IN DELETE FROM WHERE RETURNING id LOOP NULL; END LOOP;",
        "FOR i IN 1.. LOOP NULL; END LOOP;",
        "FOR i IN s.f( .. 2 LOOP NULL; END LOOP;",
        "FOR r IN c s.f(1) LOOP NULL; END LOOP;",
    ] {
        let graph = loop_body(unread);
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{unread}");
    }
}

#[test]
fn expressions_of_case_raise_and_open_are_read() {
    for (statement, expected) in [
        (
            "CASE s.f(1) WHEN s.g(2), 3 THEN NULL; WHEN s.h(4) THEN NULL; ELSE NULL; END CASE;",
            vec![
                "Calls s.f(integer)",
                "Calls s.g(integer)",
                "Calls s.h(integer)",
            ],
        ),
        (
            "CASE CASE WHEN true THEN s.f(1) END WHEN 1 THEN DELETE FROM s.audit; END CASE;",
            vec!["Calls s.f(integer)", "Writes s.audit"],
        ),
        (
            "IF CASE WHEN true THEN s.f(1) ELSE 2 END = 1 THEN DELETE FROM s.audit; END IF;",
            vec!["Calls s.f(integer)", "Writes s.audit"],
        ),
        (
            "RAISE NOTICE 'a, (%) %', s.f(1), (SELECT max(id) FROM s.orders);",
            vec!["Calls s.f(integer)", "Reads s.orders"],
        ),
        (
            "RAISE EXCEPTION '%', s.f(1) USING HINT = s.g(2), DETAIL := s.h(3);",
            vec![
                "Calls s.f(integer)",
                "Calls s.g(integer)",
                "Calls s.h(integer)",
            ],
        ),
        ("RAISE USING MESSAGE = s.f(1);", vec!["Calls s.f(integer)"]),
        (
            "RAISE unique_violation USING MESSAGE = s.f(1);",
            vec!["Calls s.f(integer)"],
        ),
        ("RAISE NOTICE 'using (x)';", vec![]),
        ("OPEN c(s.f(1));", vec!["Calls s.f(integer)"]),
        ("OPEN c(p := s.f(1));", vec!["Calls s.f(integer)"]),
        ("OPEN c(p => s.f(1));", vec!["Calls s.f(integer)"]),
        (
            "OPEN c(1); FETCH ABSOLUTE s.f(1) FROM c INTO i;",
            vec!["Calls s.f(integer)"],
        ),
        (
            "OPEN c FOR DELETE FROM s.orders RETURNING id;",
            vec!["Writes s.orders"],
        ),
    ] {
        let graph = loop_body(statement);
        assert_eq!(edges(&graph, "s.p"), expected, "{statement}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{statement}");
    }
    for unread in [
        "CASE s.f( WHEN 1 THEN NULL; END CASE;",
        "RAISE NOTICE '%', s.f(;",
        "RAISE EXCEPTION USING s.f(1);",
        "OPEN c(s.f(1)) s.g(2);",
    ] {
        let graph = loop_body(unread);
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{unread}");
    }
}

/// `#`이 임시 테이블을 뜻하는 것은 SQL Server뿐이다.
#[test]
fn a_hash_name_is_a_permanent_table_outside_sql_server() {
    let run = |sql: &str| {
        Fixture::new("postgres")
            .schema(
                "s",
                vec![table("#perm"), table("orders")],
                vec![procedure("p", "plpgsql", sql)],
            )
            .graph()
    };
    for (statement, expected) in [
        ("DROP TABLE \"#perm\";", vec!["Writes s.#perm"]),
        (
            "ALTER TABLE s.\"#perm\" ADD COLUMN extra integer;",
            vec!["Writes s.#perm"],
        ),
        (
            "CREATE TABLE \"#perm\" (id integer); INSERT INTO s.orders (id) SELECT id FROM \"#perm\";",
            vec!["Reads s.#perm", "Writes s.#perm", "Writes s.orders"],
        ),
    ] {
        let graph = run(&format!("BEGIN {statement} END"));
        assert_eq!(edges(&graph, "s.p"), expected, "{statement}");
    }
    let graph = body(
        "sqlserver",
        "dbo",
        &["#perm", "orders"],
        "p",
        "CREATE PROCEDURE p AS BEGIN CREATE TABLE #perm (id int); INSERT INTO orders (id) SELECT id FROM #perm; DROP TABLE #perm; END",
    );
    let found = edges(&graph, "dbo.p");
    assert!(found.contains(&"Writes dbo.orders".to_owned()), "{found:?}");
    assert!(!found.contains(&"Writes dbo.#perm".to_owned()), "{found:?}");
}

/// 인자 수를 받지 못하는 함수는 DEFAULT가 부를 수 없으므로 후보로도 남기지 않는다.
#[test]
fn a_default_no_function_can_take_has_no_candidates() {
    for default in ["app.calc_total(1)", "calc_total(1)"] {
        let mut owner = table("t");
        owner["columns"][0]["default"] = json!(default);
        let graph = Fixture::new("postgres")
            .schema("app", vec![owner], vec![signed("calc_total", Some(""))])
            .graph();
        assert!(edges(&graph, "app.t.id").is_empty(), "{default}");
        assert!(candidates(&graph, "app.t.id").is_empty(), "{default}");
        assert_eq!(
            state(&graph, "app.t.id"),
            AnalysisState::Partial,
            "{default}"
        );
    }
}

/// 어느 방언의 어떤 글자도 추출기를 멈추게 하지 않는다. 진행하지 못하면 이 테스트가 끝나지 않는다.
#[test]
fn no_character_stops_the_extractor() {
    let statements = [
        "IF 1 {c} 2 = 3 THEN INSERT INTO s.audit (id) VALUES (1); END IF;",
        "IF 1 {c}2 = 3 THEN INSERT INTO s.audit (id) VALUES (1); END IF;",
        "WHILE a{c}b LOOP DELETE FROM s.audit; END LOOP;",
        "FOR i IN 1 {c} 2 .. 3 BY {c} 1 LOOP DELETE FROM s.audit; END LOOP;",
        "CASE {c} WHEN {c} THEN DELETE FROM s.audit; END CASE;",
        "FETCH {c} FROM c INTO v;",
        "RAISE NOTICE '%', 1 {c} 2 USING {c} = 1;",
        "EXIT WHEN {c} 1;",
        "{c} DELETE FROM s.audit",
        "EXEC {c} p {c} DELETE FROM s.audit",
        "END {c} DELETE FROM s.audit",
    ];
    for dialect in [
        "postgres",
        "oracle",
        "sqlserver",
        "mysql",
        "mariadb",
        "sqlite",
        "db2",
        "informix",
        "h2",
    ] {
        for statement in statements {
            for character in (1u8..128)
                .map(char::from)
                .chain(['\u{a0}', '한', '\u{301}'])
            {
                let sql = format!(
                    "DECLARE v integer; BEGIN {} END;",
                    statement.replace("{c}", &character.to_string())
                );
                let graph = Fixture::new(dialect)
                    .schema(
                        "s",
                        vec![table("audit")],
                        vec![procedure("p", "plpgsql", &sql)],
                    )
                    .graph();
                assert!(
                    graph.analysis().contains_key(&VertexId::from_raw("s.p")),
                    "{dialect} {sql:?}"
                );
            }
        }
    }
}

/// `#`은 PostgreSQL에서 XOR 연산자다. 조건을 끝까지 읽고 갈래의 쓰기를 남긴다.
#[test]
fn a_hash_operator_in_a_condition_keeps_the_branch() {
    for statement in [
        "IF 1 # 2 = 3 THEN INSERT INTO s.audit (id) VALUES (1); END IF;",
        "IF 1#2 = 3 THEN INSERT INTO s.audit (id) VALUES (1); END IF;",
        "WHILE i # 1 = 0 LOOP INSERT INTO s.audit (id) VALUES (1); END LOOP;",
        "FOR i IN 1 # 2 .. 5 LOOP INSERT INTO s.audit (id) VALUES (1); END LOOP;",
        "CASE i # 1 WHEN 1 # 0 THEN INSERT INTO s.audit (id) VALUES (1); END CASE;",
    ] {
        let graph = loop_body(statement);
        assert_eq!(edges(&graph, "s.p"), ["Writes s.audit"], "{statement}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{statement}");
    }
}

/// 앞 스키마의 함수는 이 호출을 받을 수 있을 때만 같은 시그니처의 뒤 함수를 가린다. 기본값은 문서에 없다.
#[test]
fn an_uncallable_overload_does_not_hide_a_later_schema() {
    let signature = "integer, integer";
    let run = |call: &str, signature: &str| {
        calls_through(
            "a, b, pg_catalog",
            &format!("PERFORM {call}"),
            &[
                ("a", signed("calc_total", Some(signature))),
                ("b", signed("calc_total", Some(signature))),
            ],
        )
    };
    let graph = run("calc_total(1)", signature);
    assert!(edges(&graph, "s.p").is_empty());
    assert_eq!(
        candidates(&graph, "s.p"),
        [
            "a.calc_total(integer, integer)",
            "b.calc_total(integer, integer)"
        ]
    );
    assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
    for (call, signature) in [
        ("calc_total(1, 2)", signature),
        ("calc_total(1, 2, 3)", "integer, VARIADIC integer[]"),
        ("calc_total()", ""),
    ] {
        let graph = run(call, signature);
        let target = match signature {
            "" => "Calls a.calc_total".to_owned(),
            _ => format!("Calls a.calc_total({signature})"),
        };
        assert_eq!(edges(&graph, "s.p"), [target], "{call}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{call}");
    }
    // 내장 함수와 이름이 같은 호출과 SQL 문장 안의 호출도 같은 규칙이다.
    for statement in [
        "PERFORM generate_series(1)",
        "INSERT INTO b.log (id) SELECT generate_series(1)",
    ] {
        let overload = || signed("generate_series", Some(signature));
        let graph = calls_through(
            "a, b, pg_catalog",
            statement,
            &[("a", overload()), ("b", overload())],
        );
        assert_eq!(
            candidates(&graph, "s.p"),
            [
                "a.generate_series(integer, integer)",
                "b.generate_series(integer, integer)"
            ],
            "{statement}"
        );
    }
}

/// `FETCH`·`MOVE`의 행 수는 방향 단어가 없어도 실행되는 식이다.
#[test]
fn a_cursor_count_without_a_direction_word_is_read() {
    for statement in [
        "MOVE (s.f(1)) FROM c;",
        "MOVE s.f(1) IN c;",
        "MOVE /* c */ (s.f(1)) FROM c;",
        "FETCH (s.f(1)) FROM c INTO i;",
        "FETCH ABSOLUTE s.f(1) FROM c INTO i;",
        "MOVE RELATIVE -s.f(1) IN c;",
        "MOVE FORWARD (s.f(1)) FROM c;",
    ] {
        let graph = loop_body(statement);
        assert_eq!(edges(&graph, "s.p"), ["Calls s.f(integer)"], "{statement}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{statement}");
    }
    for statement in [
        "FETCH c INTO i;",
        "FETCH NEXT FROM c INTO i;",
        "MOVE LAST IN c;",
        "MOVE 2 FROM c;",
    ] {
        let graph = loop_body(statement);
        assert!(edges(&graph, "s.p").is_empty(), "{statement}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{statement}");
    }
    // 읽지 못한 식은 조용히 지나가지 않는다.
    for statement in ["MOVE (s.f(1)) c;", "MOVE (s.f(1) +) FROM c;"] {
        assert_eq!(
            state(&loop_body(statement), "s.p"),
            AnalysisState::Partial,
            "{statement}"
        );
    }
}

/// 선언부에서는 변수 이름이 어떤 문장의 머리와 같아도 선언이다.
#[test]
fn a_variable_named_like_a_statement_keeps_its_default() {
    let names = [
        "print",
        "exec",
        "execute",
        "open",
        "call",
        "set",
        "return",
        "raise",
        "fetch",
        "move",
        "close",
        "get",
        "perform",
        "insert",
        "update",
        "delete",
        "exit",
        "throw",
        "waitfor",
        "if",
        "loop",
        "cursor",
        "is",
        "procedure",
        "function",
        "commit",
        "define",
        "end_",
        "do",
    ];
    for name in names {
        for declaration in [
            format!("{name} integer := s.f(1);"),
            format!("{name} CONSTANT integer NOT NULL DEFAULT s.f(1);"),
            format!("{name} integer = s.f(1);"),
            format!("<<b>> DECLARE a integer; {name} integer := s.f(1);"),
        ] {
            let body = format!(
                "CREATE PROCEDURE s.p() LANGUAGE plpgsql AS $$ DECLARE {declaration} BEGIN DELETE FROM s.audit; END $$"
            );
            let graph = Fixture::new("postgres")
                .schema(
                    "s",
                    vec![table("audit")],
                    vec![
                        signed("f", Some("integer")),
                        procedure("p", "plpgsql", &body),
                    ],
                )
                .graph();
            assert_eq!(
                edges(&graph, "s.p"),
                ["Calls s.f(integer)", "Writes s.audit"],
                "{declaration}"
            );
            assert_eq!(
                state(&graph, "s.p"),
                AnalysisState::Complete,
                "{declaration}"
            );
        }
    }
    // `PRINT`는 T-SQL에서만 문장이다.
    let oracle =
        Fixture::new("oracle")
            .schema(
                "APP",
                vec![table("AUDIT")],
                vec![
                procedure("PRINT", "sql", "PROCEDURE PRINT(X NUMBER) IS BEGIN NULL; END;"),
                function("F", "FUNCTION F(X NUMBER) RETURN NUMBER IS BEGIN RETURN 1; END;"),
                procedure(
                    "P",
                    "plsql",
                    "PROCEDURE P IS open NUMBER := f(1); BEGIN print(1); DELETE FROM audit; END;",
                ),
            ],
            )
            .graph();
    assert_eq!(
        edges(&oracle, "APP.P"),
        ["Calls APP.F", "Calls APP.PRINT", "Writes APP.AUDIT"]
    );
}

/// 서버가 돌려준 뷰 정의에서 한정하지 않은 이름은 어느 수집 스키마의 것일 수 있다.
#[test]
fn a_view_looks_for_relations_and_sequences_in_every_schema() {
    let run = |body: &str, app: Vec<Value>, public: Vec<Value>, other: Vec<Value>| {
        let mut objects = vec![view("v", body)];
        objects.extend(app);
        Fixture::new("postgres")
            .schema("app", objects, vec![])
            .schema("public", public, vec![])
            .schema("other", other, vec![])
            .graph()
    };
    let next = "SELECT nextval('items'::regclass) AS id";
    let read = "SELECT id FROM items";
    for (body, target, kind) in [
        (read, table("items"), "Reads"),
        (next, sequence("items"), "UsesSequence"),
    ] {
        // 한 스키마에만 있으면 그것이다.
        let graph = run(body, vec![], vec![target.clone()], vec![]);
        assert_eq!(
            edges(&graph, "app.v"),
            [format!("{kind} public.items")],
            "{body}"
        );
        assert_eq!(state(&graph, "app.v"), AnalysisState::Complete, "{body}");
        // 둘 이상이면 소유 스키마의 것이라고 추측하지 않는다.
        let graph = run(body, vec![target.clone()], vec![target], vec![]);
        assert!(edges(&graph, "app.v").is_empty(), "{body}");
        assert_eq!(
            candidates(&graph, "app.v"),
            ["app.items", "public.items"],
            "{body}"
        );
        assert_eq!(state(&graph, "app.v"), AnalysisState::Partial, "{body}");
    }
    // 스키마를 적었으면 그 스키마만 본다.
    let graph = run(
        "SELECT id FROM public.items",
        vec![table("items")],
        vec![table("items")],
        vec![],
    );
    assert_eq!(edges(&graph, "app.v"), ["Reads public.items"]);
    // 뷰는 이름이 같은 다른 스키마의 관계를 읽는다. 자신은 후보가 아니다.
    let same = |other: Vec<Value>| run("SELECT id FROM v", vec![], vec![table("v")], other);
    let graph = same(vec![]);
    assert_eq!(edges(&graph, "app.v"), ["Reads public.v"]);
    assert_eq!(state(&graph, "app.v"), AnalysisState::Complete);
    assert_eq!(
        candidates(&same(vec![table("v")]), "app.v"),
        ["other.v", "public.v"]
    );
}

/// 가져온 쿼리는 설정한 스키마에서 이름을 찾는다. 다른 스키마의 같은 이름은 후보가 아니다.
#[test]
fn an_imported_query_resolves_in_its_configured_schema() {
    let run = |sql: &str, app: bool| {
        let objects = || vec![table("items"), sequence("items_seq")];
        let routines = || {
            vec![
                signed("calc", Some("integer")),
                signed("lower", Some("integer")),
            ]
        };
        let mut query = function("q", sql);
        query["kind"] = json!("query");
        let mut owned = vec![query];
        if app {
            owned.extend(routines());
        }
        let mut fixture = Fixture::new("postgres")
            .schema("app", if app { objects() } else { vec![] }, owned)
            .schema("public", objects(), routines());
        fixture.document["version"] = json!(2);
        fixture.document.as_object_mut().unwrap().remove("reader");
        fixture.document["producer"] = json!({"name": "soundness-test", "version": "1"});
        fixture.document["required_features"] = json!(["external-queries-v1"]);
        fixture.graph()
    };
    for (sql, target) in [
        ("SELECT id FROM items", "Reads app.items"),
        (
            "SELECT nextval('items_seq'::regclass)",
            "UsesSequence app.items_seq",
        ),
        ("SELECT calc(1)", "Calls app.calc(integer)"),
        ("DELETE FROM items", "Writes app.items"),
    ] {
        let graph = run(sql, true);
        assert_eq!(edges(&graph, "app.q"), [target], "{sql}");
        assert_eq!(state(&graph, "app.q"), AnalysisState::Complete, "{sql}");
        let graph = run(sql, false);
        assert!(edges(&graph, "app.q").is_empty(), "{sql}");
        assert!(candidates(&graph, "app.q").is_empty(), "{sql}");
        assert_eq!(state(&graph, "app.q"), AnalysisState::Partial, "{sql}");
    }
    for sql in ["SELECT lower(1)", "UPDATE items SET id = lower(1)"] {
        assert_eq!(
            candidates(&run(sql, true), "app.q"),
            ["app.lower(integer)"],
            "{sql}"
        );
    }
}

/// `IN` 뒤와 다른 키워드 뒤의 주석은 질의를 가리지 않는다.
#[test]
fn a_comment_before_a_loop_source_does_not_hide_it() {
    for source in [
        "/* c */ EXECUTE 'SELECT id FROM s.orders'",
        "-- c\n EXECUTE 'SELECT id FROM s.orders'",
        "/* c */ EXECUTE ('SELECT id FROM s.orders')",
        "EXECUTE /* c */ ('SELECT id ' || 'FROM s.orders')",
        "/* c */ (SELECT id FROM s.orders)",
        "(/* c */ SELECT id FROM s.orders)",
        "-- c\n SELECT id FROM s.orders",
        "/* a */ -- b\n /* c */ WITH x AS (SELECT id FROM s.orders) SELECT id FROM x",
    ] {
        let graph = loop_body(&format!("FOR r IN {source} LOOP NULL; END LOOP;"));
        assert_eq!(edges(&graph, "s.p"), ["Reads s.orders"], "{source}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{source}");
    }
    for statement in [
        "RETURN /* c */ QUERY /* c */ SELECT id FROM s.orders;",
        "RETURN QUERY /* c */ EXECUTE 'SELECT id FROM s.orders';",
        "OPEN r FOR /* c */ SELECT id FROM s.orders;",
        "OPEN r FOR -- c\n EXECUTE 'SELECT id FROM s.orders';",
        "FOREACH i IN /* c */ ARRAY (SELECT array_agg(id) FROM s.orders) LOOP NULL; END LOOP;",
        "LOOP DELETE FROM s.orders; END /* c */ LOOP;",
    ] {
        let graph = loop_body(statement);
        let kind = if statement.contains("DELETE") {
            "Writes"
        } else {
            "Reads"
        };
        assert_eq!(
            edges(&graph, "s.p"),
            [format!("{kind} s.orders")],
            "{statement}"
        );
        assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{statement}");
    }
    let unread = loop_body("FOR r IN /* c */ + 1 LOOP NULL; END LOOP;");
    assert_eq!(state(&unread, "s.p"), AnalysisState::Partial);
}

/// `()`로 적은 시그니처도 인자가 없다는 뜻이다.
#[test]
fn a_parenthesized_empty_signature_takes_no_arguments() {
    for signature in ["", " ", "()", "( )", " ( ) "] {
        let run = |call: &str| {
            calls_through(
                "a, pg_catalog",
                &format!("PERFORM {call}"),
                &[("a", signed("calc_total", Some(signature)))],
            )
        };
        let graph = run("a.calc_total()");
        assert_eq!(
            edges(&graph, "s.p"),
            ["Calls a.calc_total"],
            "{signature:?}"
        );
        for call in ["a.calc_total(1)", "calc_total(1)"] {
            let graph = run(call);
            assert!(edges(&graph, "s.p").is_empty(), "{signature:?} {call}");
            assert!(candidates(&graph, "s.p").is_empty(), "{signature:?} {call}");
            assert_eq!(state(&graph, "s.p"), AnalysisState::Partial);
        }
    }
}

/// 시스템 스키마로 한정해도 내장 함수가 받지 못하는 호출은 해석하지 못한 것이다.
#[test]
fn a_qualified_builtin_call_is_checked_by_arity() {
    let run = |call: &str| {
        let body = format!("BEGIN PERFORM {call}; END");
        Fixture::new("postgres")
            .schema(
                "s",
                vec![view("v", &format!("SELECT {call} AS id"))],
                vec![
                    signed("lower", Some("integer, integer")),
                    procedure("p", "plpgsql", &body),
                ],
            )
            .graph()
    };
    for (call, expected) in [
        ("pg_catalog.lower('x')", AnalysisState::Complete),
        ("pg_catalog.concat('x', 1, 2)", AnalysisState::Complete),
        ("pg_catalog.lower(1, 2)", AnalysisState::Partial),
        ("information_schema.lower('x')", AnalysisState::Partial),
    ] {
        let graph = run(call);
        for owner in ["s.p", "s.v"] {
            assert!(edges(&graph, owner).is_empty(), "{owner} {call}");
            assert!(candidates(&graph, owner).is_empty(), "{owner} {call}");
            assert_eq!(state(&graph, owner), expected, "{owner} {call}");
        }
    }
}

/// 몸체가 경로를 바꾼 뒤에도 인자 수가 맞지 않는 함수와 종류가 다른 정점은 후보가 아니다.
#[test]
fn names_after_a_path_change_are_narrowed_by_use() {
    let run = |statement: &str| {
        let body = format!("BEGIN SET search_path = app; {statement}; END");
        Fixture::new("postgres")
            .schema("s", vec![], vec![procedure("p", "plpgsql", &body)])
            .schema(
                "app",
                vec![table("calc_total")],
                vec![signed("calc_total", Some(""))],
            )
            .schema(
                "public",
                vec![],
                vec![
                    signed("calc_total", Some("integer")),
                    signed("calc_total", Some("integer, integer")),
                    signed("calc_total", Some("integer, integer, integer")),
                ],
            )
            .graph()
    };
    for (statement, expected) in [
        (
            "PERFORM calc_total(1, 2)",
            [
                "public.calc_total(integer, integer)",
                "public.calc_total(integer, integer, integer)",
            ]
            .as_slice(),
        ),
        ("DELETE FROM calc_total", ["app.calc_total"].as_slice()),
        ("PERFORM calc_total(1, 2, 3, 4)", [].as_slice()),
    ] {
        let graph = run(statement);
        assert!(edges(&graph, "s.p").is_empty(), "{statement}");
        assert_eq!(candidates(&graph, "s.p"), expected, "{statement}");
        assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{statement}");
    }
}

/// MySQL 계열·Db2 프로시저 `s.p`(Db2는 `s.P`)를 테이블 `t1`·`t2`와 프로시저 `log_err`가 있는 문서에서 분석한다.
/// 간선은 소문자로 적는다.
fn block(dialect: &str, statements: &str) -> (Vec<String>, AnalysisState) {
    let upper = |name: &str| {
        if matches!(dialect, "db2" | "oracle") {
            name.to_uppercase()
        } else {
            name.to_owned()
        }
    };
    let body = match dialect {
        "db2" => format!("CREATE PROCEDURE P() LANGUAGE SQL BEGIN {statements} END"),
        "informix" => format!("CREATE PROCEDURE p() {statements} END PROCEDURE"),
        _ => format!("BEGIN {statements} END"),
    };
    let columns = ["id", "a"].map(upper);
    let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
    let language = if dialect == "oracle" { "plsql" } else { "sql" };
    let graph = Fixture::new(dialect)
        .schema(
            "s",
            ["t1", "t2"]
                .map(|name| object(&upper(name), "table", &columns))
                .to_vec(),
            vec![
                procedure(&upper("p"), language, &body),
                procedure(&upper("log_err"), language, "BEGIN END"),
            ],
        )
        .graph();
    let owner = format!("s.{}", upper("p"));
    let found = edges(&graph, &owner);
    (
        found.iter().map(|edge| edge.to_lowercase()).collect(),
        state(&graph, &owner),
    )
}

#[test]
fn statements_after_a_mysql_or_db2_declaration_are_not_declarations() {
    let (reads_t1, writes_t1, writes_t2) = ("reads s.t1", "writes s.t1", "writes s.t2");
    for dialect in ["mysql", "mariadb"] {
        for statement in [
            "REPLACE INTO t2(a) SELECT a FROM t1;",
            "REPLACE t2(a) SELECT a FROM t1;",
        ] {
            let (found, _) = block(dialect, &format!("DECLARE x INT; {statement}"));
            assert_eq!(found, [reads_t1, writes_t2], "{dialect}: {statement}");
        }
    }
    for dialect in ["mysql", "mariadb", "db2"] {
        for statement in [
            "lp: LOOP DELETE FROM t2; LEAVE lp; END LOOP lp;",
            "lp: WHILE x < 3 DO DELETE FROM t2; END WHILE lp;",
            "lp: REPEAT DELETE FROM t2; UNTIL x > 3 END REPEAT lp;",
            "lp: BEGIN DELETE FROM t2; END lp;",
            "WHILE x < 3 DO DELETE FROM t2; END WHILE;",
        ] {
            let sql = format!("DECLARE x INT; {statement} DELETE FROM t1;");
            assert_eq!(
                block(dialect, &sql),
                (
                    vec![writes_t1.to_owned(), writes_t2.to_owned()],
                    AnalysisState::Complete
                ),
                "{dialect}: {statement}"
            );
        }
        // 추출기가 모르는 문장은 간선을 만들지 못해도 `complete`가 아니다.
        for statement in [
            "LOAD DATA INFILE 'f' INTO TABLE t2;",
            "PREPARE st FROM 'DELETE FROM t2';",
        ] {
            let sql = format!("DECLARE x INT; {statement} DELETE FROM t1;");
            assert_eq!(
                block(dialect, &sql),
                (vec![writes_t1.to_owned()], AnalysisState::Partial),
                "{dialect}: {statement}"
            );
        }
        // 선언만 있는 몸체는 그대로 완전 분석이다.
        for declarations in [
            "DECLARE x INT; DECLARE y, z INT DEFAULT 0;",
            "DECLARE x INT; DECLARE dup CONDITION FOR SQLSTATE '23505';",
        ] {
            let sql = format!("{declarations} DELETE FROM t1;");
            assert_eq!(
                block(dialect, &sql),
                (vec![writes_t1.to_owned()], AnalysisState::Complete),
                "{dialect}: {declarations}"
            );
        }
    }
    let unknown = "DEFINE x INT; DEFINE y INT; NONSENSE t2; DELETE FROM t1;";
    assert_eq!(
        block("informix", unknown),
        (vec![writes_t1.to_owned()], AnalysisState::Partial)
    );
    let known = "DEFINE x INT; DEFINE y INT; DELETE FROM t1;";
    assert_eq!(
        block("informix", known),
        (vec![writes_t1.to_owned()], AnalysisState::Complete)
    );
}

#[test]
fn the_first_statement_of_a_condition_handler_is_extracted() {
    for dialect in ["mysql", "mariadb", "db2"] {
        for (handler, expected) in [
            (
                "EXIT HANDLER FOR SQLEXCEPTION BEGIN DELETE FROM t2 WHERE a = 1; RESIGNAL; END",
                "writes s.t2",
            ),
            (
                "EXIT HANDLER FOR SQLEXCEPTION CALL log_err",
                "calls s.log_err",
            ),
            ("EXIT HANDLER FOR 1062 DELETE FROM t2", "writes s.t2"),
            (
                "CONTINUE HANDLER FOR SQLSTATE '02000' BEGIN DELETE FROM t2; END",
                "writes s.t2",
            ),
            (
                "UNDO HANDLER FOR SQLSTATE VALUE '23505', NOT FOUND, dup DELETE FROM t2",
                "writes s.t2",
            ),
            (
                "EXIT HANDLER FOR SQLEXCEPTION, SQLWARNING DELETE FROM t2",
                "writes s.t2",
            ),
        ] {
            let (found, state) = block(dialect, &format!("DECLARE {handler}; DELETE FROM t1;"));
            let mut wanted = vec![expected.to_owned(), "writes s.t1".to_owned()];
            wanted.sort();
            assert_eq!(found, wanted, "{dialect}: {handler}");
            assert_eq!(state, AnalysisState::Complete, "{dialect}: {handler}");
        }
        // 조건이나 동작을 읽지 못한 핸들러는 센다.
        for handler in [
            "EXIT HANDLER FOR SQLEXCEPTION",
            "EXIT HANDLER DELETE FROM t2",
        ] {
            let (found, state) = block(dialect, &format!("DECLARE {handler}; DELETE FROM t1;"));
            assert_eq!(found, ["writes s.t1"], "{dialect}: {handler}");
            assert_eq!(state, AnalysisState::Partial, "{dialect}: {handler}");
        }
    }
    // PL/SQL·PL/pgSQL의 루프 제어문은 그대로다.
    let (found, state) = block(
        "oracle",
        "LOOP DELETE FROM t1; EXIT WHEN SQL%NOTFOUND; END LOOP;",
    );
    assert_eq!(found, ["writes s.t1"]);
    assert_eq!(state, AnalysisState::Complete);
}

#[test]
fn dml_on_an_inline_view_writes_its_only_relation_or_is_partial() {
    let both = ["reads s.t1", "writes s.t1"].as_slice();
    for (statement, expected, wanted) in [
        ("DELETE FROM (SELECT * FROM t1 WHERE a = 1);", both, AnalysisState::Complete),
        ("UPDATE (SELECT a FROM (SELECT a, id FROM t1)) SET a = 1;", both, AnalysisState::Complete),
        (
            "MERGE INTO (SELECT * FROM t1) x USING t2 y ON (x.id = y.id) WHEN MATCHED THEN UPDATE SET x.a = y.a;",
            ["reads s.t1", "reads s.t2", "writes s.t1"].as_slice(),
            AnalysisState::Complete,
        ),
        (
            "UPDATE (SELECT x.a, y.id AS b FROM t1 x JOIN t2 y ON x.id = y.id) SET a = b;",
            ["reads s.t1", "reads s.t2"].as_slice(),
            AnalysisState::Partial,
        ),
        // 이름을 바로 적은 대상은 이전과 같다.
        ("DELETE FROM t1 WHERE a = 1;", ["writes s.t1"].as_slice(), AnalysisState::Complete),
        ("UPDATE t1 SET a = 1;", ["writes s.t1"].as_slice(), AnalysisState::Complete),
    ] {
        let (found, state) = block("oracle", statement);
        assert_eq!(found, expected, "{statement}");
        assert_eq!(state, wanted, "{statement}");
    }
    // MySQL의 파생 테이블은 바꿀 수 없다. 옆에 조인한 테이블이 대상이다.
    let (found, state) = block(
        "mysql",
        "UPDATE (SELECT id, a FROM t2) d JOIN t1 ON d.id = t1.id SET t1.a = d.a;",
    );
    assert!(!found.contains(&"writes s.t2".to_owned()), "{found:?}");
    assert_eq!(state, AnalysisState::Partial);
}

#[test]
fn calls_in_print_and_table_factors_are_recorded() {
    let run = |dialect: &str, sql: &str, as_view: bool| {
        let mut objects = vec![table("t1")];
        let mut routines = vec![function("fn", "SELECT 1")];
        if as_view {
            objects.push(view("p", sql));
        } else {
            routines.push(procedure("p", "sql", sql));
        }
        Fixture::new(dialect).schema("s", objects, routines).graph()
    };
    let print = |expression: &str| {
        format!("CREATE PROCEDURE p AS DECLARE @x int = 1; PRINT {expression}; DELETE FROM s.t1;")
    };
    for (expression, called) in [
        ("'x' + CAST(s.fn(1) AS varchar(10))", true),
        ("'x' + CAST([s].[fn] (1) AS varchar(10))", true),
        // 문자열 안의 이름과 한 부분 이름의 내장 함수는 호출로 세지 않는다.
        ("'s.fn(1)' + ERROR_MESSAGE()", false),
        ("'n: ' + CONVERT(varchar(10), @x)", false),
    ] {
        let graph = run("sqlserver", &print(expression), false);
        let expected: &[&str] = if called {
            &["Calls s.fn", "Writes s.t1"]
        } else {
            &["Writes s.t1"]
        };
        assert_eq!(edges(&graph, "s.p"), expected, "{expression}");
        assert_eq!(
            state(&graph, "s.p"),
            AnalysisState::Complete,
            "{expression}"
        );
    }
    for (dialect, sql, expected, wanted) in [
        (
            "postgres",
            "SELECT id FROM s.t1 TABLESAMPLE BERNOULLI (s.fn(1))",
            ["Calls s.fn", "Reads s.t1"].as_slice(),
            AnalysisState::Complete,
        ),
        (
            "postgres",
            "SELECT id FROM s.t1 TABLESAMPLE BERNOULLI (10)",
            ["Reads s.t1"].as_slice(),
            AnalysisState::Complete,
        ),
        (
            "sqlserver",
            "SELECT id FROM s.t1 (NOLOCK)",
            ["Reads s.t1"].as_slice(),
            AnalysisState::Complete,
        ),
        (
            "postgres",
            "SELECT g AS id FROM generate_series(1, s.fn(1)) g",
            ["Calls s.fn"].as_slice(),
            AnalysisState::Partial,
        ),
        (
            "postgres",
            "SELECT u AS id FROM unnest(ARRAY[s.fn(1), (SELECT max(id) FROM s.t1)]) u",
            ["Calls s.fn", "Reads s.t1"].as_slice(),
            AnalysisState::Partial,
        ),
    ] {
        let graph = run(dialect, sql, true);
        let found: Vec<String> = edges(&graph, "s.p")
            .into_iter()
            .filter(|edge| !edge.starts_with("Contains"))
            .collect();
        assert_eq!(found, expected, "{sql}");
        assert_eq!(state(&graph, "s.p"), wanted, "{sql}");
    }
}

#[test]
fn ambiguous_overload_candidates_are_capped_and_counted() {
    let run = |count: usize| {
        let overloads = (0..count)
            .map(|i| signed("calc", Some(&format!("t{i:03}"))))
            .chain([procedure("p", "plpgsql", "BEGIN PERFORM s.calc(1); END")])
            .collect();
        Fixture::new("postgres")
            .schema("s", vec![view("v", "SELECT s.calc(1) AS id")], overloads)
            .graph()
    };
    for (count, omitted) in [(64, 0), (65, 1), (200, 136)] {
        let graph = run(count);
        for owner in ["s.p", "s.v"] {
            let diagnostics = &graph.analysis()[&VertexId::from_raw(owner)].diagnostics;
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| !diagnostic.candidates.is_empty())
                .unwrap();
            assert_eq!(diagnostic.candidates.len(), 64, "{owner} {count}");
            assert_eq!(diagnostic.omitted_candidates, omitted, "{owner} {count}");
            assert!(
                diagnostic.message.contains(&count.to_string()),
                "{}",
                diagnostic.message
            );
        }
    }
}

/// 테이블 `s.t1(id, a)`·`s.t2(id, a, b)`와 함수 `f`·`g`·`n`, 프로시저 `p`를 둔 문서를 분석한다. 이름은 방언의 저장
/// 철자를 따른다.
fn routine_graph(dialect: &str, language: &str, body: &str) -> Graph {
    let stored = |name: &str| {
        if matches!(dialect, "db2" | "oracle") {
            name.to_uppercase()
        } else {
            name.to_owned()
        }
    };
    let relation = |name: &str, columns: &[&str]| {
        let columns: Vec<String> = columns.iter().map(|column| stored(column)).collect();
        let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
        object(&stored(name), "table", &columns)
    };
    Fixture::new(dialect)
        .schema(
            "s",
            vec![
                relation("t1", &["id", "a"]),
                relation("t2", &["id", "a", "b"]),
            ],
            vec![
                function(&stored("f"), "SELECT 1"),
                function(&stored("g"), "SELECT 1"),
                procedure(&stored("p"), language, body),
            ],
        )
        .graph()
}

/// `routine_graph`에서 `p`가 남긴 테이블·루틴 간선과 상태. 간선은 소문자로 적는다.
fn routine_edges(dialect: &str, language: &str, body: &str) -> (Vec<String>, AnalysisState) {
    let graph = routine_graph(dialect, language, body);
    let owner = if matches!(dialect, "db2" | "oracle") {
        "s.P"
    } else {
        "s.p"
    };
    let found = edges(&graph, owner);
    (
        found.iter().map(|edge| edge.to_lowercase()).collect(),
        state(&graph, owner),
    )
}

/// `from`에서 나가는 `kind` 간선 가운데 컬럼을 가리키는 것.
fn column_edges(graph: &Graph, from: &str, kind: EdgeKind) -> Vec<String> {
    let mut found: Vec<String> = graph
        .outgoing(&VertexId::from_raw(from))
        .iter()
        .filter(|edge| edge.kind == kind)
        .filter(|edge| {
            graph
                .vertex(&edge.to)
                .is_some_and(|vertex| vertex.kind == schemagraph_core::VertexKind::Column)
        })
        .map(|edge| edge.to.to_string())
        .collect();
    found.sort();
    found.dedup();
    found
}

fn codes(graph: &Graph, owner: &str) -> Vec<String> {
    let mut found: Vec<String> = graph.analysis()[&VertexId::from_raw(owner)]
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.clone())
        .collect();
    found.sort();
    found.dedup();
    found
}

#[test]
fn informix_let_assignments_keep_their_dependencies() {
    let (calls_f, calls_g) = ("calls s.f", "calls s.g");
    let (reads_t1, writes_t2) = ("reads s.t1", "writes s.t2");
    for (statements, expected, wanted) in [
        (
            "DEFINE x INT; LET x = f(1); INSERT INTO t2(id) VALUES (x);",
            vec![calls_f, writes_t2],
            AnalysisState::Complete,
        ),
        (
            "DEFINE x INT; LET x = (SELECT max(id) FROM t1); DELETE FROM t2;",
            vec![reads_t1, writes_t2],
            AnalysisState::Complete,
        ),
        (
            "DEFINE x INT; LET x = 1; DELETE FROM t2;",
            vec![writes_t2],
            AnalysisState::Complete,
        ),
        (
            "DEFINE a, b INT; LET a, b = f(1), g(2); DELETE FROM t2;",
            vec![calls_f, calls_g, writes_t2],
            AnalysisState::Complete,
        ),
        (
            "DEFINE a, b INT; LET a, b = (SELECT id, a FROM t1); DELETE FROM t2;",
            vec![reads_t1, writes_t2],
            AnalysisState::Complete,
        ),
        // 문자열 안의 이름은 호출이 아니다.
        (
            "DEFINE x VARCHAR(9); LET x = 'f(1)'; DELETE FROM t2;",
            vec![writes_t2],
            AnalysisState::Complete,
        ),
        // 대입 모양이 아니면 읽었다고 하지 않는다.
        (
            "DEFINE x INT; LET x; DELETE FROM t2;",
            vec![writes_t2],
            AnalysisState::Partial,
        ),
        (
            "DEFINE x INT; LET x = ; DELETE FROM t2;",
            vec![writes_t2],
            AnalysisState::Partial,
        ),
    ] {
        let body = format!("CREATE PROCEDURE p() {statements} END PROCEDURE");
        let (found, state) = routine_edges("informix", "sql", &body);
        assert_eq!(found, expected, "{statements}");
        assert_eq!(state, wanted, "{statements}");
    }
}

#[test]
fn db2_signal_expressions_are_dependencies() {
    let (calls_f, writes_t2) = ("calls s.f", "writes s.t2");
    for (statements, expected) in [
        (
            "DECLARE EXIT HANDLER FOR SQLEXCEPTION SIGNAL SQLSTATE '75000' SET MESSAGE_TEXT = F(1); DELETE FROM T2;",
            vec![calls_f, writes_t2],
        ),
        (
            "DECLARE EXIT HANDLER FOR SQLEXCEPTION RESIGNAL SQLSTATE '75000' SET MESSAGE_TEXT = F(1); DELETE FROM T2;",
            vec![calls_f, writes_t2],
        ),
        (
            "DELETE FROM T2; SIGNAL SQLSTATE '75000' SET MESSAGE_TEXT = 'x' || F(1);",
            vec![calls_f, writes_t2],
        ),
        (
            "DELETE FROM T2; SIGNAL SQLSTATE '75000' (F(1));",
            vec![calls_f, writes_t2],
        ),
        (
            "DELETE FROM T2; SIGNAL SQLSTATE '75000' SET MESSAGE_TEXT = 'SET x = F(1)';",
            vec![writes_t2],
        ),
        ("DELETE FROM T2; SIGNAL SQLSTATE '75000';", vec![writes_t2]),
        (
            "DECLARE EXIT HANDLER FOR SQLEXCEPTION RESIGNAL; DELETE FROM T2;",
            vec![writes_t2],
        ),
    ] {
        let body = format!("CREATE PROCEDURE P() LANGUAGE SQL BEGIN {statements} END");
        let (found, state) = routine_edges("db2", "sql", &body);
        assert_eq!(found, expected, "{statements}");
        assert_eq!(state, AnalysisState::Complete, "{statements}");
    }
    // MySQL은 항목마다 값 하나를 받는다.
    let (found, state) = routine_edges(
        "mysql",
        "sql",
        "BEGIN DECLARE msg TEXT; DELETE FROM t2; SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = msg, MYSQL_ERRNO = 1001; END",
    );
    assert_eq!(found, [writes_t2]);
    assert_eq!(state, AnalysisState::Complete);
}

#[test]
fn repeat_loops_do_not_settle_temporary_table_lineage() {
    let body = |open: &str, close: &str| {
        format!(
            "BEGIN DECLARE x INT DEFAULT 0; CREATE TEMPORARY TABLE tmp AS SELECT id FROM t1; {open} INSERT INTO t2(id) SELECT id FROM tmp; INSERT INTO tmp(id) SELECT a FROM t1; SET x = x + 1; {close} END"
        )
    };
    for dialect in ["mysql", "mariadb"] {
        for (open, close) in [
            ("lp: REPEAT", "UNTIL x > 1 END REPEAT lp;"),
            ("REPEAT", "UNTIL x > 1 END REPEAT;"),
            ("WHILE x < 2 DO", "END WHILE;"),
        ] {
            let sql = body(open, close);
            let graph = routine_graph(dialect, "sql", &sql);
            assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{sql}");
        }
        // 반복이 없으면 순서대로 읽은 계보가 확정이다. `REPEAT(…)`은 문자열 함수다.
        for (open, close) in [("", ""), ("", "SELECT REPEAT('a', 3);")] {
            let sql = body(open, close);
            let graph = routine_graph(dialect, "sql", &sql);
            assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{sql}");
            assert_eq!(
                column_edges(&graph, "s.t2.id", EdgeKind::DerivesFrom),
                ["s.t1.id"],
                "{sql}"
            );
        }
    }
}

#[test]
fn repeated_statements_see_the_temporary_table_as_it_is_then() {
    let copy = "INSERT INTO t2(id) SELECT id FROM tmp;";
    let fill = "INSERT INTO tmp(id) SELECT a FROM t1;";
    let create = "CREATE TEMPORARY TABLE tmp AS SELECT id FROM t1;";
    for (dialect, language) in [("postgres", "sql"), ("sqlite", "sql"), ("mysql", "sql")] {
        for (statements, expected) in [
            (
                format!("{create} {copy} {fill} {copy}"),
                vec!["s.t1.a", "s.t1.id"],
            ),
            // 채우기 전에만 읽으면 뒤에 넣은 값은 보이지 않는다.
            (format!("{create} {copy} {copy} {fill}"), vec!["s.t1.id"]),
        ] {
            let sql = if dialect == "mysql" {
                format!("BEGIN {statements} END")
            } else {
                statements
            };
            let graph = routine_graph(dialect, language, &sql);
            assert_eq!(
                column_edges(&graph, "s.t2.id", EdgeKind::DerivesFrom),
                expected,
                "{dialect}: {sql}"
            );
            assert_eq!(state(&graph, "s.p"), AnalysisState::Complete, "{sql}");
        }
    }
}

#[test]
fn upsert_updates_are_column_effects() {
    let effects = |dialect: &str, body: &str| {
        let graph = routine_graph(dialect, "sql", body);
        (
            column_edges(&graph, "s.p", EdgeKind::Writes),
            column_edges(&graph, "s.p", EdgeKind::Reads),
            column_edges(&graph, "s.t1.a", EdgeKind::DerivesFrom),
            state(&graph, "s.p"),
            graph.limitations().to_vec(),
        )
    };
    let both = ["s.t1.a", "s.t1.id"].as_slice();
    let id = ["s.t1.id"].as_slice();
    for (dialect, sql, writes, reads, derives) in [
        (
            "postgres",
            "INSERT INTO s.t1(id) VALUES (1) ON CONFLICT (id) DO UPDATE SET a = (SELECT max(b) FROM s.t2)",
            both,
            ["s.t2.b"].as_slice(),
            ["s.t2.b"].as_slice(),
        ),
        (
            "sqlite",
            "INSERT INTO t1(id) SELECT id FROM t2 WHERE true ON CONFLICT(id) DO UPDATE SET a = (SELECT max(b) FROM t2)",
            both,
            &["s.t2.b", "s.t2.id"],
            &["s.t2.b"],
        ),
        // EXCLUDED는 넣으려던 행이다. 목록에 없는 컬럼은 기본값이라 출처가 없다.
        (
            "postgres",
            "INSERT INTO s.t1(id, a) SELECT id, b FROM s.t2 ON CONFLICT (id) DO UPDATE SET a = EXCLUDED.a",
            both,
            &["s.t2.b", "s.t2.id"],
            &["s.t2.b"],
        ),
        (
            "postgres",
            "INSERT INTO s.t1(id) SELECT id FROM s.t2 ON CONFLICT (id) DO UPDATE SET a = excluded.id",
            both,
            &["s.t2.id"],
            &["s.t2.id"],
        ),
        (
            "postgres",
            "INSERT INTO s.t1(id) SELECT id FROM s.t2 ON CONFLICT (id) DO UPDATE SET a = excluded.a",
            both,
            &["s.t2.id"],
            &[],
        ),
        (
            "postgres",
            "INSERT INTO s.t1 AS x (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 1 WHERE x.a > EXCLUDED.id",
            both,
            &["s.t1.a"],
            &[],
        ),
        (
            "postgres",
            "INSERT INTO s.t1(id) SELECT id FROM s.t2 ON CONFLICT (id) DO UPDATE SET (a, id) = (SELECT b, a FROM s.t2)",
            both,
            &["s.t2.a", "s.t2.b", "s.t2.id"],
            &["s.t2.b"],
        ),
        // 갱신이 없으면 넣은 컬럼에만 쓴다.
        (
            "postgres",
            "INSERT INTO s.t1(id) SELECT id FROM s.t2 ON CONFLICT (id) DO NOTHING",
            id,
            &["s.t2.id"],
            &[],
        ),
        (
            "mysql",
            "INSERT INTO t1(id) VALUES (1) ON DUPLICATE KEY UPDATE a = (SELECT max(b) FROM t2)",
            both,
            &["s.t2.b"],
            &["s.t2.b"],
        ),
        (
            "mysql",
            "INSERT INTO t1(id) SELECT id FROM t2 ON DUPLICATE KEY UPDATE a = VALUES(id) + 1",
            both,
            &["s.t2.id"],
            &["s.t2.id"],
        ),
        (
            "mariadb",
            "INSERT INTO t1(id) SELECT id FROM t2 ON DUPLICATE KEY UPDATE a = VALUE(id)",
            both,
            &["s.t2.id"],
            &["s.t2.id"],
        ),
        (
            "mysql",
            "INSERT INTO t1(id) VALUES ((SELECT max(b) FROM t2)) AS n ON DUPLICATE KEY UPDATE a = n.id",
            both,
            &["s.t2.b"],
            &["s.t2.b"],
        ),
        (
            "mysql",
            "INSERT INTO t1(id) VALUES ((SELECT max(b) FROM t2)) AS n(x) ON DUPLICATE KEY UPDATE a = x + n.x",
            both,
            &["s.t2.b"],
            &["s.t2.b"],
        ),
        (
            "mysql",
            "INSERT INTO t1 SET id = (SELECT max(b) FROM t2) ON DUPLICATE KEY UPDATE a = VALUES(id)",
            both,
            &["s.t2.b"],
            &["s.t2.b"],
        ),
        // MySQL은 원천 SELECT의 다른 컬럼도 갱신에서 읽는다.
        (
            "mysql",
            "INSERT INTO t1(id) SELECT q.id FROM t2 q ON DUPLICATE KEY UPDATE a = q.b",
            both,
            &["s.t2.b", "s.t2.id"],
            &["s.t2.b"],
        ),
    ] {
        let (found_writes, found_reads, found_derives, state, notes) = effects(dialect, sql);
        assert_eq!(found_writes, writes, "{sql}");
        assert_eq!(found_reads, reads, "{sql}");
        assert_eq!(found_derives, derives, "{sql}");
        assert_eq!(state, AnalysisState::Complete, "{sql}: {notes:?}");
    }
    // 함수는 객체 간선으로 남고 `VALUES(…)`는 호출이 아니다.
    let graph = routine_graph(
        "mysql",
        "sql",
        "INSERT INTO t1(id) VALUES (1) ON DUPLICATE KEY UPDATE a = f(VALUES(id))",
    );
    assert_eq!(edges(&graph, "s.p"), ["Calls s.f", "Writes s.t1"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
    // 넣은 값이나 대상 컬럼을 모르면 확정하지 않는다.
    for (dialect, sql) in [
        ("postgres", "INSERT INTO s.t1 SELECT id, b FROM s.t2 ON CONFLICT (id) DO UPDATE SET a = EXCLUDED.id"),
        ("postgres", "INSERT INTO s.t1(id) SELECT * FROM s.missing ON CONFLICT (id) DO UPDATE SET a = EXCLUDED.id"),
        ("postgres", "INSERT INTO s.t1(id) VALUES (1) ON CONFLICT (id) DO UPDATE SET missing = 1"),
        ("postgres", "INSERT INTO s.t1(id) VALUES (1) ON CONFLICT (id) DO UPDATE SET a = EXCLUDED.missing"),
        ("mysql", "INSERT INTO t1(id) SELECT id FROM t2 UNION SELECT a FROM t2 ON DUPLICATE KEY UPDATE a = b"),
    ] {
        assert_eq!(effects(dialect, sql).3, AnalysisState::Partial, "{sql}");
    }
}

#[test]
fn sqlite_trigger_upserts_write_the_updated_column() {
    let mut owner = object("inp", "table", &["id", "a"]);
    owner["triggers"] = json!([{
        "name": "keep", "timing": "AFTER", "events": ["INSERT"], "enabled": true,
        "body": "CREATE TRIGGER keep AFTER INSERT ON inp BEGIN INSERT INTO log(id) VALUES(NEW.id) ON CONFLICT(id) DO UPDATE SET a = NEW.a; END"
    }]);
    let graph = Fixture::new("sqlite")
        .schema(
            "main",
            vec![owner, object("log", "table", &["id", "a"])],
            vec![],
        )
        .graph();
    assert_eq!(
        column_edges(&graph, "main.inp.keep", EdgeKind::Writes),
        ["main.log.a", "main.log.id"]
    );
    assert_eq!(
        column_edges(&graph, "main.log.a", EdgeKind::DerivesFrom),
        ["main.inp.a"]
    );
    assert_eq!(state(&graph, "main.inp.keep"), AnalysisState::Complete);
}

#[test]
fn calls_into_another_database_do_not_link_local_routines() {
    let run = |context: Option<&str>, statement: &str| {
        let mut fixture = Fixture::new("sqlserver");
        if let Some(database) = context {
            fixture = fixture.context(
                json!({"source_id": "app", "database": database, "catalog_complete": true}),
            );
        }
        fixture
            .schema(
                "s",
                vec![table("t1")],
                vec![
                    function("fn", "SELECT 1"),
                    procedure("q", "sql", "SELECT 1"),
                    procedure(
                        "p",
                        "sql",
                        &format!("CREATE PROCEDURE s.p AS {statement} DELETE FROM s.t1;"),
                    ),
                ],
            )
            .graph()
    };
    for (statement, target) in [
        ("PRINT {db}.s.fn(1);", "Calls s.fn"),
        ("PRINT [{db}].[s].[fn](1);", "Calls s.fn"),
        ("DECLARE @x int = {db}.s.fn(1);", "Calls s.fn"),
        ("EXEC {db}.s.q;", "Calls s.q"),
    ] {
        let local = run(Some("app"), &statement.replace("{db}", "app"));
        assert_eq!(edges(&local, "s.p"), [target, "Writes s.t1"], "{statement}");
        assert_eq!(
            state(&local, "s.p"),
            AnalysisState::Complete,
            "{statement}: {:?}",
            codes(&local, "s.p")
        );
        // 다른 데이터베이스거나 수집한 데이터베이스를 모르면 잇지 않는다.
        for (context, database) in [(Some("app"), "otherdb"), (None, "app")] {
            let graph = run(context, &statement.replace("{db}", database));
            assert_eq!(edges(&graph, "s.p"), ["Writes s.t1"], "{statement}");
            assert_eq!(state(&graph, "s.p"), AnalysisState::Partial, "{statement}");
            assert!(
                codes(&graph, "s.p").contains(&"SG_CROSS_DATABASE".to_owned()),
                "{statement}: {:?}",
                codes(&graph, "s.p")
            );
        }
    }
    let graph = run(Some("app"), "PRINT s.fn(1);");
    assert_eq!(edges(&graph, "s.p"), ["Calls s.fn", "Writes s.t1"]);
    assert_eq!(state(&graph, "s.p"), AnalysisState::Complete);
}

#[test]
fn inline_view_targets_with_a_database_name_are_read_and_written() {
    let run = |statement: &str| {
        Fixture::new("external")
            .context(json!({"source_id": "app", "database": "app", "catalog_complete": true}))
            .schema(
                "s",
                vec![table("t1"), table("t2")],
                vec![procedure("p", "sql", statement)],
            )
            .graph()
    };
    for (statement, expected) in [
        (
            "DELETE FROM (SELECT id FROM app.s.t1 WHERE name = 0);",
            ["Reads s.t1", "Writes s.t1"].as_slice(),
        ),
        (
            "DELETE FROM (SELECT id FROM s.t1 WHERE name = 0);",
            &["Reads s.t1", "Writes s.t1"],
        ),
        ("DELETE FROM app.s.t1;", &["Writes s.t1"]),
        (
            "INSERT INTO app.s.t2(id) SELECT id FROM app.s.t1;",
            &["Reads s.t1", "Writes s.t2"],
        ),
    ] {
        assert_eq!(edges(&run(statement), "s.p"), expected, "{statement}");
    }
}

#[test]
fn missing_body_dependencies_are_graph_limitations() {
    let limitation = |graph: &Graph| -> Vec<String> {
        graph
            .limitations()
            .iter()
            .filter(|note| note.contains("body analysis is partial"))
            .cloned()
            .collect()
    };
    let graph = routine_graph(
        "oracle",
        "plsql",
        "BEGIN DELETE FROM (SELECT x.a, y.id AS b FROM t1 x JOIN t2 y ON x.id = y.id); END",
    );
    assert_eq!(state(&graph, "s.P"), AnalysisState::Partial);
    assert_eq!(
        limitation(&graph),
        ["routine s.P: body analysis is partial and dependencies may be missing (SG_DML_TARGET_SHAPE: 1); see its analysis diagnostics"]
    );
    // 이미 note로 알린 진단은 다시 적지 않는다.
    let graph = Fixture::new("sqlserver")
        .context(json!({"source_id": "app", "database": "app", "catalog_complete": true}))
        .schema(
            "s",
            vec![table("t1")],
            vec![procedure(
                "p",
                "sql",
                "CREATE PROCEDURE s.p AS BEGIN DELETE FROM other.s.t1; END",
            )],
        )
        .graph();
    assert!(codes(&graph, "s.p").contains(&"SG_CROSS_DATABASE".to_owned()));
    assert_eq!(graph.limitations().len(), 1, "{:?}", graph.limitations());
    // 다 읽은 몸체와, 부분 분석이어도 빠진 의존이 없는 몸체에는 적지 않는다.
    for (body, wanted) in [
        ("BEGIN DELETE FROM t1; END", AnalysisState::Complete),
        ("BEGIN UPDATE t1 SET a = a + 1; END", AnalysisState::Partial),
        (
            "BEGIN IF 1 = 1 THEN UPDATE t1 SET a = 1; END IF; END",
            AnalysisState::Partial,
        ),
    ] {
        let graph = routine_graph("oracle", "plsql", body);
        assert_eq!(state(&graph, "s.P"), wanted, "{body}");
        assert_eq!(limitation(&graph), Vec::<String>::new(), "{body}");
    }
}

#[test]
fn capped_candidates_keep_each_kind_that_a_name_may_mean() {
    // 시퀀스와 함수가 섞인 후보에서 한 종류만 남기면 `dead`가 다른 종류의 빠진 후보를 잃는다.
    let class = |id: &VertexId| id.as_str().starts_with("z.");
    let all: Vec<VertexId> = (0..70)
        .map(|i| VertexId::object(&format!("a{i:03}"), "orders"))
        .chain([VertexId::object("z", "orders")])
        .collect();
    let diagnostic = schemagraph_core::Diagnostic::new("SG", "m", None)
        .with_candidates_by(all.iter().cloned(), class);
    assert_eq!(diagnostic.candidates.len(), 64);
    assert_eq!(diagnostic.omitted_candidates, 7);
    assert_eq!(diagnostic.candidates.last(), all.last());
    assert_eq!(diagnostic.candidates[..63], all[..63]);
    // 상한 안에서는 그대로 싣는다.
    let few = schemagraph_core::Diagnostic::new("SG", "m", None)
        .with_candidates_by(all[..64].iter().cloned(), class);
    assert_eq!(few.candidates, all[..64]);
    assert_eq!(few.omitted_candidates, 0);
    // 필드가 늘어도 밖에서 만든 진단은 그대로 컴파일된다.
    let built = schemagraph_core::Diagnostic {
        code: "SG".into(),
        message: "m".into(),
        ..Default::default()
    };
    assert_eq!(built, schemagraph_core::Diagnostic::new("SG", "m", None));
}

/// 뷰 `s.v`가 읽는 컬럼과 상태, `SG_SCOPE_LIMIT` 진단 수.
fn view_analysis(objects: Vec<Value>, sql: &str) -> (Graph, AnalysisState, usize) {
    let objects = objects.into_iter().chain([view("v", sql)]).collect();
    let graph = Fixture::new("postgres")
        .schema("s", objects, vec![])
        .graph();
    let state = state(&graph, "s.v");
    let limits = graph.analysis()[&VertexId::from_raw("s.v")]
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == "SG_SCOPE_LIMIT")
        .count();
    (graph, state, limits)
}

#[test]
fn qualified_names_are_charged_for_the_columns_they_search() {
    let columns: Vec<String> = (0..1000).map(|i| format!("c{i}")).collect();
    let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
    let run = |ctes: usize, qualifier: &str| {
        let list: Vec<String> = columns
            .iter()
            .map(|column| format!("{qualifier}{column}"))
            .collect();
        let ctes: Vec<String> = (0..ctes)
            .map(|i| format!("x{i} AS (SELECT {} FROM s.wide w)", list.join(", ")))
            .collect();
        view_analysis(
            vec![object("wide", "table", &columns)],
            &format!("WITH {} SELECT c0 AS id FROM x0", ctes.join(", ")),
        )
    };
    // 한정하든 하지 않든 같은 질의는 같은 상한에 닿는다.
    for qualifier in ["w.", ""] {
        let (graph, state, limits) = run(101, qualifier);
        assert_eq!(state, AnalysisState::Partial, "{qualifier:?}");
        assert_eq!(limits, 1, "{qualifier:?}");
        assert!(edges(&graph, "s.v").contains(&"Reads s.wide".to_owned()));
    }
    let (_, state, limits) = run(3, "w.");
    assert_eq!((state, limits), (AnalysisState::Complete, 0));
}

#[test]
fn wildcards_after_the_work_limit_claim_no_columns() {
    let run = |joins: usize, projection: &str| {
        let chain: String = (1..joins)
            .map(|i| format!(" JOIN s.t1 o{i} ON o{i}.id = o{}.name", i - 1))
            .collect();
        view_analysis(
            vec![table("t1"), object("t2", "table", &["id"])],
            &format!("SELECT {projection} FROM s.t1 o0{chain} JOIN s.t2 z ON z.id = o0.id"),
        )
    };
    for projection in ["z.id", "z.*"] {
        let (graph, state, limits) = run(12_000, projection);
        assert_eq!(state, AnalysisState::Partial, "{projection}");
        assert_eq!(limits, 1, "{projection}");
        // 상한 뒤에도 관계는 남고 컬럼은 확정하지 않는다.
        assert!(edges(&graph, "s.v").contains(&"Reads s.t2".to_owned()));
        assert!(!column_reads(&graph, "s.v").contains(&"s.t2.id".to_owned()));
        let derived = column_edges(&graph, "s.v.id", EdgeKind::DerivesFrom);
        assert_eq!(derived, Vec::<String>::new(), "{projection}");
        let (graph, state, limits) = run(3, projection);
        assert_eq!((state, limits), (AnalysisState::Complete, 0));
        assert_eq!(
            column_edges(&graph, "s.v.id", EdgeKind::DerivesFrom),
            ["s.t2.id"],
            "{projection}"
        );
    }
}

#[test]
fn nested_double_wildcards_stop_at_the_work_limit() {
    // CLI처럼 넉넉한 스택에서 돌린다. 테스트 스레드의 2MB는 debug 빌드의 깊은 재귀에 모자란다.
    let nested = |depth: usize| {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                let from = (0..depth).fold("s.t1".to_owned(), |from, i| {
                    format!("(SELECT *, * FROM {from}) x{i}")
                });
                view_analysis(vec![table("t1")], &format!("SELECT 1 AS id FROM {from}"))
            })
            .unwrap()
            .join()
            .unwrap()
    };
    let (graph, state, limits) = nested(20);
    assert_eq!((state, limits), (AnalysisState::Partial, 1));
    assert!(edges(&graph, "s.v").contains(&"Reads s.t1".to_owned()));
    let (_, state, limits) = nested(3);
    assert_eq!((state, limits), (AnalysisState::Complete, 0));
}
