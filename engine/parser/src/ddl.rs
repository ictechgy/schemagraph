//! 몸체 안의 DDL이 바꾸는 관계를 쓰기로 가르고, 모델링하지 않는 DDL을 드러낸다.
//!
//! 테이블을 지우거나 바꾸는 루틴이 그 테이블과 무관하거나 "읽는 코드"로 보이면 변경 검토의 방향이
//! 뒤집힌다. DDL 자체의 의미(새 컬럼 등)는 분석하지 않는다.

use sqlparser::ast::{ObjectName, ObjectType, Statement};

/// 문장이 구조를 바꾸는 기존 관계의 이름. DDL이 아니면 비어 있다.
///
/// `CREATE TABLE … AS`와 임시 테이블은 값의 출처와 가림을 따로 다루므로 여기 없다. `#`로 시작하는
/// T-SQL 임시 테이블은 카탈로그 관계가 아니다. 다른 방언의 `"#t"`는 이름이 그럴 뿐 실제 테이블이다.
pub(crate) fn written_relations(statement: &Statement, mssql: bool) -> Vec<&ObjectName> {
    let names: Vec<&ObjectName> = match statement {
        Statement::Drop {
            object_type: ObjectType::Table | ObjectType::View | ObjectType::MaterializedView,
            names,
            ..
        } => names.iter().collect(),
        Statement::AlterTable { name, .. } | Statement::AlterView { name, .. } => vec![name],
        Statement::RenameTable(renames) => renames.iter().map(|rename| &rename.old_name).collect(),
        Statement::CreateIndex(index) => vec![&index.table_name],
        Statement::CreateTable(create) if create.query.is_none() && !create.temporary => {
            vec![&create.name]
        }
        _ => Vec::new(),
    };
    names
        .into_iter()
        .filter(|name| !(mssql && is_hash_name(name)))
        .collect()
}

/// SQL Server에서 임시 테이블을 뜻하는 이름(`#t`·`##t`)인가.
pub(crate) fn is_hash_name(name: &ObjectName) -> bool {
    name.0
        .last()
        .and_then(|part| part.as_ident())
        .is_some_and(|ident| ident.value.starts_with('#'))
}

/// 대상 객체를 간선으로 남기지 않는 DDL이면 그 문장 종류다.
///
/// `CREATE FUNCTION`·`CREATE TRIGGER` 등은 몸체를 감싼 정의문 자신일 수 있어 세지 않는다.
pub(crate) fn unmodeled(statement: &Statement) -> Option<String> {
    let kind = match statement {
        Statement::Drop {
            object_type: ObjectType::Table | ObjectType::View | ObjectType::MaterializedView,
            ..
        } => return None,
        Statement::Drop { object_type, .. } => return Some(format!("DROP {object_type}")),
        Statement::DropFunction { .. } => "DROP FUNCTION",
        Statement::DropProcedure { .. } => "DROP PROCEDURE",
        Statement::DropTrigger { .. } => "DROP TRIGGER",
        Statement::DropDomain(_) => "DROP DOMAIN",
        Statement::AlterIndex { .. } => "ALTER INDEX",
        Statement::AlterType(_) => "ALTER TYPE",
        _ => return None,
    };
    Some(kind.to_owned())
}
