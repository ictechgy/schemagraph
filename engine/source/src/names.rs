//! 카탈로그 문서가 증명하는 이름 비교 규칙과, 그 규칙으로 객체·컬럼을 찾는 색인.
//!
//! FK·인덱스 행은 DDL에 적힌 철자를 그대로 싣는 서버가 있다. SQLite의 `REFERENCES Parent(ID)`는
//! 테이블 `parent`의 컬럼 `id`를 가리키지만 카탈로그 행에는 `Parent`·`ID`가 남는다. 정확히만 비교하면
//! 실제 관계를 잃고, 규칙 없이 접으면 대소문자를 구분하는 서버에서 다른 객체에 붙는다. 그래서 문서가
//! 증명하는 규칙으로만 접고, 정확한 이름이 먼저이며, 접은 후보가 하나일 때만 고른다.

use std::collections::{BTreeMap, BTreeSet};

use schemagraph_core::{EdgeKind, Graph, VertexId, VertexKind};

use crate::document::{CatalogDocument, ConstraintDoc, ObjectDoc, SchemaDoc};

/// 이름 두 개를 같은 것으로 보는 규칙.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameCase {
    /// 철자가 같아야 한다. 규칙을 모르는 문서도 여기에 속한다.
    Exact,
    /// ASCII 26자만 대소문자를 무시한다(SQLite `sqlite3_stricmp`).
    Ascii,
    /// 모든 글자의 대소문자를 무시한다.
    Unicode,
}

impl NameCase {
    /// 스키마·테이블·타입 이름의 규칙.
    pub fn of_relations(doc: &CatalogDocument) -> Self {
        let context = doc.context.as_ref();
        let folds = match doc.dialect.as_str() {
            "sqlite" => return Self::Ascii,
            // 1은 소문자로 저장·비교, 2는 저장 철자를 두고 소문자로 비교한다. 0(리눅스 기본)은
            // 구분한다. 값이 없으면 규칙을 모른다.
            "mysql" | "mariadb" => context
                .and_then(|context| context.lower_case_table_names)
                .is_some_and(|value| value != 0),
            "sqlserver" | "mssql" => context
                .and_then(|context| context.collation.as_deref())
                .is_some_and(collation_is_case_insensitive),
            _ => false,
        };
        if folds {
            Self::Unicode
        } else {
            Self::Exact
        }
    }

    /// 컬럼 이름의 규칙. MySQL·MariaDB 컬럼은 서버 설정과 무관하게 대소문자를 구분하지 않는다.
    pub fn of_columns(doc: &CatalogDocument) -> Self {
        match doc.dialect.as_str() {
            "mysql" | "mariadb" => Self::Unicode,
            _ => Self::of_relations(doc),
        }
    }

    /// 같은 이름이면 같은 키가 된다.
    pub fn key(self, name: &str) -> String {
        match self {
            Self::Exact => name.to_owned(),
            Self::Ascii => name.to_ascii_lowercase(),
            Self::Unicode => name.to_lowercase(),
        }
    }
}

/// SQL Server collation 이름이 대소문자 접기로 비교해도 되는 대소문자 무시(`_CI`)인가.
///
/// 이름은 `_`로 나뉜 속성 목록(`SQL_Latin1_General_CP1_CI_AS`,
/// `Latin1_General_100_CI_AS_SC_UTF8`)이다. `CS`·`BIN`·`BIN2` collation에는 `CI` 속성이
/// 없으므로 `CI` 속성의 유무만 본다. 터키어·아제르바이잔어(와 코드 페이지 1254 SQL
/// collation)의 CI는 `i`와 `I`를 같은 글자로 보지 않아(ı·İ가 따로 있다) 일반 접기가
/// 거짓 매치를 만든다. 그 규칙은 내지 못하므로 접지 않는다. 형식을 모르면 구분하는 쪽으로 본다.
pub fn collation_is_case_insensitive(collation: &str) -> bool {
    let parts: Vec<&str> = collation.split('_').collect();
    let dotted_i_rules = parts.iter().any(|part| {
        ["Turkish", "Azeri", "CP1254"]
            .iter()
            .any(|name| part.eq_ignore_ascii_case(name))
    });
    !dotted_i_rules && parts.iter().any(|part| part.eq_ignore_ascii_case("CI"))
}

