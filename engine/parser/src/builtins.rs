//! 내장 함수와 이름이 같은 호출이 사용자 routine을 부르는지 가른다.
//!
//! 이름만 보고 내장으로 넘기면 `search_path`로 닿는 사용자 함수의 호출이 소리 없이 빠지고, 그 함수가
//! 의존자 없는 후보로 보고된다. 카탈로그에 같은 이름의 routine이 있을 때만 인자 수로 다시 본다.

use schemagraph_core::{EdgeKind, Graph, VertexId};
use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Value};

use super::identifiers::{name_part, Folding};
use super::{body_edge, resolve_routine, scope, split_top_level_commas};
use super::{CallNotes, Namespace, RoutineHit};

/// 내장 함수와 이름이 같은 한 부분 호출.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltinCall {
    pub(crate) name: String,
    pub(crate) arguments: CallArguments,
    /// 몸체가 `search_path`를 바꾼 뒤의 호출인가. 선언한 경로로 찾을 수 없다.
    pub(crate) path_changed: bool,
}

/// 호출에 적은 인자 수.
pub(crate) fn argument_count(arguments: &FunctionArguments) -> usize {
    match arguments {
        FunctionArguments::None => 0,
        FunctionArguments::Subquery(_) => 1,
        FunctionArguments::List(list) => list.args.len(),
    }
}

/// 호출에 적은 인자들. 식만 보고 타입을 아는 인자는 그 타입의 정식 이름을, 모르는 인자는 None을 담는다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallArguments(Vec<Option<&'static str>>);

impl CallArguments {
    pub(crate) fn of(arguments: &FunctionArguments) -> Self {
        Self(match arguments {
            FunctionArguments::List(list) => return Self::listed(&list.args),
            other => vec![None; argument_count(other)],
        })
    }

    /// FROM 절의 테이블 함수처럼 인자 목록만 있는 호출.
    pub(crate) fn listed(arguments: &[FunctionArg]) -> Self {
        Self(arguments.iter().map(argument_type).collect())
    }

    fn count(&self) -> usize {
        self.0.len()
    }
}

/// 식에 적힌 것만으로 정해지는 인자 타입. 이름으로 넘긴 인자는 어느 매개변수의 값인지 몰라 None이다.
fn argument_type(argument: &FunctionArg) -> Option<&'static str> {
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(expression)) = argument else {
        return None;
    };
    let mut expression = expression;
    while let Expr::Nested(inner) = expression {
        expression = inner;
    }
    match expression {
        Expr::Cast { data_type, .. } | Expr::TypedString { data_type, .. } => {
            known_type(&data_type.to_string())
        }
        Expr::Value(value) => match &value.value {
            Value::Boolean(_) => Some("boolean"),
            Value::Number(number, _) if number.contains(['.', 'e', 'E']) => Some("numeric"),
            _ => None,
        },
        _ => None,
    }
}

/// PostgreSQL 내장 타입 이름을 정식 이름으로 바꾼다. 도메인과 사용자 타입을 비롯해 표에 없는 이름은 None이다.
fn known_type(written: &str) -> Option<&'static str> {
    let written = written.trim();
    // 내장 `"char"`만 따옴표가 붙는다. 다른 인용 이름은 사용자 타입이다.
    if written == "\"char\"" {
        return Some("\"char\"");
    }
    let lower = written.to_ascii_lowercase();
    let lower = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
    // `timestamp(3) with time zone`의 길이·정밀도는 타입을 바꾸지 않는다.
    let name = match (lower.find('('), lower.find(')')) {
        (Some(open), Some(close)) if open < close => {
            format!("{}{}", lower[..open].trim_end(), &lower[close + 1..])
        }
        _ => lower.to_owned(),
    };
    Some(match name.as_str() {
        "regclass" => "regclass",
        "oid" => "oid",
        "smallint" | "int2" => "smallint",
        "integer" | "int" | "int4" => "integer",
        "bigint" | "int8" => "bigint",
        "numeric" | "decimal" | "dec" => "numeric",
        "real" | "float4" => "real",
        "double precision" | "float8" | "float" => "double precision",
        "money" => "money",
        "boolean" | "bool" => "boolean",
        "text" => "text",
        "character varying" | "varchar" => "character varying",
        "character" | "char" | "bpchar" => "character",
        "name" => "name",
        "bytea" => "bytea",
        "uuid" => "uuid",
        "json" => "json",
        "jsonb" => "jsonb",
        "xml" => "xml",
        "date" => "date",
        "interval" => "interval",
        "time" | "time without time zone" => "time without time zone",
        "timetz" | "time with time zone" => "time with time zone",
        "timestamp" | "timestamp without time zone" => "timestamp without time zone",
        "timestamptz" | "timestamp with time zone" => "timestamp with time zone",
        "bit" => "bit",
        "varbit" | "bit varying" => "bit varying",
        "inet" => "inet",
        "cidr" => "cidr",
        "macaddr" => "macaddr",
        "macaddr8" => "macaddr8",
        "tsvector" => "tsvector",
        "tsquery" => "tsquery",
        _ => return None,
    })
}

