//! 시퀀스를 쓰는 식을 방언별 표기에서 하나의 참조로 읽는다.
//!
//! 시퀀스 사용은 함수 호출도 컬럼 읽기도 아니다. `nextval('s.q')`를 호출로 보면 카탈로그에 없는 routine
//! 한계가 되고, `q.NEXTVAL`을 컬럼으로 보면 없는 관계 `q`가 된다.

use std::borrow::Cow;
use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Statement, TableFactor, Value, Visit,
    Visitor,
};

use super::identifiers::{split_name, Folding};

/// `NEXT VALUE FOR`를 바꿔 쓰는 함수 이름. sqlparser 0.58은 그 표준 구문을 읽지 못한다.
///
/// 이름만으로 알아보면 사용자가 만든 같은 이름의 함수가 시퀀스 사용이 된다. 그래서 인자 첫 글자에
/// [`REWRITTEN`]을 넣고, 원문의 그 글자는 미리 지워 바꿔 쓴 호출만 이 꼴을 갖게 한다.
/// `NEXT VALUE FOR a.b`와 바꾼 호출은 바이트 길이가 같아 AST 위치가 어긋나지 않는다.
const NEXT_VALUE_MARKER: &str = "sg_next_va";

/// 바꿔 쓴 호출의 인자 앞에 붙이는 제어 문자(U+0001).
const REWRITTEN: char = '\u{1}';

/// 시퀀스 식 하나가 가리키는 대상.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SequenceUse {
    /// 이름이 확정된 시퀀스 (스키마?, 이름).
    Named(Option<String>, String),
    /// 시퀀스를 쓰지만 이름이 실행 때 정해진다.
    Dynamic,
    /// 앞서 쓴 시퀀스를 다시 볼 뿐 대상을 적지 않는다(`lastval()`).
    Session,
}

/// 식이 시퀀스 사용이면 그 대상이다. 하위 식은 보지 않는다.
pub(crate) fn sequence_use(folding: Folding, expr: &Expr) -> Option<SequenceUse> {
    match expr {
        Expr::Function(function) if is_rewritten(expr) => Some(
            literal_argument(&function.args).map_or(SequenceUse::Dynamic, |literal| {
                named(split_name(
                    literal.trim_start_matches(REWRITTEN).trim(),
                    folding,
                ))
            }),
        ),
        Expr::Function(function) => {
            let parts: Vec<String> = function
                .name
                .0
                .iter()
                .filter_map(|part| part.as_ident())
                .map(|ident| folding.ident(ident))
                .collect();
            let name = match parts.as_slice() {
                [name] => name.as_str(),
                [schema, name] if schema == "pg_catalog" => name.as_str(),
                _ => return None,
            };
            let postgres = folding == Folding::AsciiLower;
            match name {
                "nextval" | "currval" | "setval" if postgres => {}
                "lastval" if postgres => return Some(SequenceUse::Session),
                _ => return None,
            }
            Some(
                literal_argument(&function.args).map_or(SequenceUse::Dynamic, |literal| {
                    named(split_name(literal.trim(), folding))
                }),
            )
        }
        // Oracle·Db2 `seq.NEXTVAL`. Oracle은 저장한 DEFAULT를 `"APP"."Q"."NEXTVAL"`로 돌려준다.
        Expr::CompoundIdentifier(parts) if folding == Folding::Upper => {
            let (attribute, owner) = parts.split_last()?;
            // 인용한 `"nextval"`은 접히지 않는 다른 이름이라 언제나 컬럼이다.
            if !["NEXTVAL", "CURRVAL"].contains(&folding.ident(attribute).as_str()) {
                return None;
            }
            match owner {
                [name] => Some(SequenceUse::Named(None, folding.ident(name))),
                [schema, name] => Some(SequenceUse::Named(
                    Some(folding.ident(schema)),
                    folding.ident(name),
                )),
                _ => Some(SequenceUse::Dynamic),
            }
        }
        _ => None,
    }
}

/// 같은 문장의 FROM 별칭으로 한정한 `q.NEXTVAL`. `NEXTVAL`이 그 관계의 컬럼일 수도 있다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AliasedSequence {
    /// 컬럼이 아닐 때의 시퀀스 사용.
    pub(crate) used: SequenceUse,
    /// 별칭이 가리키는 관계들. 이름으로 찾을 수 없는 관계(파생 테이블)는 None이다.
    pub(crate) relations: Vec<Option<(Option<String>, String)>>,
    pub(crate) column: String,
    /// 진단에 적을 원문 철자.
    pub(crate) text: String,
}

