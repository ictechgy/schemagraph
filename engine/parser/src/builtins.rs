//! 내장 함수와 이름이 같은 호출이 사용자 routine을 부르는지 가른다.
//!
//! 이름만 보고 내장으로 넘기면 `search_path`로 닿는 사용자 함수의 호출이 소리 없이 빠지고, 그 함수가
//! 의존자 없는 후보로 보고된다. 카탈로그에 같은 이름의 routine이 있을 때만 인자 수로 다시 본다.

use std::collections::HashSet;
use std::hash::Hash;

use schemagraph_core::{EdgeKind, Graph, VertexId, VertexKind};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, Value,
};

use super::identifiers::{name_part, Folding};
use super::{body_edge, resolve_routine, scope, split_top_level_commas};
use super::{CallNotes, Namespace, RoutineHit};

/// 이름으로 적은 routine 호출.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RoutineCall {
    pub(crate) schema: Option<String>,
    pub(crate) name: String,
    /// 호출에 적은 인자들. trigger의 `EXECUTE FUNCTION f('x')`처럼 인자가 함수에 전달되지 않거나 오버로드를 인자
    /// 수로 가르지 않는 방언이면 None이다.
    pub(crate) arguments: Option<CallArguments>,
}

/// 내장 함수와 이름이 같은 호출.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct BuiltinCall {
    /// 적은 시스템 스키마(`pg_catalog.lower(x)`). 한 부분 이름이면 None이다.
    pub(crate) system_schema: Option<String>,
    pub(crate) name: String,
    pub(crate) arguments: CallArguments,
    /// 몸체가 `search_path`를 바꾼 뒤의 호출인가. 선언한 경로로 찾을 수 없다.
    pub(crate) path_changed: bool,
}

/// 서로 다른 호출을 처음 나온 순서대로 모은다. 같은 호출인지는 해시로 찾아 호출 수의 제곱이 되지 않게 한다.
#[derive(Debug)]
pub(crate) struct Calls<T> {
    ordered: Vec<T>,
    seen: HashSet<T>,
}

impl<T> Default for Calls<T> {
    fn default() -> Self {
        Self {
            ordered: Vec::new(),
            seen: HashSet::new(),
        }
    }
}

impl<T: Clone + Eq + Hash> Calls<T> {
    pub(crate) fn record(&mut self, call: T) {
        if !self.seen.contains(&call) {
            self.seen.insert(call.clone());
            self.ordered.push(call);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.ordered.iter()
    }
}

/// 호출에 적은 인자 수.
pub(crate) fn argument_count(arguments: &FunctionArguments) -> usize {
    match arguments {
        FunctionArguments::None => 0,
        FunctionArguments::Subquery(_) => 1,
        FunctionArguments::List(list) => list.args.len(),
    }
}

/// 타입 이름으로 내장 타입임을 아는 인자의 타입.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ArgumentType {
    name: &'static str,
    /// `regclass`처럼 `search_path`로 찾는 이름인가. 앞 스키마에 같은 이름의 사용자 타입이나 도메인이 있으면
    /// 그것을 가리킨다. `integer` 같은 문법 키워드와 `pg_catalog.regclass`는 언제나 내장 타입이다.
    shadowable: bool,
}

/// 호출에 적은 인자들.
///
/// 타입으로 대상을 고르는 이름은 시퀀스 함수뿐이라 그 호출만 인자마다 타입을 담는다. 다른 호출은 인자 수만 담아
/// `concat`에 인자를 수만 개 적은 몸체도 메모리를 인자 수만큼 쓰지 않는다.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CallArguments {
    pub(crate) count: usize,
    /// 식만 보고 아는 인자 타입. 모르는 인자는 None이다.
    types: Vec<Option<ArgumentType>>,
    /// 마지막 인자가 배열을 펼치지 않고 넘기는 `VARIADIC` 인자인가.
    variadic: bool,
}