/// 서버가 내장 함수를 두는 스키마인가. 다른 스키마로 한정한 이름은 내장 함수를 가리키지 않는다.
///
/// `sys`는 SQL Server·Oracle의 시스템 스키마지만 PostgreSQL에서는 사용자가 만들 수 있는 이름이다.
/// Oracle과 Db2는 같은 접기 규칙이라 두 서버의 시스템 스키마를 함께 본다.
pub(crate) fn is_builtin_schema(folding: Folding, mssql: bool, schema: &str) -> bool {
    match folding {
        Folding::AsciiLower => ["pg_catalog", "information_schema"].contains(&schema),
        Folding::Upper => ["SYS", "SYSIBM", "SYSFUN"].contains(&schema),
        Folding::Preserve => mssql && schema.eq_ignore_ascii_case("sys"),
    }
}

/// 사용자 routine이 호출의 인자 수를 받을 수 있는 정도.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    Exact,
    /// 매개변수가 더 많거나 시그니처를 모른다. 기본값이 있으면 부를 수 있다.
    Possible,
    No,
}

/// 정점 id의 시그니처(`s.f(integer, text)`)가 받는 입력 매개변수들. 시그니처가 없으면 None이다.
fn input_parameters<'a>(graph: &Graph, id: &'a VertexId) -> Option<Vec<&'a str>> {
    let base = graph
        .vertex(id)
        .map(|vertex| VertexId::object(&vertex.schema, &vertex.name));
    let signature = base
        .as_ref()
        .and_then(|base| id.as_str().strip_prefix(base.as_str()))
        .and_then(|rest| rest.strip_prefix('('))
        .and_then(|rest| rest.rfind(')').map(|end| &rest[..end]))?;
    let parameters = split_top_level_commas(signature).into_iter().map(str::trim);
    Some(
        parameters
            .filter(|parameter| !parameter.is_empty() && !has_mode(parameter, "OUT"))
            .collect(),
    )
}

/// 매개변수가 `VARIADIC` 같은 방향 단어로 시작하는가.
fn has_mode(parameter: &str, mode: &str) -> bool {
    parameter
        .split_whitespace()
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case(mode))
}

/// 정점 id의 시그니처로 인자 수를 맞춰 본다.
fn fit(graph: &Graph, id: &VertexId, arguments: usize) -> Fit {
    let Some(parameters) = input_parameters(graph, id) else {
        // 인자 없는 함수의 id에는 괄호가 없고, 시그니처를 싣지 않은 문서도 그렇다.
        return if arguments == 0 {
            Fit::Exact
        } else {
            Fit::Possible
        };
    };
    let variadic = parameters
        .last()
        .is_some_and(|parameter| has_mode(parameter, "VARIADIC"));
    match arguments.cmp(&parameters.len()) {
        std::cmp::Ordering::Equal => Fit::Exact,
        std::cmp::Ordering::Less => Fit::Possible,
        std::cmp::Ordering::Greater if variadic => Fit::Exact,
        std::cmp::Ordering::Greater => Fit::No,
    }
}