/// 시퀀스 의사 열의 한정자가 이 문장의 FROM 별칭이나 테이블 이름이면 그 관계를 함께 돌려준다.
///
/// 문장 안의 스코프를 나누지 않으므로 같은 별칭의 관계를 모두 담는다. 카탈로그가 있는 적용 단계가 가른다.
pub(crate) fn aliased_sequence(
    statement: &Statement,
    folding: Folding,
    expr: &Expr,
    used: &SequenceUse,
) -> Option<AliasedSequence> {
    let Expr::CompoundIdentifier(parts) = expr else {
        return None;
    };
    let (column, owner) = parts.split_last()?;
    let owner: Vec<String> = owner.iter().map(|part| folding.ident(part)).collect();
    let mut owners = Owners {
        folding,
        owner,
        relations: Vec::new(),
    };
    let _ = statement.visit(&mut owners);
    (!owners.relations.is_empty()).then(|| AliasedSequence {
        used: used.clone(),
        relations: owners.relations,
        column: folding.ident(column),
        text: expr.to_string(),
    })
}

/// 한정자 하나와 이름이 같은 FROM 관계를 모은다.
struct Owners {
    folding: Folding,
    owner: Vec<String>,
    relations: Vec<Option<(Option<String>, String)>>,
}

impl Visitor for Owners {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let (name, alias) = match factor {
            TableFactor::Table {
                name, alias, args, ..
            } => (args.is_none().then_some(name), alias),
            TableFactor::Derived { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::NestedJoin { alias, .. } => (None, alias),
            _ => return ControlFlow::Continue(()),
        };
        let parts: Vec<String> = name
            .into_iter()
            .flat_map(|name| &name.0)
            .filter_map(|part| part.as_ident())
            .map(|ident| self.folding.ident(ident))
            .collect();
        let named = match alias {
            Some(alias) => self.owner == [self.folding.ident(&alias.name)],
            None => !parts.is_empty() && parts.ends_with(&self.owner),
        };
        if named {
            self.relations.push(match parts.as_slice() {
                [name] => Some((None, name.clone())),
                [schema, name] => Some((Some(schema.clone()), name.clone())),
                _ => None,
            });
        }
        ControlFlow::Continue(())
    }
}

/// [`rewrite_next_value`]가 만든 호출인가. 원문에 적힌 함수 호출은 이 꼴이 될 수 없다.
pub(crate) fn is_rewritten(expr: &Expr) -> bool {
    let Expr::Function(function) = expr else {
        return false;
    };
    literal_argument(&function.args).is_some_and(|literal| literal.starts_with(REWRITTEN))
}

/// 문자열 안의 이름을 (스키마?, 이름)으로 바꾼다. 이름 뒤에 다른 텍스트가 있으면 확정하지 않는다.
fn named(split: Option<(Vec<String>, &str)>) -> SequenceUse {
    match split {
        Some((parts, rest)) if rest.trim().is_empty() => match parts.as_slice() {
            [name] => SequenceUse::Named(None, name.clone()),
            [schema, name] => SequenceUse::Named(Some(schema.clone()), name.clone()),
            _ => SequenceUse::Dynamic,
        },
        _ => SequenceUse::Dynamic,
    }
}

/// 첫 인자가 문자열 리터럴(형 변환 포함)이면 그 값이다.
pub(crate) fn literal_argument(arguments: &FunctionArguments) -> Option<&str> {
    let FunctionArguments::List(list) = arguments else {
        return None;
    };
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) = list.args.first()? else {
        return None;
    };
    let mut expr: &Expr = argument;
    loop {
        match expr {
            Expr::Cast { expr: inner, .. } | Expr::Nested(inner) => expr = inner,
            Expr::Value(value) => {
                return match &value.value {
                    Value::SingleQuotedString(text) => Some(text),
                    _ => None,
                }
            }
            _ => return None,
        }
    }
}

/// 표준 `NEXT VALUE FOR <이름>`을 sqlparser가 읽는 함수 호출로 바꾼다. 없으면 원문을 빌린다.
///
/// 읽지 못하면 그 문장의 테이블 쓰기까지 함께 잃는다(`INSERT INTO t VALUES (NEXT VALUE FOR s)`).
pub(crate) fn rewrite_next_value(sql: &str) -> Cow<'_, str> {
    if sql.contains(REWRITTEN) {
        // 이 글자는 SQL의 뜻에 쓰이지 않는다. 같은 길이의 빈칸으로 바꿔 표식과 섞이지 않게 한다.
        let cleaned = sql.replace(REWRITTEN, " ");
        return Cow::Owned(rewrite_next_value(&cleaned).into_owned());
    }
    let mut output = String::new();
    let mut copied = 0;
    for start in super::find_all_keywords(sql, "NEXT") {
        let Some((name_start, name_end)) = next_value_name(sql, start) else {
            continue;
        };
        let name = &sql[name_start..name_end];
        if start < copied || name.contains('\'') {
            continue;
        }
        output.push_str(&sql[copied..start]);
        let call = format!("{NEXT_VALUE_MARKER}('{REWRITTEN}{name}')");
        // 줄 수와 바이트 길이를 지켜 뒤 토큰의 위치를 원문과 맞춘다.
        let head = &sql[start..name_start];
        let newlines = head.matches('\n').count();
        let padding = (name_end - start).saturating_sub(call.len() + newlines);
        output.push_str(&call);
        output.push_str(&"\n".repeat(newlines));
        output.push_str(&" ".repeat(padding));
        copied = name_end;
    }
    if copied == 0 {
        return Cow::Borrowed(sql);
    }
    output.push_str(&sql[copied..]);
    Cow::Owned(output)
}