/// 문서의 객체 kind 문자열을 정점 kind와 id 접미사로 바꾼다.
pub(crate) fn object_kind(kind: &str) -> (VertexKind, &'static str) {
    match kind {
        "view" => (VertexKind::View, "view"),
        "materialized-view" => (VertexKind::MaterializedView, "materialized-view"),
        "sequence" => (VertexKind::Sequence, "sequence"),
        "type" => (VertexKind::Type, "type"),
        "synonym" => (VertexKind::Synonym, "synonym"),
        _ => (VertexKind::Table, "table"),
    }
}

/// 이름이 겹친 객체 가운데 기본 id를 가질 순서. 관계가 먼저다.
///
/// 문서의 배열 순서로 정하면 같은 카탈로그를 다른 순서로 적은 두 문서에서 id가 뒤바뀌어 없는 변경이
/// 보고된다. 모든 종류에 서로 다른 순위를 주어 순서가 끼어들 자리를 없앤다.
fn base_id_rank(kind: VertexKind) -> u8 {
    match kind {
        VertexKind::Table => 0,
        VertexKind::View => 1,
        VertexKind::MaterializedView => 2,
        VertexKind::Synonym => 3,
        VertexKind::Sequence => 4,
        _ => 5,
    }
}

/// 같은 이름의 제약 가운데 기본 id를 갖지 못하는 제약이면 id에 붙일 접미사다.
///
/// 키 제약(PK·UNIQUE)이 기본 id를 갖는다. 그래야 이름이 같은 FK를 지우거나 더할 때 남은 제약의 id가
/// 움직이지 않는다. 이름과 종류까지 같은데 정의가 다른 제약은 `fk-2`처럼 번호로 가른다. 하나로 합치면 다른
/// 제약의 컬럼과 대상이 조용히 사라진다. 번호는 정의의 순서라 문서의 배열 순서에 달리지 않는다.
pub(crate) fn constraint_suffix(object: &ObjectDoc, constraint: &ConstraintDoc) -> Option<String> {
    fn rank(kind: &str) -> (u8, &str) {
        let known = ["pk", "unique", "check", "fk"];
        let position = known.iter().position(|name| *name == kind);
        (position.unwrap_or(known.len()) as u8, kind)
    }
    let own = rank(&constraint.kind);
    let mut shares_name = false;
    let mut twins = BTreeSet::new();
    for other in &object.constraints {
        if other.name != constraint.name {
            continue;
        }
        shares_name |= rank(&other.kind) < own;
        if other.kind == constraint.kind && other != constraint {
            twins.insert(format!("{other:?}"));
        }
    }
    let definition = (!twins.is_empty()).then(|| format!("{constraint:?}"));
    let earlier = definition.map_or(0, |own| twins.range(..own).count());
    if earlier > 0 {
        Some(format!("{}-{}", constraint.kind, earlier + 1))
    } else {
        shares_name.then(|| constraint.kind.clone())
    }
}