/// 매개변수 하나가 이 타입의 인자를 받을 수 없다고 증명되는가.
///
/// `regclass`는 `oid`로만 암시 변환된다. 그 밖의 내장 타입은 받지 못하지만 도메인·사용자 타입·다형 타입은 받을 수
/// 있다. 모르는 타입을 "받지 못한다"로 보면 실제로 부르는 함수가 후보에서 빠져 삭제 후보가 된다.
fn rejects(parameter: &str, argument: &str) -> bool {
    if argument != "regclass" {
        return false;
    }
    let variadic = has_mode(parameter, "VARIADIC");
    let moded = variadic || has_mode(parameter, "IN") || has_mode(parameter, "INOUT");
    let declared = match parameter.split_once(char::is_whitespace) {
        Some((_, declared)) if moded => declared.trim(),
        _ => parameter.trim(),
    };
    // 펼쳐 넘긴 가변 인자는 배열이 아니라 원소 타입과 맞춘다. 가변이 아닌 배열은 스칼라를 받지 못한다.
    let declared = match declared.strip_suffix("[]") {
        Some(element) if variadic => element,
        Some(_) => return true,
        None => declared,
    };
    // 시그니처에는 타입 앞에 매개변수 이름이 올 수 있다(`value character varying`).
    let known = known_type(declared).or_else(|| {
        let (_, after) = name_part(declared, Folding::Preserve)?;
        after
            .starts_with(char::is_whitespace)
            .then(|| known_type(after))?
    });
    known.is_some_and(|known| !matches!(known, "regclass" | "oid"))
}

/// 타입을 아는 인자 가운데 이 routine의 매개변수가 받지 못하는 것이 있는가. 시그니처를 모르면 없다고 본다.
fn rejects_any(graph: &Graph, id: &VertexId, arguments: &CallArguments) -> bool {
    let Some(parameters) = input_parameters(graph, id) else {
        return false;
    };
    let last = parameters
        .last()
        .filter(|parameter| has_mode(parameter, "VARIADIC"));
    arguments.0.iter().enumerate().any(|(index, argument)| {
        let parameter = parameters.get(index).or(last);
        matches!((parameter, argument), (Some(parameter), Some(argument)) if rejects(parameter, argument))
    })
}

/// PostgreSQL에서 내장 함수와 이름이 같은 호출이 부르는 대상.
pub(crate) enum Choice {
    /// 내장 함수만 받을 수 있다.
    Builtin,
    /// 사용자 routine만 받을 수 있다. 인자 수가 맞는 것이 없으면 [`RoutineHit::None`]이다.
    User(RoutineHit),
    /// 내장 함수와 이 사용자 routine들이 모두 받을 수 있다. 인자 타입을 몰라 고르지 못한다.
    Undecided(Vec<VertexId>),
}

/// 이름으로 찾은 사용자 routine들과 내장 함수 가운데 호출의 인자를 받을 수 있는 것을 고른다.
pub(crate) fn choose(
    graph: &Graph,
    name: &str,
    arguments: &CallArguments,
    hits: impl IntoIterator<Item = RoutineHit>,
) -> Choice {
    // 내장 호출이 성립하는지부터 가린다. 내장 함수가 받지 못하면 어떤 타입의 사용자 함수든 그 호출의 대상이다.
    let builtin = postgres_builtin_takes(name, arguments);
    // 시퀀스 함수만 `regclass`를 그대로 받는다. 다른 내장 함수에서는 타입으로 후보를 버리지 않는다.
    let typed = builtin && !sequence_parameters(name).is_empty();
    let mut candidates: Vec<VertexId> = hits
        .into_iter()
        .flat_map(|hit| match hit {
            RoutineHit::One(id) => vec![id],
            RoutineHit::Ambiguous(ids) => ids,
            RoutineHit::None => Vec::new(),
        })
        .filter(|id| fit(graph, id, arguments.count()) != Fit::No)
        .filter(|id| !typed || !rejects_any(graph, id, arguments))
        .collect();
    candidates.sort();
    candidates.dedup();
    match (candidates.len(), builtin) {
        (0, true) => Choice::Builtin,
        (0, false) => Choice::User(RoutineHit::None),
        (_, true) => Choice::Undecided(candidates),
        (1, false) => Choice::User(RoutineHit::One(candidates.remove(0))),
        (_, false) => Choice::User(RoutineHit::Ambiguous(candidates)),
    }
}

