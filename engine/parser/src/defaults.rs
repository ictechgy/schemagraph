//! 컬럼 DEFAULT 식의 함수·시퀀스 의존성을 실제 카탈로그 정점에 연결한다.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use schemagraph_core::{
    AnalysisState, Diagnostic, Edge, EdgeKind, Evidence, EvidenceLayer, Graph, ObjectAnalysis,
    VertexId, VertexKind,
};
use schemagraph_source::document::CatalogDocument;
use sqlparser::ast::{visit_expressions, Expr, Function};
use sqlparser::dialect::{Dialect, MySqlDialect};

use super::identifiers::{split_name, Folding};
use super::sequences::{is_rewritten, literal_argument, sequence_use, SequenceUse};
use super::{
    builtins::{
        choose, is_builtin_function, is_builtin_name, is_builtin_schema, narrow, regclass_literal,
        Choice,
    },
    call_arguments, may_depend, parse_limits, resolve_member, resolve_routine, resolve_sequence,
    scope, RoutineHit,
};

/// 한 부분 이름을 모든 스키마에서 찾은 결과. 같은 이름의 DEFAULT가 많은 문서에서 컬럼마다 스키마를 다시 훑지 않는다.
#[derive(Default)]
struct EverySchema {
    routines: BTreeMap<String, Vec<VertexId>>,
    sequences: BTreeMap<String, Vec<VertexId>>,
}

/// 컬럼마다 DEFAULT 식을 읽어 간선을 만들고, 확정하지 못한 참조는 note로 남긴다.
pub(super) fn enrich(
    graph: &mut Graph,
    document: &CatalogDocument,
    catalog: &scope::CatalogIndex<'_>,
    dialect: &dyn Dialect,
    ci: bool,
    notes: &mut Vec<String>,
) {
    let mut every_schema = EverySchema::default();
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
                let parsed = parse_limits::parse_expression(dialect, default);
                let mut reader = DefaultReader {
                    graph,
                    catalog,
                    dialect: &document.dialect,
                    schema: &schema.name,
                    owner,
                    ci,
                    notes,
                    every_schema: &mut every_schema,
                    linked_literals: Vec::new(),
                    gaps: Vec::new(),
                };
                let Ok(expression) = parsed else {
                    // 기본값 원문과 파서 오류에는 비밀 리터럴이 있을 수 있어 싣지 않는다.
                    let message = format!(
                        "column {} DEFAULT parse failed; dependencies unavailable",
                        reader.owner
                    );
                    // MySQL 카탈로그는 문자열 기본값을 따옴표 없이 돌려줘 식이 아닌 텍스트가 흔하다. 객체를 가리킬 수
                    // 없는 그런 값까지 불완전하다고 하면 평범한 테이블의 검토가 모두 막힌다.
                    if dialect.is::<MySqlDialect>() && !may_depend(default) {
                        reader.notes.push(message);
                    } else {
                        reader.gap(message, Vec::new());
                        reader.record_gaps(AnalysisState::Unsupported);
                    }
                    continue;
                };
                let _ = visit_expressions(&expression, |expression| {
                    reader.read(expression);
                    ControlFlow::<()>::Continue(())
                });
                reader.record_gaps(AnalysisState::Partial);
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
    every_schema: &'a mut EverySchema,
    /// 시퀀스 함수의 인자로 이미 이은 이름 리터럴. 그 안의 `::regclass`를 다시 이으면 근거가 겹친다.
    linked_literals: Vec<String>,
    /// 확정하지 못한 참조와 그 후보들.
    gaps: Vec<Diagnostic>,
}

impl DefaultReader<'_, '_> {
    fn folding(&self) -> Folding {
        Folding::for_dialect(self.dialect)
    }

    fn postgres(&self) -> bool {
        self.folding() == Folding::AsciiLower
    }