impl CallArguments {
    pub(crate) fn of(name: &ObjectName, arguments: &FunctionArguments) -> Self {
        match arguments {
            FunctionArguments::List(list) => Self::listed(name, &list.args),
            // 괄호 없는 이름과 서브쿼리 인자.
            other => Self {
                count: argument_count(other),
                types: Vec::new(),
                variadic: false,
            },
        }
    }

    /// FROM 절의 테이블 함수처럼 인자 목록만 있는 호출.
    pub(crate) fn listed(name: &ObjectName, arguments: &[FunctionArg]) -> Self {
        let typed = name
            .0
            .last()
            .and_then(|part| part.as_ident())
            .is_some_and(|name| !sequence_parameters(&name.value.to_ascii_lowercase()).is_empty());
        // `count(*)`의 `*`는 인자가 아니라 인자 없는 집계를 부르는 문법이다. `count(t.*)`는 행 하나를 넘긴다.
        let star = matches!(arguments, [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)]);
        Self {
            count: if star { 0 } else { arguments.len() },
            types: if typed {
                arguments.iter().map(argument_type).collect()
            } else {
                Vec::new()
            },
            variadic: arguments.last().is_some_and(is_variadic),
        }
    }

    /// 앞 스키마의 사용자 타입이 가릴 수 있는 이름을 모르는 타입으로 바꾼다.
    pub(crate) fn seen_through(mut self, types_shadowed: bool) -> Self {
        if types_shadowed {
            for argument in &mut self.types {
                *argument = argument.filter(|known| !known.shadowable);
            }
        }
        self
    }

    fn type_names(&self) -> impl Iterator<Item = Option<&'static str>> + '_ {
        self.types
            .iter()
            .map(|argument| argument.map(|known| known.name))
    }
}

/// `VARIADIC` 인자를 sqlparser가 읽는 이름 붙은 인자로 바꿀 때 쓰는 이름. 원문에는 제어 문자(U+0001)를 지워
/// 두므로 원문의 이름과 겹치지 않는다(`parse_limits::parse_expression`).
pub(crate) const VARIADIC_MARKER: &str = "\u{1}variadic";

fn is_variadic(argument: &FunctionArg) -> bool {
    matches!(argument, FunctionArg::ExprNamed { name: Expr::Identifier(name), .. }
        | FunctionArg::Named { name, .. } if name.value == VARIADIC_MARKER)
}

/// 시퀀스 내장 함수가 이 호출을 받을 수 있는가. `types_shadowed`이면 가려질 수 있는 타입 이름을 믿지 않는다.
pub(crate) fn sequence_function_takes(
    name: &str,
    arguments: &FunctionArguments,
    types_shadowed: bool,
) -> bool {
    let name = ObjectName::from(vec![sqlparser::ast::Ident::new(name)]);
    let arguments = CallArguments::of(&name, arguments).seen_through(types_shadowed);
    postgres_builtin_takes(&name.to_string(), &arguments)
}

/// 식이 `regclass`로 적은 이름 리터럴(`'s.q'::regclass`)이면 그 이름이다. 서버는 그 객체에 의존을 기록한다.
pub(crate) fn regclass_literal(expression: &Expr) -> Option<&str> {
    let (data_type, value) = match expression {
        Expr::Cast {
            expr, data_type, ..
        } => match expr.as_ref() {
            Expr::Value(value) => (data_type, &value.value),
            _ => return None,
        },
        Expr::TypedString { data_type, value } => (data_type, &value.value),
        _ => return None,
    };
    match (known_type(&data_type.to_string())?.name, value) {
        ("regclass", Value::SingleQuotedString(text)) => Some(text),
        _ => None,
    }
}