/// 내장 함수와 이름이 같은 호출을 카탈로그의 사용자 routine과 맞춰 본다. 후보를 고르지 못했으면 참이다.
///
/// 인자 수가 내장 함수와 맞지 않으면 사용자 routine만 부를 수 있다. 내장 함수도 받을 수 있는 인자 수면
/// 서버는 인자 타입까지 보고 고르는데 몸체만으로는 타입을 모르므로, 후보로 남기고 간선은 만들지 않는다.
/// 맞는 사용자 routine이 없으면 내장 호출이라 아무것도 남기지 않는다.
pub(crate) fn apply_builtin_calls(
    graph: &mut Graph,
    namespace: Namespace<'_>,
    from: &VertexId,
    calls: &[BuiltinCall],
    out: CallNotes<'_>,
    catalog: &scope::CatalogIndex<'_>,
) -> bool {
    let mut ambiguous = false;
    for call in calls {
        let lookup = catalog.lookup(false).for_routines();
        let hits = match namespace.search_path {
            Some(path) if !call.path_changed => {
                // 이름이 없을 때 경로의 누락을 기록하지 않게, 닿는 스키마에 이름이 있는지 먼저 본다.
                let known = path.collected().any(|schema| {
                    !matches!(
                        resolve_routine(graph, schema, &call.name, lookup),
                        RoutineHit::None
                    )
                });
                if !known {
                    continue;
                }
                path.routine_hit(graph, &call.name, lookup)
                    .into_iter()
                    .collect()
            }
            _ => catalog
                .schema_names()
                .map(|schema| resolve_routine(graph, schema, &call.name, lookup))
                .collect::<Vec<_>>(),
        };
        let (candidates, builtin) = match choose(graph, &call.name, &call.arguments, hits) {
            Choice::Builtin | Choice::User(RoutineHit::None) => continue,
            Choice::User(RoutineHit::One(id)) if !call.path_changed => {
                graph.add_edge(body_edge(from, id, EdgeKind::Calls));
                continue;
            }
            Choice::User(RoutineHit::One(id)) => (vec![id], false),
            Choice::User(RoutineHit::Ambiguous(ids)) => (ids, false),
            Choice::Undecided(ids) => (ids, true),
        };
        ambiguous = true;
        let choices = if builtin {
            "the built-in function or a user overload"
        } else {
            "one of several user overloads"
        };
        let message = format!(
            "{from} calls {} with {} argument(s), which may be {choices} ({} candidate(s)); edge omitted",
            call.name,
            call.arguments.count(),
            candidates.len()
        );
        out.diagnostics.push(
            schemagraph_core::Diagnostic::new("SG_BODY_PARTIAL", message.clone(), None)
                .with_candidates(candidates),
        );
        out.notes.push(message);
    }
    ambiguous
}

/// PostgreSQL 내장 함수가 이 호출을 받을 수 있는가.
///
/// 인자 수를 적어 두지 않은 이름은 어떤 수든 받을 수 있다고 본다. 표에서 빠졌다는 사실로 내장 함수가 없다고
/// 단정하면 `decode(text, text)` 호출이 인자 수만 같은 사용자 함수로 확정된다. 타입은 시퀀스 함수만 본다.
fn postgres_builtin_takes(name: &str, arguments: &CallArguments) -> bool {
    let count = match postgres_builtin_arguments(name) {
        Some((least, most)) => (least..=most).contains(&arguments.count()),
        None => !is_absent_from_postgres(name),
    };
    count
        && sequence_parameters(name)
            .iter()
            .zip(&arguments.0)
            .all(|(accepted, argument)| argument.is_none_or(|known| accepted.contains(&known)))
}

/// 시퀀스 내장 함수의 매개변수마다 암시 변환으로 받는 타입. 다른 이름은 빈 목록이다.
///
/// `regclass → bigint`는 대입 변환이라 `setval(regclass, regclass)`를 내장 함수가 받지 못한다. 변환 여부가
/// 불확실한 문자 타입은 받는 쪽에 둔다 — 후보가 늘 뿐 사용자 함수가 사라지지 않는다.
fn sequence_parameters(name: &str) -> &'static [&'static [&'static str]] {
    const REGCLASS: &[&str] = &[
        "regclass",
        "oid",
        "smallint",
        "integer",
        "bigint",
        "text",
        "character varying",
        "character",
        "name",
        "\"char\"",
    ];
    const BIGINT: &[&str] = &["smallint", "integer", "bigint"];
    match name {
        "nextval" | "currval" => &[REGCLASS],
        "setval" => &[REGCLASS, BIGINT, &["boolean"]],
        _ => &[],
    }
}

/// 방언에서 내장 함수로 해석할 수 있는 이름인가. PostgreSQL은 공통 목록 밖의 내장 함수도 본다.
pub(crate) fn is_builtin_name(folding: Folding, name: &str) -> bool {
    is_builtin_function(name)
        || (folding == Folding::AsciiLower && postgres_builtin_arguments(name).is_some())
}

