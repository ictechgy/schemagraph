//! 루틴 본문의 식별자와 CTE 스코프를 보존해 물리 관계만 수집한다.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use sqlparser::ast::{
    CopySource, Expr, ObjectName, ObjectNamePart, Query, Statement, TableFactor, Visit, VisitMut,
    Visitor, VisitorMut,
};

use schemagraph_core::EdgeKind;

use super::identifiers::Folding;
use super::{
    copy_to_table, created_relation, inline_view_target, is_rejected_delete,
    is_sqlserver_transition_relation, qualified_write_targets, read_exclusions, relation_name_key,
    relation_name_parts, table_function, using_alias_references, write_targets_shallow,
    CollectRules, ParsedTrigger,
};

/// 컬럼 해석과 같은 인용 규칙을 본문의 관계·호출 이름에도 적용한다.
///
/// 접은 뒤에도 인용 여부는 남으므로 컬럼 해석이 다시 접어도 결과가 같다.
pub(super) fn normalize_identifiers(statement: &mut Statement, folding: Folding) {
    struct Normalize(Folding);
    impl Normalize {
        fn name(&self, name: &mut ObjectName) {
            for part in &mut name.0 {
                if let ObjectNamePart::Identifier(ident) = part {
                    ident.value = self.0.ident(ident);
                }
            }
        }
    }
    impl VisitorMut for Normalize {
        type Break = ();
        fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
            // LATERAL 함수 이름은 관계 방문에서 빠진다.
            if let TableFactor::Function { name, .. } = factor {
                self.name(name);
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_relation(&mut self, name: &mut ObjectName) -> ControlFlow<()> {
            self.name(name);
            ControlFlow::Continue(())
        }
        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            if let Some(with) = &mut query.with {
                for cte in &mut with.cte_tables {
                    cte.alias.name.value = self.0.ident(&cte.alias.name);
                }
            }
            ControlFlow::Continue(())
        }
        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Expr::Function(function) = expr {
                self.name(&mut function.name);
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_statement(&mut self, statement: &mut Statement) -> ControlFlow<()> {
            match statement {
                Statement::Call(call) => self.name(&mut call.name),
                // DROP·RENAME의 이름도 관계 방문에 없다.
                Statement::Drop { names, .. } => {
                    for name in names {
                        self.name(name);
                    }
                }
                Statement::RenameTable(renames) => {
                    for rename in renames {
                        self.name(&mut rename.old_name);
                        self.name(&mut rename.new_name);
                    }
                }
                // COPY의 테이블 이름은 관계 방문에서 빠져 따로 접는다.
                Statement::Copy {
                    source: CopySource::Table { table_name, .. },
                    ..
                } => self.name(table_name),
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    if folding != Folding::Preserve {
        let _ = VisitMut::visit(statement, &mut Normalize(folding));
    }
}

/// 한 자리에서 보이는 CTE 이름이다.
///
/// `WITH` 하나의 이름 표를 정의들이 나눠 갖고, 정의마다 앞에서 몇 개까지 보이는지만 적는다. 정의마다 이름 집합을
/// 복제하면 CTE를 길게 이은 문장의 일과 메모리가 CTE 수의 제곱이 된다.
struct CteScope {
    /// 이름의 비교 키 → `WITH` 안에서 처음 나온 순서.
    names: Rc<BTreeMap<String, usize>>,
    /// 이 순서보다 앞의 이름만 보인다.
    visible: usize,
    outer: Option<Rc<CteScope>>,
}

impl CteScope {
    fn contains(&self, name: &str) -> bool {
        self.names
            .get(name)
            .is_some_and(|&index| index < self.visible)
            || self
                .outer
                .as_ref()
                .is_some_and(|outer| outer.contains(name))
    }
}

/// CTE 정의의 이전 별칭과 본문 별칭을 구분하고 쓰기 제외를 문장 스코프에만 적용한다.
pub(super) fn collect_reads(
    statement: &Statement,
    parsed: &mut ParsedTrigger,
    rules: CollectRules,
) {
    struct Relations<'a> {
        parsed: &'a mut ParsedTrigger,
        rules: CollectRules,
        ctes: Vec<Option<Rc<CteScope>>>,
        definitions: BTreeMap<usize, Option<Rc<CteScope>>>,
        exclusions: Vec<Vec<(Option<String>, String)>>,
        /// 문장마다 읽기로 세지 않을 이름 노드의 주소(MySQL USING 형식의 FROM 목록, 새로 만드는 관계).
        alias_references: Vec<Vec<*const ObjectName>>,
        /// 문장마다, MySQL이 거절해 실행되지 않는 DELETE 안인가(`is_rejected_delete`).
        rejected: Vec<bool>,
        qualified_writes: Vec<Vec<ObjectName>>,
        /// 관계가 아니라 호출로 모은 테이블 함수의 이름 노드.
        called: BTreeSet<*const ObjectName>,
    }
    impl Relations<'_> {
        /// CTE 이름의 비교 키다. SQLite는 CTE 이름도 다른 식별자처럼 ASCII 대소문자만
        /// 무시하므로 `WITH Recent … FROM recent`가 같은 이름의 실제 테이블이 아니라 CTE를 읽는다.
        /// MySQL도 `lower_case_table_names`가 0이 아니면 두 이름을 모두 소문자로 바꿔 비교한다.
        fn cte_key(&self, name: &str) -> String {
            if self.rules.sqlite
                || self.rules.alias_case == super::cte_target::NameCase::Insensitive
            {
                name.to_ascii_lowercase()
            } else {
                name.to_owned()
            }
        }
    }
    impl Visitor for Relations<'_> {
        type Break = ();
        fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
            self.exclusions.push(read_exclusions(
                statement,
                &write_targets_shallow(statement, self.rules),
                self.rules,
            ));
            let mut references = using_alias_references(statement, self.rules);
            references.extend(created_relation(statement).map(|name| name as *const ObjectName));
            self.alias_references.push(references);
            let inside_rejected = self.rejected.last().copied().unwrap_or(false);
            self.rejected
                .push(inside_rejected || is_rejected_delete(statement, self.rules));
            // 인라인 뷰 대상은 뷰의 질의가 그 관계를 읽는다(`read_exclusions`와 같은 규칙).
            self.qualified_writes
                .push(match inline_view_target(statement, self.rules) {
                    Some(_) => Vec::new(),
                    None => qualified_write_targets(statement, self.rules),
                });
            // COPY TO의 원본 테이블은 visitor가 관계로 방문하지 않는 자리라
            // 같은 관계 판정을 직접 적용한다.
            if let Some(source) = copy_to_table(statement) {
                return self.pre_visit_relation(source);
            }
            ControlFlow::Continue(())
        }
        fn post_visit_statement(&mut self, _: &Statement) -> ControlFlow<()> {
            self.exclusions.pop();
            self.alias_references.pop();
            self.rejected.pop();
            self.qualified_writes.pop();
            ControlFlow::Continue(())
        }
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            let mut visible = self
                .definitions
                .remove(&(query as *const Query as usize))
                .unwrap_or_else(|| self.ctes.last().cloned().flatten());
            if let Some(with) = &query.with {
                let mut names = BTreeMap::new();
                for (index, cte) in with.cte_tables.iter().enumerate() {
                    names
                        .entry(self.cte_key(&cte.alias.name.value))
                        .or_insert(index);
                }
                let names = Rc::new(names);
                let outer = visible;
                let up_to = |visible| {
                    Some(Rc::new(CteScope {
                        names: names.clone(),
                        visible,
                        outer: outer.clone(),
                    }))
                };
                // RECURSIVE와 SQLite의 WITH는 뒤 형제 CTE 참조도 허용한다. 그 밖의 비재귀는 이전
                // 별칭만 보인다.
                let sees_all = with.recursive || self.rules.sqlite;
                for (index, cte) in with.cte_tables.iter().enumerate() {
                    let limit = if sees_all { usize::MAX } else { index };
                    self.definitions
                        .insert(cte.query.as_ref() as *const Query as usize, up_to(limit));
                }
                visible = up_to(usize::MAX);
            }
            self.ctes.push(visible);
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.ctes.pop();
            ControlFlow::Continue(())
        }
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            if self.rejected.last().copied().unwrap_or(false) {
                return ControlFlow::Continue(());
            }
            if let Some((name, arguments)) = table_function(factor, self.rules.mssql) {
                self.called.insert(name as *const ObjectName);
                self.parsed.record_function(name, arguments, self.rules);
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_relation(&mut self, name: &ObjectName) -> ControlFlow<()> {
            let node = name as *const ObjectName;
            if self.rejected.last().copied().unwrap_or(false) || self.called.contains(&node) {
                return ControlFlow::Continue(());
            }
            if self
                .alias_references
                .last()
                .is_some_and(|references| references.contains(&(name as *const ObjectName)))
            {
                return ControlFlow::Continue(());
            }
            if name.0.iter().filter_map(|part| part.as_ident()).count() == 3 {
                let is_write = self
                    .qualified_writes
                    .last()
                    .is_some_and(|targets| targets.contains(name));
                if !is_write && !self.parsed.qualified_reads.contains(name) {
                    self.parsed.qualified_reads.push(name.clone());
                }
                return ControlFlow::Continue(());
            }
            let Some(target) = relation_name_parts(name) else {
                self.parsed
                    .ignored_relations
                    .insert(relation_name_key(name));
                return ControlFlow::Continue(());
            };
            let cte_key = self.cte_key(&target.1);
            let cte = target.0.is_none()
                && self
                    .ctes
                    .last()
                    .and_then(Option::as_ref)
                    .is_some_and(|scope| scope.contains(&cte_key));
            let excluded = self
                .exclusions
                .last()
                .is_some_and(|targets| targets.contains(&target));
            if target.1.is_empty()
                || cte
                || excluded
                || (self.rules.sqlserver_trigger && is_sqlserver_transition_relation(&target))
            {
                return ControlFlow::Continue(());
            }
            self.parsed.record_relation(EdgeKind::Reads, target);
            ControlFlow::Continue(())
        }
    }
    let _ = Visit::visit(
        statement,
        &mut Relations {
            parsed,
            rules,
            ctes: Vec::new(),
            definitions: BTreeMap::new(),
            exclusions: Vec::new(),
            alias_references: Vec::new(),
            rejected: Vec::new(),
            qualified_writes: Vec::new(),
            called: BTreeSet::new(),
        },
    );
}