    fn read(&mut self, expression: &Expr) {
        if self.postgres() {
            if let Some(name) = regclass_literal(expression) {
                self.regclass(name);
                return;
            }
        }
        // 카탈로그의 DEFAULT는 서버가 식을 풀어 쓴 것이라, 가려진 타입 이름은 스키마로 한정되어 온다.
        if let Some(sequence) = sequence_use(self.folding(), expression, false) {
            self.sequence(sequence);
            if let Expr::Function(function) = expression {
                self.linked_literals
                    .extend(literal_argument(&function.args).map(str::to_owned));
            }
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
            SequenceUse::Named(schema, name) => (schema, name),
            SequenceUse::Dynamic => {
                let message = format!(
                    "column {owner} DEFAULT: sequence name is not a literal; dependency unresolved"
                );
                self.gap(message, Vec::new());
                return;
            }
            // `lastval()`은 어떤 시퀀스인지 적지 않고 의존도 만들지 않는다.
            SequenceUse::Session => return,
        };
        if !self.link_sequence(schema.as_deref(), &name) {
            let schema = schema.as_deref().unwrap_or(self.schema);
            let message = format!(
                "column {} DEFAULT: sequence {schema}.{name} unavailable in catalog; dependency unresolved",
                self.owner
            );
            self.gap(message, Vec::new());
        }
    }

    /// `'s.q'::regclass`가 시퀀스를 가리키면 잇는다. 테이블을 가리킬 수도 있어 찾지 못해도 알리지 않는다 — 시퀀스
    /// 함수의 인자라면 그 호출이 알린다.
    fn regclass(&mut self, literal: &str) {
        let Some((parts, rest)) = split_name(literal.trim(), self.folding()) else {
            return;
        };
        if !rest.trim().is_empty() {
            return;
        }
        if self.linked_literals.iter().any(|known| known == literal) {
            return;
        }
        match parts.as_slice() {
            [name] => self.link_sequence(None, name),
            [schema, name] => self.link_sequence(Some(schema), name),
            _ => false,
        };
    }

    /// 이름이 가리키는 시퀀스를 잇거나 모호한 후보를 남긴다. 어느 시퀀스도 찾지 못하면 거짓이다.
    fn link_sequence(&mut self, schema: Option<&str>, name: &str) -> bool {
        let lookup = self.catalog.lookup(self.ci);
        let own = resolve_sequence(self.graph, schema.unwrap_or(self.schema), name, lookup);
        if schema.is_some() || !self.postgres() {
            return match own {
                Some(target) => {
                    self.link(target, EdgeKind::UsesSequence, "uses sequence");
                    true
                }
                None => false,
            };
        }
        // PostgreSQL은 수집한 세션의 경로에서 보이는 이름만 한정하지 않고 돌려준다. 그 경로는 문서에 없다.
        let mut candidates = match own {
            // 기본 경로의 `public`에도 있으면 어느 쪽이 보이는 이름인지 모른다.
            Some(own) => {
                let public = (self.schema != "public")
                    .then(|| resolve_sequence(self.graph, "public", name, lookup))
                    .flatten();
                std::iter::once(own).chain(public).collect()
            }
            None => {
                let (graph, catalog) = (&*self.graph, self.catalog);
                self.every_schema
                    .sequences
                    .entry(name.to_owned())
                    .or_insert_with(|| {
                        catalog
                            .schema_names()
                            .filter_map(|schema| resolve_sequence(graph, schema, name, lookup))
                            .collect()
                    })
                    .clone()
            }
        };
        match candidates.len() {
            0 => return false,
            1 => self.link(
                candidates.remove(0),
                EdgeKind::UsesSequence,
                "uses sequence",
            ),
            count => {
                let message = format!(
                    "column {} DEFAULT: sequence {name} is held by {count} schemas; dependency unresolved",
                    self.owner
                );
                self.gap(message, candidates);
            }
        }
        true
    }