/// [`is_builtin_function`]에 있지만 PostgreSQL에는 없는 이름인가.
///
/// 그 목록은 모든 방언을 섞은 것이라 `nvl`처럼 PostgreSQL에서는 사용자 함수일 수밖에 없는 이름이 있다.
fn is_absent_from_postgres(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "adddate"
            | "checksum_agg"
            | "compress"
            | "count_big"
            | "curdate"
            | "curtime"
            | "database"
            | "date_format"
            | "date_sub"
            | "datediff"
            | "day"
            | "dayofmonth"
            | "dayofweek"
            | "dayofyear"
            | "from_unixtime"
            | "get_lock"
            | "group_concat"
            | "grouping_id"
            | "hour"
            | "if"
            | "ifnull"
            | "iif"
            | "inet_aton"
            | "inet_ntoa"
            | "instr"
            | "is_ipv4"
            | "is_ipv6"
            | "isnull"
            | "json_contains"
            | "json_extract"
            | "json_insert"
            | "json_keys"
            | "json_length"
            | "json_quote"
            | "json_remove"
            | "json_replace"
            | "json_search"
            | "json_set"
            | "json_unquote"
            | "json_valid"
            | "last_day"
            | "lcase"
            | "listagg"
            | "locate"
            | "log2"
            | "makedate"
            | "maketime"
            | "minute"
            | "month"
            | "name_const"
            | "nvl"
            | "nvl2"
            | "ord"
            | "quarter"
            | "rand"
            | "release_lock"
            | "schema"
            | "sec_to_time"
            | "second"
            | "sha1"
            | "sha2"
            | "sleep"
            | "soundex"
            | "str_to_date"
            | "subdate"
            | "time_to_sec"
            | "timediff"
            | "timestampadd"
            | "timestampdiff"
            | "to_interval"
            | "truncate"
            | "typeof"
            | "ucase"
            | "uncompress"
            | "unix_timestamp"
            | "week"
            | "weekday"
            | "year"
    )
}

