//! 컬럼 DEFAULT 식의 함수·시퀀스 의존성을 실제 카탈로그 정점에 연결한다.

use std::ops::ControlFlow;

use schemagraph_core::{
    AnalysisState, Diagnostic, Edge, EdgeKind, Evidence, EvidenceLayer, Graph, ObjectAnalysis,
    VertexId, VertexKind,
};
use schemagraph_source::document::CatalogDocument;
use sqlparser::ast::{visit_expressions, Expr, Function};
use sqlparser::dialect::Dialect;

use super::identifiers::Folding;
use super::sequences::{is_rewritten, sequence_use, SequenceUse};
use super::{
    builtins::{choose, is_builtin_function, is_builtin_name, Choice},
    call_arguments, parse_limits, resolve_member, resolve_routine, resolve_sequence, scope,
    RoutineHit,
};

/// 컬럼마다 DEFAULT 식을 읽어 간선을 만들고, 확정하지 못한 참조는 note로 남긴다.
pub(super) fn enrich(
    graph: &mut Graph,
    document: &CatalogDocument,
    catalog: &scope::CatalogIndex<'_>,
    dialect: &dyn Dialect,
    ci: bool,
    notes: &mut Vec<String>,
) {
    for schema in &document.schemas {
        for object in &schema.objects {
            for column in &object.columns {
                let Some(default) = column.default.as_deref() else {
                    continue;
                };
                let Some(owner) = resolve_member(
                    graph,
                    &schema.name,
                    &object.name,
                    &column.name,
                    VertexKind::Column,
                    "column",
                    catalog.lookup(ci),
                ) else {
                    continue;
                };
                let expression = match parse_limits::parse_expression(dialect, default) {
                    Ok(expression) => expression,
                    Err(_) => {
                        // 기본값 원문과 파서 오류에는 비밀 리터럴이 있을 수 있어 싣지 않는다.
                        notes.push(format!(
                            "column {owner} DEFAULT parse failed; dependencies unavailable"
                        ));
                        continue;
                    }
                };
                let mut reader = DefaultReader {
                    graph,
                    catalog,
                    dialect: &document.dialect,
                    schema: &schema.name,
                    owner,
                    ci,
                    notes,
                    ambiguous: Vec::new(),
                };
                let _ = visit_expressions(&expression, |expression| {
                    reader.read(expression);
                    ControlFlow::<()>::Continue(())
                });
                reader.record_ambiguous();
            }
        }
    }
}

/// DEFAULT 식 하나를 읽는 동안의 상태.
struct DefaultReader<'a, 'doc> {
    graph: &'a mut Graph,
    catalog: &'a scope::CatalogIndex<'doc>,
    dialect: &'a str,
    schema: &'a str,
    owner: VertexId,
    ci: bool,
    notes: &'a mut Vec<String>,
    /// 하나로 좁히지 못한 오버로드 호출과 그 후보들.
    ambiguous: Vec<Diagnostic>,
}

impl DefaultReader<'_, '_> {
    fn read(&mut self, expression: &Expr) {
        if let Some(sequence) = sequence_use(Folding::for_dialect(self.dialect), expression) {
            self.sequence(sequence);
            // 같은 인자 수를 받는 사용자 `nextval`이 있으면 이름만으로는 어느 쪽인지 모른다. 그 후보를 함께 남긴다.
            let one_part =
                matches!(expression, Expr::Function(function) if function.name.0.len() == 1);
            if is_rewritten(expression) || !one_part {
                return;
            }
        }
        if let Expr::Function(function) = expression {
            self.call(function);
        }
    }