/// `start`의 `NEXT`가 `NEXT VALUE FOR <이름>`을 열면 이름의 바이트 범위다.
fn next_value_name(sql: &str, start: usize) -> Option<(usize, usize)> {
    let mut rest = &sql[start..];
    for word in ["NEXT", "VALUE", "FOR"] {
        if !super::starts_with_keyword(rest, word) {
            return None;
        }
        rest = super::skip_ws_comments(&rest[word.len()..]);
    }
    let (_, after) = split_name(rest, Folding::Preserve)?;
    Some((sql.len() - rest.len(), sql.len() - after.len()))
}

/// 괄호가 없는 식도 시퀀스를 쓸 수 있는가. 대입 우변을 SQL 식으로 꺼낼지 정하는 데 쓴다.
pub(crate) fn mentions_sequence(text: &str) -> bool {
    ["NEXTVAL", "CURRVAL"]
        .iter()
        .any(|word| !super::find_all_keywords(text, word).is_empty())
        || super::find_all_keywords(text, "NEXT")
            .into_iter()
            .any(|start| next_value_name(text, start).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::{GenericDialect, MsSqlDialect, PostgreSqlDialect};

    fn uses(
        dialect_name: &str,
        dialect: &dyn sqlparser::dialect::Dialect,
        sql: &str,
    ) -> Option<SequenceUse> {
        let expr = crate::parse_limits::parse_expression(dialect, sql).unwrap();
        sequence_use(Folding::for_dialect(dialect_name), &expr)
    }

    #[test]
    fn 방언별_시퀀스_표기를_같은_대상으로_읽는다() {
        let named = |schema: Option<&str>, name: &str| {
            Some(SequenceUse::Named(
                schema.map(str::to_owned),
                name.to_owned(),
            ))
        };
        let pg = PostgreSqlDialect {};
        assert_eq!(
            uses("postgres", &pg, "nextval('s.Order_Seq'::regclass)"),
            named(Some("s"), "order_seq")
        );
        assert_eq!(
            uses("postgres", &pg, "pg_catalog.nextval('\"Q.1\"')"),
            named(None, "Q.1")
        );
        assert_eq!(
            uses("postgres", &pg, "nextval(name)"),
            Some(SequenceUse::Dynamic)
        );
        assert_eq!(
            uses("postgres", &pg, "lastval()"),
            Some(SequenceUse::Session)
        );
        assert_eq!(uses("postgres", &pg, "app.nextval('q')"), None);
        let generic = GenericDialect {};
        assert_eq!(
            uses("oracle", &generic, "app.q.NEXTVAL"),
            named(Some("APP"), "Q")
        );
        assert_eq!(
            uses("oracle", &generic, "\"APP\".\"Q\".\"NEXTVAL\""),
            named(Some("APP"), "Q")
        );
        assert_eq!(uses("db2", &generic, "NEXT VALUE FOR q"), named(None, "Q"));
        let mssql = MsSqlDialect {};
        assert_eq!(
            uses("sqlserver", &mssql, "(NEXT VALUE FOR [dbo].[my seq])"),
            None
        );
        assert_eq!(
            uses("sqlserver", &mssql, "NEXT VALUE FOR [dbo].[my seq]"),
            named(Some("dbo"), "my seq")
        );
        assert_eq!(
            uses("mysql", &generic, "nextval('orders')"),
            None,
            "MySQL에서는 사용자 함수다"
        );
    }

    #[test]
    fn 바꿔_쓴_텍스트는_길이와_줄을_지킨다() {
        let source =
            "INSERT INTO t VALUES (NEXT  VALUE\nFOR dbo.q, 'NEXT VALUE FOR z') -- NEXT VALUE FOR y";
        let rewritten = rewrite_next_value(source);
        assert_eq!(rewritten.len(), source.len());
        assert_eq!(rewritten.matches('\n').count(), 1);
        assert!(rewritten.contains("sg_next_va('\u{1}dbo.q')"));
        assert!(rewritten.contains("'NEXT VALUE FOR z'"));
        assert!(matches!(
            rewrite_next_value("SELECT next FROM t"),
            Cow::Borrowed(_)
        ));
        assert!(mentions_sequence("q.NEXTVAL"));
        assert!(!mentions_sequence("'q.NEXTVAL'"));
    }
}