/// PostgreSQL 내장 함수가 받는 인자 수의 범위. 적어 두지 않은 이름은 None이다.
///
/// 서버 버전마다 오버로드가 늘었으므로 가장 넓은 범위를 쓴다. 넓으면 후보로 남을 뿐 틀린 간선이 되지 않는다.
fn postgres_builtin_arguments(name: &str) -> Option<(usize, usize)> {
    const ANY: usize = usize::MAX;
    Some(match name.to_ascii_lowercase().as_str() {
        "now"
        | "pi"
        | "version"
        | "current_user"
        | "session_user"
        | "system_user"
        | "user"
        | "current_schema"
        | "current_catalog"
        | "current_date"
        | "inet_client_addr"
        | "inet_server_addr"
        | "pg_backend_pid"
        | "pg_postmaster_start_time"
        | "pg_conf_load_time"
        | "pg_is_in_recovery"
        | "txid_current"
        | "pg_current_xact_id" => (0, 0),
        "count" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => (0, 1),
        "random" => (0, 2),
        "sum"
        | "avg"
        | "min"
        | "max"
        | "abs"
        | "ceil"
        | "ceiling"
        | "floor"
        | "sqrt"
        | "exp"
        | "ln"
        | "log10"
        | "sign"
        | "stddev"
        | "stddev_pop"
        | "stddev_samp"
        | "var_pop"
        | "var_samp"
        | "variance"
        | "char_length"
        | "character_length"
        | "octet_length"
        | "upper"
        | "lower"
        | "reverse"
        | "ascii"
        | "chr"
        | "char"
        | "quote_ident"
        | "quote_literal"
        | "initcap"
        | "to_hex"
        | "md5"
        | "array_agg"
        | "uuid"
        | "pg_typeof"
        | "current_schemas"
        | "to_json"
        | "to_jsonb"
        | "json_agg"
        | "jsonb_agg"
        | "ntile"
        | "first_value"
        | "last_value"
        | "crc32"
        | "pg_sleep"
        | "cardinality"
        | "pg_get_userbyid"
        | "pg_table_is_visible"
        | "pg_function_is_visible" => (1, 1),
        "round" | "log" | "length" | "trim" | "ltrim" | "rtrim" | "btrim" | "age"
        | "to_timestamp" | "current_setting" | "json_object" | "row_to_json"
        | "obj_description" => (1, 2),
        "lag" | "lead" => (1, 3),
        "mod" | "power" | "pow" | "position" | "repeat" | "left" | "right" | "strpos"
        | "string_agg" | "nullif" | "to_date" | "to_char" | "to_number" | "extract"
        | "nth_value" | "array_length" | "format_type" | "col_description"
        | "shobj_description" => (2, 2),
        "substring"
        | "substr"
        | "lpad"
        | "rpad"
        | "date_trunc"
        | "date_add"
        | "string_to_array"
        | "array_to_string"
        | "regexp_matches"
        | "has_table_privilege"
        | "has_schema_privilege"
        | "pg_get_expr" => (2, 3),
        // PostgreSQL 16부터 시간대를 받는 네 인자 오버로드가 있다.
        "generate_series" => (2, 4),
        "replace" | "translate" | "split_part" | "make_date" | "make_time" | "set_config" => (3, 3),
        "regexp_replace" => (3, 6),
        "make_timestamp" => (6, 6),
        "greatest"
        | "least"
        | "coalesce"
        | "concat"
        | "concat_ws"
        | "format"
        | "grouping"
        | "unnest"
        | "json_extract_path"
        | "json_extract_path_text"
        | "jsonb_extract_path"
        | "jsonb_extract_path_text" => (1, ANY),
        "jsonb_build_object" | "jsonb_build_array" | "json_array" | "json_value" | "json_query"
        | "row_number" | "rank" | "dense_rank" | "cume_dist" | "percent_rank" | "exists"
        | "case" | "cast" => (0, ANY),
        // 시퀀스 함수. 인자 수가 다르면 같은 이름의 사용자 함수다.
        "lastval" => (0, 0),
        "nextval" | "currval" => (1, 1),
        "setval" => (2, 3),
        // 아래는 공통 목록([`is_builtin_function`])에 없는 이름이다.
        "clock_timestamp"
        | "statement_timestamp"
        | "transaction_timestamp"
        | "timeofday"
        | "gen_random_uuid"
        | "uuidv4"
        | "pg_current_wal_lsn"
        | "pg_current_snapshot"
        | "txid_current_snapshot"
        | "pg_trigger_depth"
        | "inet_client_port"
        | "inet_server_port"
        | "current_role"
        | "current_query" => (0, 0),
        "uuidv7" => (0, 1),
        "random_normal" => (0, 2),
        "sin"
        | "cos"
        | "tan"
        | "cot"
        | "asin"
        | "acos"
        | "atan"
        | "sinh"
        | "cosh"
        | "tanh"
        | "asinh"
        | "acosh"
        | "atanh"
        | "sind"
        | "cosd"
        | "tand"
        | "cotd"
        | "asind"
        | "acosd"
        | "atand"
        | "degrees"
        | "radians"
        | "cbrt"
        | "factorial"
        | "scale"
        | "min_scale"
        | "trim_scale"
        | "setseed"
        | "erf"
        | "erfc"
        | "bit_length"
        | "bit_count"
        | "sha224"
        | "sha256"
        | "sha384"
        | "sha512"
        | "crc32c"
        | "to_bin"
        | "to_oct"
        | "quote_nullable"
        | "unistr"
        | "casefold"
        | "array_ndims"
        | "array_dims"
        | "array_reverse"
        | "isempty"
        | "lower_inc"
        | "upper_inc"
        | "lower_inf"
        | "upper_inf"
        | "multirange"
        | "isfinite"
        | "justify_days"
        | "justify_hours"
        | "justify_interval"
        | "bool_and"
        | "bool_or"
        | "every"
        | "any_value"
        | "bit_and"
        | "bit_or"
        | "bit_xor"
        | "range_agg"
        | "range_intersect_agg"
        | "xmlagg"
        | "json_array_length"
        | "jsonb_array_length"
        | "json_typeof"
        | "jsonb_typeof"
        | "json_object_keys"
        | "jsonb_object_keys"
        | "json_array_elements"
        | "jsonb_array_elements"
        | "json_array_elements_text"
        | "jsonb_array_elements_text"
        | "json_each"
        | "jsonb_each"
        | "json_each_text"
        | "jsonb_each_text"
        | "json_to_record"
        | "jsonb_to_record"
        | "json_to_recordset"
        | "jsonb_to_recordset"
        | "jsonb_pretty"
        | "to_regclass"
        | "to_regproc"
        | "to_regprocedure"
        | "to_regtype"
        | "to_regnamespace"
        | "to_regrole"
        | "host"
        | "hostmask"
        | "netmask"
        | "network"
        | "broadcast"
        | "family"
        | "masklen"
        | "text"
        | "percentile_cont"
        | "percentile_disc"
        | "pg_get_functiondef"
        | "pg_get_function_arguments"
        | "pg_total_relation_size"
        | "pg_table_size"
        | "pg_indexes_size"
        | "pg_database_size"
        | "pg_size_pretty"
        | "pg_size_bytes"
        | "pg_column_size"
        | "pg_cancel_backend"
        | "pg_sleep_for"
        | "pg_sleep_until"
        | "lo_unlink" => (1, 1),
        "range_merge"
        | "timezone"
        | "json_strip_nulls"
        | "jsonb_strip_nulls"
        | "jsonb_object"
        | "normalize"
        | "parse_ident"
        | "pg_get_triggerdef"
        | "pg_get_constraintdef"
        | "pg_get_viewdef"
        | "pg_relation_size"
        | "pg_terminate_backend"
        | "pg_advisory_lock"
        | "pg_advisory_xact_lock"
        | "pg_try_advisory_lock"
        | "pg_try_advisory_xact_lock"
        | "pg_advisory_unlock"
        | "to_tsvector"
        | "to_tsquery"
        | "plainto_tsquery"
        | "phraseto_tsquery"
        | "websearch_to_tsquery" => (1, 2),
        "array_sort" | "pg_get_indexdef" => (1, 3),
        "encode"
        | "decode"
        | "div"
        | "atan2"
        | "atan2d"
        | "gcd"
        | "lcm"
        | "starts_with"
        | "get_bit"
        | "get_byte"
        | "array_append"
        | "array_prepend"
        | "array_cat"
        | "array_remove"
        | "array_lower"
        | "array_upper"
        | "array_positions"
        | "trim_array"
        | "array_sample"
        | "convert_from"
        | "convert_to"
        | "date_part"
        | "json_object_agg"
        | "jsonb_object_agg"
        | "pg_get_serial_sequence"
        | "pg_notify"
        | "covar_pop"
        | "covar_samp"
        | "corr"
        | "regr_slope"
        | "regr_intercept"
        | "regr_count"
        | "regr_r2"
        | "regr_avgx"
        | "regr_avgy"
        | "regr_sxx"
        | "regr_syy"
        | "regr_sxy" => (2, 2),
        "date_subtract"
        | "array_position"
        | "array_fill"
        | "regexp_match"
        | "regexp_split_to_table"
        | "regexp_split_to_array"
        | "regexp_like"
        | "string_to_table"
        | "json_populate_record"
        | "jsonb_populate_record"
        | "json_populate_recordset"
        | "jsonb_populate_recordset"
        | "int4range"
        | "int8range"
        | "numrange"
        | "tsrange"
        | "tstzrange"
        | "daterange"
        | "setweight"
        | "has_function_privilege"
        | "has_sequence_privilege"
        | "has_database_privilege"
        | "pg_has_role" => (2, 3),
        "width_bucket"
        | "regexp_count"
        | "jsonb_path_exists"
        | "jsonb_path_match"
        | "jsonb_path_query"
        | "jsonb_path_query_array"
        | "jsonb_path_query_first"
        | "ts_rank"
        | "ts_rank_cd"
        | "ts_headline" => (2, 4),
        "regexp_substr" => (2, 6),
        "regexp_instr" => (2, 7),
        "convert" | "date_bin" | "array_replace" | "set_bit" | "set_byte" => (3, 3),
        "overlay" | "jsonb_set" | "jsonb_insert" | "has_column_privilege" => (3, 4),
        "jsonb_set_lax" => (3, 5),
        "make_timestamptz" => (6, 7),
        "make_interval" => (0, 7),
        "num_nulls" | "num_nonnulls" | "json_build_object" | "json_build_array" => (0, ANY),
        _ => return None,
    })
}