    /// 이름으로 찾은 함수들. PostgreSQL의 한 부분 이름은 문서에 없는 세션 경로로 찾은 것이라 모든 스키마에서 모은다.
    fn functions(&mut self, schema: Option<&str>, name: &str) -> RoutineHit {
        let lookup = self.catalog.lookup(self.ci);
        if schema.is_some() || !self.postgres() {
            return resolve_routine(self.graph, schema.unwrap_or(self.schema), name, lookup);
        }
        let (graph, catalog) = (&*self.graph, self.catalog);
        let found = self
            .every_schema
            .routines
            .entry(name.to_owned())
            .or_insert_with(|| {
                let mut ids: Vec<VertexId> = catalog
                    .schema_names()
                    .flat_map(
                        |schema| match resolve_routine(graph, schema, name, lookup) {
                            RoutineHit::One(id) => vec![id],
                            RoutineHit::Ambiguous(ids) => ids,
                            RoutineHit::None => Vec::new(),
                        },
                    )
                    // DEFAULT는 프로시저를 부르지 못한다.
                    .filter(|id| {
                        graph
                            .vertex(id)
                            .is_some_and(|vertex| vertex.kind == VertexKind::Function)
                    })
                    .collect();
                ids.sort();
                ids.dedup();
                ids
            });
        match found.as_slice() {
            [] => RoutineHit::None,
            [id] => RoutineHit::One(id.clone()),
            ids => RoutineHit::Ambiguous(ids.to_vec()),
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
            let message = format!("column {owner} DEFAULT: unsupported function qualification");
            self.gap(message, Vec::new());
            return;
        }
        let name = scope::name(self.dialect, parts[parts.len() - 1]);
        let written_schema = (parts.len() == 2).then(|| scope::name(self.dialect, parts[0]));
        let folding = self.folding();
        let arguments = call_arguments(function);
        let hit = self.functions(written_schema.as_deref(), &name);
        // 인자 수가 맞지 않는 오버로드는 부를 수 없다. 모두 후보로 남기면 하나뿐인 대상도 모호해진다.
        let mut hit = if self.postgres() {
            narrow(self.graph, hit, &arguments)
        } else {
            hit
        };
        let owner = &self.owner;
        let one_part = parts.len() == 1;
        if folding == Folding::AsciiLower && one_part && is_builtin_name(folding, &name) {
            match choose(self.graph, &name, &arguments, [hit]) {
                Choice::Builtin => return,
                Choice::User(user) => hit = user,
                Choice::Undecided(candidates) => {
                    let message = format!(
                        "column {owner} DEFAULT: {name} may be the built-in function or one of {} user overload(s); dependency unresolved",
                        candidates.len()
                    );
                    self.gap(message, candidates);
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
                let written =
                    written_schema.map_or(name.clone(), |schema| format!("{schema}.{name}"));
                let message = format!(
                    "column {owner} DEFAULT: {written} has {} overloads; dependency unresolved",
                    candidates.len()
                );
                self.gap(message, candidates);
            }
            RoutineHit::None
                if one_part && parts[0].quote_style.is_none() && is_builtin_function(&name) => {}
            // 시스템 스키마로 한정한 내장 함수는 사용자 객체가 아니다.
            RoutineHit::None
                if self.postgres()
                    && is_builtin_name(folding, &name)
                    && written_schema
                        .as_deref()
                        .is_some_and(|schema| is_builtin_schema(folding, false, schema)) => {}
            _ => {
                let schema = written_schema.as_deref().unwrap_or(self.schema);
                let message = format!(
                    "column {owner} DEFAULT: function {schema}.{name} unavailable in catalog; dependency unresolved"
                );
                // 다른 방언의 내장 함수 목록은 완전하지 않다. `getdate()`를 분석 공백으로 세면 평범한 테이블이 모두
                // 불완전해지므로 한계로만 알린다.
                if self.postgres() {
                    self.gap(message, Vec::new());
                } else {
                    self.notes.push(message);
                }
            }
        }
    }

    /// 확정하지 못한 참조 하나를 한계와 컬럼의 분석에 함께 남긴다.
    fn gap(&mut self, message: String, candidates: Vec<VertexId>) {
        if self.gaps.iter().any(|known| known.message == message) {
            return;
        }
        self.notes.push(message.clone());
        self.gaps
            .push(Diagnostic::new("SG_DEFAULT_PARTIAL", message, None).with_candidates(candidates));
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

    /// 확정하지 못한 참조와 그 후보를 컬럼의 분석에 싣는다. note만 남기면 `dead`가 실제로 불리는
    /// 오버로드를 모두 의존자 없는 후보로 내고, `review`가 읽지 못한 식을 완전한 비교로 센다.
    fn record_gaps(self, state: AnalysisState) {
        if self.gaps.is_empty() {
            return;
        }
        self.graph.set_analysis(
            self.owner,
            ObjectAnalysis {
                source: None,
                state,
                scope: "column-default".into(),
                body_hash: None,
                diagnostics: self.gaps,
            },
        );
    }
}