/// 식에 적힌 것만으로 정해지는 인자 타입. 이름으로 넘긴 인자는 어느 매개변수의 값인지 몰라 None이다.
fn argument_type(argument: &FunctionArg) -> Option<ArgumentType> {
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(expression)) = argument else {
        return None;
    };
    let mut expression = expression;
    while let Expr::Nested(inner) = expression {
        expression = inner;
    }
    let literal = |name| {
        Some(ArgumentType {
            name,
            shadowable: false,
        })
    };
    match expression {
        Expr::Cast { data_type, .. } | Expr::TypedString { data_type, .. } => {
            known_type(&data_type.to_string())
        }
        Expr::Value(value) => match &value.value {
            Value::Boolean(_) => literal("boolean"),
            Value::Number(number, _) if number.contains(['.', 'e', 'E']) => literal("numeric"),
            _ => None,
        },
        _ => None,
    }
}

/// PostgreSQL 내장 타입 이름을 정식 이름으로 바꾼다. 도메인과 사용자 타입을 비롯해 표에 없는 이름은 None이다.
fn known_type(written: &str) -> Option<ArgumentType> {
    let written = written.trim();
    // 내장 `"char"`만 따옴표가 붙는다. 다른 인용 이름은 사용자 타입이다.
    if written == "\"char\"" {
        return Some(ArgumentType {
            name: "\"char\"",
            shadowable: true,
        });
    }
    let lower = written.to_ascii_lowercase();
    let qualified = lower.strip_prefix("pg_catalog.");
    let lower = qualified.unwrap_or(&lower);
    // `timestamp(3) with time zone`의 길이·정밀도는 타입을 바꾸지 않는다.
    let name = match (lower.find('('), lower.find(')')) {
        (Some(open), Some(close)) if open < close => {
            format!("{}{}", lower[..open].trim_end(), &lower[close + 1..])
        }
        _ => lower.to_owned(),
    };
    let known = match name.as_str() {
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
    };
    Some(ArgumentType {
        name: known,
        shadowable: qualified.is_none() && !is_type_keyword(&name),
    })
}

/// 문법이 `pg_catalog`의 타입으로 바로 읽는 이름인가. `search_path`의 사용자 타입이 가리지 못한다.
fn is_type_keyword(name: &str) -> bool {
    let first = name.split(' ').next().unwrap_or(name);
    matches!(
        first,
        "bigint"
            | "bit"
            | "boolean"
            | "char"
            | "character"
            | "dec"
            | "decimal"
            | "double"
            | "float"
            | "int"
            | "integer"
            | "interval"
            | "numeric"
            | "real"
            | "smallint"
            | "time"
            | "timestamp"
            | "varchar"
    )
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

/// 정점 id에 적힌 시그니처(`s.f(integer, text)`의 `integer, text`). 없으면 None이다.
fn written_signature<'a>(graph: &Graph, id: &'a VertexId) -> Option<&'a str> {
    let vertex = graph.vertex(id)?;
    let base = VertexId::object(&vertex.schema, &vertex.name);
    let rest = id.as_str().strip_prefix(base.as_str())?.strip_prefix('(')?;
    rest.rfind(')').map(|end| &rest[..end])
}

/// 문서가 밝힌 시그니처. 인자가 없다고 밝힌 routine은 빈 문자열이고, 시그니처를 모르면 None이다.
///
/// 정점 id는 두 경우 모두 `s.f`라 id만 비교하면 모르는 시그니처를 인자 없는 것과 같다고 보게 된다.
pub(crate) fn known_signature<'a>(
    graph: &Graph,
    catalog: &scope::CatalogIndex<'_>,
    id: &'a VertexId,
) -> Option<&'a str> {
    written_signature(graph, id).or_else(|| catalog.takes_no_arguments(graph, id).then_some(""))
}