/// 내장 함수 이름 — 이 목록에 있으면 routine 해석·한계 보고 모두 건너뛴다.
/// 빠진 내장 함수는 "카탈로그에 없음" notes로 가는데 그것이 정직하다:
/// 실제로 그래프에 없는 호출이므로, 소비자가 내장 함수로 판별할 수 있다.
pub(crate) fn is_builtin_function(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        // 집계·수학
        "count" | "sum" | "avg" | "min" | "max" | "abs" | "ceil" | "ceiling" | "floor"
            | "round" | "truncate" | "mod" | "power" | "pow" | "sqrt" | "exp" | "ln" | "log"
            | "log2" | "log10" | "sign" | "pi" | "rand" | "random" | "greatest" | "least"
            | "stddev" | "stddev_pop" | "stddev_samp" | "var_pop" | "var_samp" | "variance"
            // 문자열
            | "concat" | "concat_ws" | "substring" | "substr" | "position" | "length"
            | "char_length" | "character_length" | "octet_length" | "upper" | "lower" | "ucase"
            | "lcase" | "trim" | "ltrim" | "rtrim" | "btrim" | "replace" | "reverse" | "repeat"
            | "left" | "right" | "lpad" | "rpad" | "instr" | "locate" | "ascii" | "chr" | "char"
            | "ord" | "soundex" | "format" | "quote_ident" | "quote_literal" | "translate"
            | "initcap" | "split_part" | "strpos" | "to_hex" | "md5" | "string_agg"
            | "group_concat" | "array_agg" | "listagg"
            // 널·조건
            | "coalesce" | "nullif" | "ifnull" | "isnull" | "nvl" | "nvl2" | "if" | "iif"
            | "decode" | "case" | "exists"
            // 날짜·시각
            | "now" | "curdate" | "curtime" | "current_date" | "current_time"
            | "current_timestamp" | "localtime" | "localtimestamp" | "date_add" | "date_sub"
            | "datediff" | "timestampdiff" | "timestampadd" | "date_format" | "str_to_date"
            | "extract" | "year" | "month" | "day" | "hour" | "minute" | "second" | "week"
            | "quarter" | "dayofyear" | "dayofmonth" | "dayofweek" | "weekday" | "last_day"
            | "adddate" | "subdate" | "makedate" | "maketime" | "unix_timestamp"
            | "from_unixtime" | "sec_to_time" | "time_to_sec" | "timediff" | "date_trunc"
            | "age" | "make_date" | "make_time" | "make_timestamp" | "to_date"
            | "to_timestamp" | "to_char" | "to_number" | "to_interval"
            // 형변환·정체성·컨텍스트
            | "cast" | "convert" | "current_user" | "session_user" | "system_user" | "user"
            | "database" | "schema" | "version" | "uuid" | "typeof" | "pg_typeof"
            | "current_schema" | "current_schemas" | "current_catalog" | "current_setting"
            | "set_config" | "inet_client_addr" | "inet_server_addr" | "pg_backend_pid"
            | "pg_postmaster_start_time" | "pg_conf_load_time" | "pg_is_in_recovery"
            // JSON
            | "json_extract" | "json_set" | "json_insert" | "json_replace" | "json_remove"
            | "json_contains" | "json_valid" | "json_length" | "json_keys" | "json_array"
            | "json_object" | "json_quote" | "json_unquote" | "json_search" | "json_value"
            | "json_query" | "jsonb_build_object" | "jsonb_build_array" | "to_json"
            | "to_jsonb" | "row_to_json" | "json_agg" | "jsonb_agg" | "json_extract_path"
            | "json_extract_path_text" | "jsonb_extract_path" | "jsonb_extract_path_text"
            // 윈도우·순위
            | "row_number" | "rank" | "dense_rank" | "ntile" | "lag" | "lead" | "first_value"
            | "last_value" | "nth_value" | "cume_dist" | "percent_rank"
            // 기타 흔한 것
            | "count_big" | "checksum_agg" | "grouping" | "grouping_id" | "sha1" | "sha2"
            | "compress" | "uncompress" | "crc32" | "inet_aton" | "inet_ntoa" | "is_ipv4"
            | "is_ipv6" | "name_const" | "sleep" | "get_lock" | "release_lock" | "pg_sleep"
            | "generate_series" | "unnest" | "array_length" | "cardinality" | "string_to_array"
            | "array_to_string" | "regexp_replace" | "regexp_matches" | "pg_get_userbyid"
            | "pg_table_is_visible" | "pg_function_is_visible" | "has_table_privilege"
            | "has_schema_privilege" | "pg_get_expr" | "format_type" | "obj_description"
            | "col_description" | "shobj_description" | "txid_current" | "pg_current_xact_id"
    )
}