    fn sequence(&mut self, sequence: SequenceUse) {
        let owner = &self.owner;
        let (schema, name) = match sequence {
            SequenceUse::Named(schema, name) => {
                (schema.unwrap_or_else(|| self.schema.to_owned()), name)
            }
            SequenceUse::Dynamic => {
                self.notes.push(format!(
                    "column {owner} DEFAULT: sequence name is not a literal; dependency unresolved"
                ));
                return;
            }
            // `lastval()`은 어떤 시퀀스인지 적지 않고 의존도 만들지 않는다.
            SequenceUse::Session => return,
        };
        let lookup = self.catalog.lookup(self.ci);
        match resolve_sequence(self.graph, &schema, &name, lookup) {
            Some(target) => self.link(target, EdgeKind::UsesSequence, "uses sequence"),
            None => self.notes.push(format!(
                "column {owner} DEFAULT: sequence {schema}.{name} unavailable in catalog; dependency unresolved"
            )),
        }
    }

    fn call(&mut self, function: &Function) {
        let owner = &self.owner;
        let parts = function
            .name
            .0
            .iter()
            .filter_map(|part| part.as_ident())
            .collect::<Vec<_>>();
        if parts.is_empty() || parts.len() > 2 || parts.len() != function.name.0.len() {
            self.notes.push(format!(
                "column {owner} DEFAULT: unsupported function qualification"
            ));
            return;
        }
        let name = scope::name(self.dialect, parts[parts.len() - 1]);
        let target_schema = if parts.len() == 2 {
            scope::name(self.dialect, parts[0])
        } else {
            self.schema.to_owned()
        };
        let lookup = self.catalog.lookup(self.ci);
        let folding = Folding::for_dialect(self.dialect);
        let mut hit = resolve_routine(self.graph, &target_schema, &name, lookup);
        let one_part = parts.len() == 1;
        if folding == Folding::AsciiLower && one_part && is_builtin_name(folding, &name) {
            match choose(self.graph, &name, &call_arguments(function), [hit]) {
                Choice::Builtin => return,
                Choice::User(user) => hit = user,
                Choice::Undecided(candidates) => {
                    let message = format!(
                        "column {owner} DEFAULT: {name} may be the built-in function or one of {} user overload(s); dependency unresolved",
                        candidates.len()
                    );
                    self.notes.push(message.clone());
                    self.ambiguous.push(
                        Diagnostic::new("SG_DEFAULT_PARTIAL", message, None)
                            .with_candidates(candidates),
                    );
                    return;
                }
            }
        }
        match hit {
            RoutineHit::One(target)
                if self
                    .graph
                    .vertex(&target)
                    .is_some_and(|vertex| vertex.kind == VertexKind::Function) =>
            {
                self.link(target, EdgeKind::DependsOn, "depends on");
            }
            RoutineHit::Ambiguous(candidates) => {
                let message = format!(
                    "column {owner} DEFAULT: {target_schema}.{name} has {} overloads; dependency unresolved",
                    candidates.len()
                );
                self.notes.push(message.clone());
                let mut diagnostic = Diagnostic::new("SG_DEFAULT_PARTIAL", message, None);
                diagnostic.candidates = candidates;
                self.ambiguous.push(diagnostic);
            }
            RoutineHit::None
                if parts.len() == 1
                    && parts[0].quote_style.is_none()
                    && is_builtin_function(&name) => {}
            _ => self.notes.push(format!(
                "column {owner} DEFAULT: function {target_schema}.{name} unavailable in catalog; dependency unresolved"
            )),
        }
    }

    fn link(&mut self, target: VertexId, kind: EdgeKind, verb: &str) {
        self.graph.add_edge(Edge {
            from: self.owner.clone(),
            kind,
            evidence: vec![Evidence {
                layer: EvidenceLayer::BodyParse,
                detail: format!("column {} DEFAULT {verb} {target}", self.owner),
            }],
            to: target,
        });
    }

    /// 모호한 호출의 후보를 컬럼의 분석에 싣는다. note만 남기면 `dead`가 실제로 불리는
    /// 오버로드를 모두 의존자 없는 후보로 낸다.
    fn record_ambiguous(self) {
        if self.ambiguous.is_empty() {
            return;
        }
        self.graph.set_analysis(
            self.owner,
            ObjectAnalysis {
                source: None,
                state: AnalysisState::Partial,
                scope: "column-default".into(),
                body_hash: None,
                diagnostics: self.ambiguous,
            },
        );
    }
}