/// 호출이 값을 적어야 하는 매개변수들. 시그니처가 없으면 None이다.
fn call_parameters<'a>(graph: &Graph, id: &'a VertexId) -> Option<Vec<&'a str>> {
    let signature = written_signature(graph, id)?;
    // 함수 호출에는 OUT 매개변수를 적지 않지만, 프로시저의 `CALL p(1, NULL)`은 그 자리도 적는다.
    let procedure = graph
        .vertex(id)
        .is_some_and(|vertex| vertex.kind == VertexKind::Procedure);
    let parameters = split_top_level_commas(signature).into_iter().map(str::trim);
    Some(
        parameters
            .filter(|parameter| !parameter.is_empty() && (procedure || !has_mode(parameter, "OUT")))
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
fn fit(
    graph: &Graph,
    catalog: &scope::CatalogIndex<'_>,
    id: &VertexId,
    arguments: &CallArguments,
) -> Fit {
    let count = arguments.count;
    let Some(parameters) = call_parameters(graph, id) else {
        // 인자 없는 함수의 id에는 괄호가 없고, 시그니처를 싣지 않은 문서도 그렇다.
        return if count == 0 {
            Fit::Exact
        } else if catalog.takes_no_arguments(graph, id) {
            Fit::No
        } else {
            Fit::Possible
        };
    };
    let variadic = parameters
        .last()
        .is_some_and(|parameter| has_mode(parameter, "VARIADIC"));
    // `VARIADIC` 인자는 가변 매개변수 자리에 배열 하나로 들어간다.
    if arguments.variadic && (!variadic || count > parameters.len()) {
        return Fit::No;
    }
    match count.cmp(&parameters.len()) {
        std::cmp::Ordering::Equal => Fit::Exact,
        std::cmp::Ordering::Less => Fit::Possible,
        std::cmp::Ordering::Greater if variadic => Fit::Exact,
        std::cmp::Ordering::Greater => Fit::No,
    }
}

/// 기본값이 있다고 가정하지 않고도 이 routine이 호출을 받는가. `arguments`가 없으면 인자 없는 호출이다.
pub(crate) fn takes_exactly(
    graph: &Graph,
    catalog: &scope::CatalogIndex<'_>,
    id: &VertexId,
    arguments: Option<&CallArguments>,
) -> bool {
    const NO_ARGUMENTS: CallArguments = CallArguments {
        count: 0,
        types: Vec::new(),
        variadic: false,
    };
    fit(graph, catalog, id, arguments.unwrap_or(&NO_ARGUMENTS)) == Fit::Exact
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
    known.is_some_and(|known| !matches!(known.name, "regclass" | "oid"))
}

/// 타입을 아는 인자 가운데 이 routine의 매개변수가 받지 못하는 것이 있는가. 시그니처를 모르면 없다고 본다.
fn rejects_any(graph: &Graph, id: &VertexId, arguments: &CallArguments) -> bool {
    let Some(parameters) = call_parameters(graph, id) else {
        return false;
    };
    let last = parameters
        .last()
        .filter(|parameter| has_mode(parameter, "VARIADIC"));
    arguments.type_names().enumerate().any(|(index, argument)| {
        let parameter = parameters.get(index).or(last);
        matches!((parameter, argument), (Some(parameter), Some(argument)) if rejects(parameter, argument))
    })
}

/// 이름으로 찾은 routine을 호출의 인자 수로 거른 결과.
pub(crate) enum Narrowed {
    /// 부를 수 있는 routine들. 이름이 문서에 없으면 [`RoutineHit::None`]이다.
    Hit(RoutineHit),
    /// 이름은 있지만 어느 것도 이 인자 수를 받지 못한다. 실제 대상이 문서에 없으므로 후보도 아니다.
    Rejected,
}

/// 이름으로 찾은 routine 가운데 이 호출의 인자 수를 받을 수 없는 것을 뺀다.
pub(crate) fn narrow(
    graph: &Graph,
    catalog: &scope::CatalogIndex<'_>,
    hit: RoutineHit,
    arguments: &CallArguments,
) -> Narrowed {
    let mut fitting = match hit {
        RoutineHit::Ambiguous(all) => all,
        RoutineHit::One(id) => vec![id],
        RoutineHit::None => return Narrowed::Hit(RoutineHit::None),
    };
    fitting.retain(|id| fit(graph, catalog, id, arguments) != Fit::No);
    match fitting.len() {
        0 => Narrowed::Rejected,
        1 => Narrowed::Hit(RoutineHit::One(fitting.remove(0))),
        _ => Narrowed::Hit(RoutineHit::Ambiguous(fitting)),
    }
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
    catalog: &scope::CatalogIndex<'_>,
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
        .filter(|id| fit(graph, catalog, id, arguments) != Fit::No)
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
/// 내장 함수만 받을 수 있으면 아무것도 남기지 않고, 어느 쪽도 받지 못하면 대상이 문서에 없다고 알린다.
pub(crate) fn apply_builtin_calls(
    graph: &mut Graph,
    namespace: Namespace<'_>,
    from: &VertexId,
    calls: &Calls<BuiltinCall>,
    out: CallNotes<'_>,
    catalog: &scope::CatalogIndex<'_>,
) -> bool {
    let mut ambiguous = false;
    for call in calls.iter() {
        let lookup = catalog.lookup(false).for_routines();
        // 몸체가 경로를 바꿨으면 타입 이름도 어느 스키마의 것인지 모른다.
        let shadowed = call.path_changed
            || namespace
                .search_path
                .is_some_and(|path| path.shadows_types());
        let arguments = call.arguments.clone().seen_through(shadowed);
        // 시스템 스키마로 한정한 이름은 사용자 routine을 부를 수 없다.
        if let Some(schema) = &call.system_schema {
            if !system_function_takes(schema, &call.name, &arguments) {
                out.notes.push(format!(
                    "{from} calls {schema}.{} with {} argument(s), which the built-in function does not take; edge omitted",
                    call.name, call.arguments.count
                ));
            }
            continue;
        }
        let hits = match namespace.search_path {
            Some(path) if !call.path_changed => {
                // 이름이 없을 때 경로의 누락을 기록하지 않게, 닿는 스키마에 이름이 있는지 먼저 본다.
                let known = path.collected().any(|schema| {
                    !matches!(
                        resolve_routine(graph, schema, &call.name, lookup),
                        RoutineHit::None
                    )
                });
                known
                    .then(|| {
                        path.routine_hit(graph, catalog, &call.name, Some(&call.arguments), lookup)
                    })
                    .flatten()
                    .into_iter()
                    .collect()
            }
            // 경로가 없는 몸체는 스키마를 설정으로 받은 쿼리 파일이다. 그 스키마만 본다.
            None if !call.path_changed => {
                vec![resolve_routine(graph, namespace.schema, &call.name, lookup)]
            }
            _ => catalog
                .schema_names()
                .map(|schema| resolve_routine(graph, schema, &call.name, lookup))
                .collect::<Vec<_>>(),
        };
        let (candidates, builtin) = match choose(graph, catalog, &call.name, &arguments, hits) {
            Choice::Builtin => continue,
            Choice::User(RoutineHit::None) => {
                out.notes.push(format!(
                    "{from} calls {} with {} argument(s), which neither the built-in function nor a collected routine takes; edge omitted",
                    call.name, call.arguments.count
                ));
                continue;
            }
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
            call.arguments.count,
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

/// PostgreSQL의 시스템 스키마로 한정한 호출을 그 스키마의 내장 함수가 받을 수 있는가. 내장 함수는 `pg_catalog`에만
/// 있고 `information_schema`에는 없다.
pub(crate) fn system_function_takes(schema: &str, name: &str, arguments: &CallArguments) -> bool {
    schema == "pg_catalog" && postgres_builtin_takes(name, arguments)
}

/// PostgreSQL 내장 함수가 이 호출을 받을 수 있는가.
///
/// 인자 수를 적어 두지 않은 이름은 어떤 수든 받을 수 있다고 본다. 표에서 빠졌다는 사실로 내장 함수가 없다고
/// 단정하면 `decode(text, text)` 호출이 인자 수만 같은 사용자 함수로 확정된다. 타입은 시퀀스 함수만 본다.
fn postgres_builtin_takes(name: &str, arguments: &CallArguments) -> bool {
    let count = match postgres_builtin_arguments(name) {
        Some((least, most)) => (least..=most).contains(&arguments.count),
        None => !is_absent_from_postgres(name),
    };
    let parameters = sequence_parameters(name);
    count
        // 시퀀스 함수에는 가변 매개변수가 없다.
        && (parameters.is_empty() || !arguments.variadic)
        && parameters
            .iter()
            .zip(arguments.type_names())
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

/// PostgreSQL의 내장 함수를 가리킬 수 있는 철자인가.
///
/// `"substring"`은 같은 소문자 내장 함수지만 `"SUBSTRING"`은 다른 식별자다. 인용 이름을 대소문자 무시로 접어 내장
/// 함수로 숨기지 않는다.
pub(crate) fn builtin_spelling(name: &Ident) -> bool {
    name.quote_style.is_none() || !name.value.bytes().any(|byte| byte.is_ascii_uppercase())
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
            | "value"
            | "values"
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
        | "to_timestamp" | "current_setting" | "row_to_json" | "obj_description" => (1, 2),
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
        "jsonb_build_object" | "jsonb_build_array" | "json_array" | "json_object"
        | "json_value" | "json_query" | "row_number" | "rank" | "dense_rank" | "cume_dist"
        | "percent_rank" | "exists" | "case" | "cast" => (0, ANY),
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
            | "is_ipv6" | "name_const" | "values" | "value" | "sleep" | "get_lock" | "release_lock" | "pg_sleep"
            | "generate_series" | "unnest" | "array_length" | "cardinality" | "string_to_array"
            | "array_to_string" | "regexp_replace" | "regexp_matches" | "pg_get_userbyid"
            | "pg_table_is_visible" | "pg_function_is_visible" | "has_table_privilege"
            | "has_schema_privilege" | "pg_get_expr" | "format_type" | "obj_description"
            | "col_description" | "shobj_description" | "txid_current" | "pg_current_xact_id"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;

    #[test]
    fn 타입으로_고르는_이름의_호출만_인자_타입을_담는다() {
        let read = |sql: &str| {
            let Expr::Function(function) =
                crate::parse_limits::parse_expression(&PostgreSqlDialect {}, sql).unwrap()
            else {
                panic!("{sql}");
            };
            CallArguments::of(&function.name, &function.args)
        };
        for sql in ["concat(TRUE, 1.5, 'a'::text)", "lower('a'::text)"] {
            assert!(read(sql).types.is_empty(), "{sql}");
        }
        assert_eq!(read("concat(TRUE, 1.5, 'a'::text)").count, 3);
        assert_eq!(read("concat(TRUE, 1)"), read("concat(1, FALSE)"));
        let names: Vec<_> = ["s.setval(1.5, TRUE)", "\"setval\"('q'::regclass, x)"]
            .iter()
            .map(|sql| read(sql).type_names().collect::<Vec<_>>())
            .collect();
        assert_eq!(
            names,
            [
                vec![Some("numeric"), Some("boolean")],
                vec![Some("regclass"), None]
            ]
        );
    }

    #[test]
    fn 같은_호출은_한_번만_모은다() {
        let mut calls = Calls::default();
        assert!(calls.is_empty());
        for (name, path_changed) in [("b", false), ("a", false), ("b", false), ("b", true)] {
            calls.record(BuiltinCall {
                system_schema: None,
                name: name.into(),
                arguments: CallArguments {
                    count: 1,
                    types: Vec::new(),
                    variadic: false,
                },
                path_changed,
            });
        }
        let order: Vec<_> = calls
            .ordered
            .iter()
            .map(|call| (call.name.as_str(), call.path_changed))
            .collect();
        assert_eq!(order, [("b", false), ("a", false), ("b", true)]);
    }
}