/// 스키마 객체들의 정점 id를 `schema.objects`와 같은 순서로 돌려준다.
///
/// Db2·SQL Server처럼 타입이나 시퀀스가 테이블과 이름 공간을 나눠 쓰지 않는 서버에서는 `t` 테이블과
/// `t` 타입이 함께 있다. 관계가 기본 id를 갖고 나머지는 `t@type`으로 갈라, 나중 객체가 조용히
/// 사라지지 않고 문서의 객체 순서도 id를 바꾸지 않는다.
pub fn object_ids(schema: &SchemaDoc) -> Vec<VertexId> {
    let mut holders: BTreeMap<&str, VertexKind> = BTreeMap::new();
    for object in &schema.objects {
        let kind = object_kind(&object.kind).0;
        let holder = holders.entry(&object.name).or_insert(kind);
        if base_id_rank(kind) < base_id_rank(*holder) {
            *holder = kind;
        }
    }
    schema
        .objects
        .iter()
        .map(|object| {
            let base = VertexId::object(&schema.name, &object.name);
            let (kind, suffix) = object_kind(&object.kind);
            if holders.get(object.name.as_str()) == Some(&kind) {
                base
            } else {
                VertexId::from_raw(&format!("{}@{suffix}", base.as_str()))
            }
        })
        .collect()
}

/// 이름 하나를 찾은 결과.
pub(crate) enum Found<T> {
    One(T),
    Missing,
    /// 대소문자만 다른 후보가 여럿이라 고르지 않았다.
    Ambiguous(usize),
}

/// 색인에 든 객체 하나.
pub(crate) struct NamedObject<'a> {
    pub(crate) schema: &'a str,
    pub(crate) object: &'a ObjectDoc,
    pub(crate) id: VertexId,
}

/// 문서의 관계와 타입을 이름 규칙으로 찾는다.
pub(crate) struct CatalogNames<'a> {
    relation_case: NameCase,
    column_case: NameCase,
    relations: BTreeMap<(String, String), Vec<NamedObject<'a>>>,
    types: BTreeMap<(String, String), Vec<NamedObject<'a>>>,
}

impl<'a> CatalogNames<'a> {
    pub(crate) fn new(doc: &'a CatalogDocument) -> Self {
        let relation_case = NameCase::of_relations(doc);
        let mut names = Self {
            relation_case,
            column_case: NameCase::of_columns(doc),
            relations: BTreeMap::new(),
            types: BTreeMap::new(),
        };
        for schema in &doc.schemas {
            for (object, id) in schema.objects.iter().zip(object_ids(schema)) {
                let index = match object.kind.as_str() {
                    "sequence" => continue,
                    "type" => &mut names.types,
                    _ => &mut names.relations,
                };
                let key = (
                    relation_case.key(&schema.name),
                    relation_case.key(&object.name),
                );
                index.entry(key).or_default().push(NamedObject {
                    schema: &schema.name,
                    object,
                    id,
                });
            }
        }
        names
    }

    pub(crate) fn relation(&self, schema: &str, name: &str) -> Found<&NamedObject<'a>> {
        self.find(&self.relations, schema, name)
    }

    fn find<'n>(
        &self,
        index: &'n BTreeMap<(String, String), Vec<NamedObject<'a>>>,
        schema: &str,
        name: &str,
    ) -> Found<&'n NamedObject<'a>> {
        let key = (self.relation_case.key(schema), self.relation_case.key(name));
        let candidates = index.get(&key).map(Vec::as_slice).unwrap_or_default();
        let exact = candidates
            .iter()
            .find(|entry| entry.schema == schema && entry.object.name == name);
        match (exact, candidates) {
            (Some(entry), _) => Found::One(entry),
            (None, []) => Found::Missing,
            (None, [entry]) => Found::One(entry),
            (None, many) => Found::Ambiguous(many.len()),
        }
    }

    /// 두 컬럼 이름이 같은 컬럼을 가리키는가.
    pub(crate) fn same_column(&self, left: &str, right: &str) -> bool {
        self.column_case.key(left) == self.column_case.key(right)
    }

    /// 객체가 담은 컬럼의 정점. 정확한 이름이 먼저이고, 없으면 규칙이 같은 하나뿐인 후보다.
    pub(crate) fn column(&self, graph: &Graph, table: &VertexId, name: &str) -> Option<VertexId> {
        let columns = || {
            graph
                .outgoing(table)
                .iter()
                .filter(|edge| edge.kind == EdgeKind::Contains)
                .filter_map(|edge| graph.vertex(&edge.to))
                .filter(|vertex| vertex.kind == VertexKind::Column)
        };
        if let Some(exact) = columns().find(|vertex| vertex.name == name) {
            return Some(exact.id.clone());
        }
        let mut folded = columns().filter(|vertex| self.same_column(&vertex.name, name));
        let first = folded.next()?;
        folded.next().is_none().then(|| first.id.clone())
    }

    /// 컬럼 `data_type` 원문이 가리키는 수집한 타입. 내장 타입은 카탈로그에 없어 `Missing`이다.
    ///
    /// 스키마를 적지 않은 이름은 소유 스키마를 먼저 보고, 없으면 그 이름의 타입이 하나뿐일 때만 잇는다.
    pub(crate) fn data_type(&self, schema: &str, data_type: &str) -> Found<&NamedObject<'a>> {
        if self.types.is_empty() {
            return Found::Missing;
        }
        match type_name(data_type).as_deref() {
            Some([name]) => match self.find(&self.types, schema, name) {
                Found::Missing => {
                    let key = self.relation_case.key(name);
                    let mut elsewhere = self
                        .types
                        .iter()
                        .filter(|((_, candidate), _)| *candidate == key)
                        .flat_map(|(_, entries)| entries);
                    match (elsewhere.next(), elsewhere.count()) {
                        (None, _) => Found::Missing,
                        (Some(entry), 0) => Found::One(entry),
                        (Some(_), more) => Found::Ambiguous(more + 1),
                    }
                }
                found => found,
            },
            Some([schema, name]) => self.find(&self.types, schema, name),
            _ => Found::Missing,
        }
    }
}

/// `"app"."Mood"[]`·`mood(3)`에서 배열·길이 표시를 뗀 이름 부분들. 이름 모양이 아니면 None이다.
fn type_name(data_type: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut rest = data_type.trim();
    loop {
        let (part, after) = match rest.chars().next()? {
            quote @ ('"' | '[') => {
                let close = if quote == '[' { ']' } else { quote };
                quoted_part(&rest[1..], close)?
            }
            _ => {
                let end = rest.find(['.', '(', '[', ' ']).unwrap_or(rest.len());
                (rest[..end].to_owned(), &rest[end..])
            }
        };
        if part.is_empty() {
            return None;
        }
        parts.push(part);
        match after.strip_prefix('.') {
            Some(next) => rest = next,
            // 이름 뒤에는 길이와 배열 표시만 온다. `character varying`은 내장 타입의 여러 단어 이름이다.
            None if after.is_empty() || after.starts_with(['(', '[']) => return Some(parts),
            None => return None,
        }
    }
}

/// 여는 인용 뒤에서 닫는 인용까지 읽는다. 두 번 겹친 닫는 인용은 그 글자 하나다.
fn quoted_part(text: &str, close: char) -> Option<(String, &str)> {
    let mut part = String::new();
    let mut characters = text.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if character != close {
            part.push(character);
        } else if characters.next_if(|(_, next)| *next == close).is_some() {
            part.push(close);
        } else {
            return Some((part, &text[index + close.len_utf8()..]));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 타입_이름은_배열과_길이를_떼고_인용을_지킨다() {
        let parts = |text: &str| type_name(text);
        let owned = |parts: &[&str]| Some(parts.iter().map(|part| part.to_string()).collect());
        assert_eq!(parts("mood"), owned(&["mood"]));
        assert_eq!(parts("app.mood[]"), owned(&["app", "mood"]));
        assert_eq!(
            parts("\"app\".\"My \"\"Type\"\"\"(3)"),
            owned(&["app", "My \"Type\""])
        );
        assert_eq!(parts("[dbo].[Phone]"), owned(&["dbo", "Phone"]));
        assert_eq!(parts("character varying(20)"), None);
        assert_eq!(parts(""), None);
    }
}
