//! 인용하지 않은 식별자를 방언이 접는 규칙 하나를 모든 분석 경로가 함께 쓰게 한다.
//!
//! 뷰의 컬럼 해석(`scope`)과 routine·trigger의 객체 단위 해석이 서로 다른 규칙을 쓰면 같은 몸체의
//! 객체 간선과 컬럼 간선이 다른 테이블을 가리킨다. 접기는 인용 여부를 아는 AST 단계에서 끝내고,
//! 그 뒤의 카탈로그 조회는 접은 철자를 그대로 비교한다.

use std::cell::Cell;

use sqlparser::ast::Ident;

use super::constant_sql::{parse_string, TextDialect};

/// 인용하지 않은 식별자를 접는 방식.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Folding {
    /// 철자를 그대로 둔다. 대소문자 비교는 collation이나 서버 설정이 정한다.
    #[default]
    Preserve,
    /// PostgreSQL — ASCII 글자만 소문자로 접는다.
    AsciiLower,
    /// Oracle·Db2 — 대문자로 접는다.
    Upper,
}

impl Folding {
    /// 문서 방언의 접기 규칙이다.
    pub(crate) fn for_dialect(dialect: &str) -> Self {
        match dialect {
            "postgres" | "postgresql" => Self::AsciiLower,
            "oracle" | "db2" => Self::Upper,
            _ => Self::Preserve,
        }
    }

    /// 인용하지 않은 이름을 접는다.
    ///
    /// PostgreSQL은 UTF-8 데이터베이스에서 ASCII만 접는다(`downcase_identifier`의 `enc_is_single_byte`
    /// 조건). Unicode 규칙으로 접으면 `ΑΣ`가 카탈로그에 없는 `ας`가 된다. Oracle·Db2의 대문자 접기는
    /// 글자 수를 바꾸지 않으므로, 대문자가 여러 글자인 문자(`ß`)는 그대로 둔다.
    pub(crate) fn fold(self, value: &str) -> String {
        match self {
            Self::Preserve => value.to_owned(),
            Self::AsciiLower => value.to_ascii_lowercase(),
            Self::Upper => upper(value),
        }
    }

    /// 인용 이름은 그대로, 인용하지 않은 이름은 접어서 돌려준다.
    pub(crate) fn ident(self, ident: &Ident) -> String {
        if ident.quote_style.is_some() {
            ident.value.clone()
        } else {
            self.fold(&ident.value)
        }
    }
}

/// 방언마다 다른 이름의 표기 규칙.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spelling {
    /// `[이름]`이 인용 이름인가. SQL Server와 SQLite만 그렇다. 다른 방언의 `[`는 배열 첨자나 타입의 일부다.
    pub(crate) brackets: bool,
    /// PostgreSQL의 식별자 글자를 쓰는가. ASCII 밖 글자는 결합 문자와 이모지까지 모두 이름의 일부고 `#`은 연산자다.
    postgres: bool,
}

thread_local! {
    static SPELLING: Cell<Spelling> = const {
        Cell::new(Spelling { brackets: true, postgres: false })
    };
}

impl Spelling {
    pub(crate) fn for_dialect(dialect: &str) -> Self {
        Self {
            brackets: matches!(dialect, "sqlserver" | "mssql" | "sqlite"),
            postgres: matches!(dialect, "postgres" | "postgresql"),
        }
    }

    /// 지금 읽는 문서의 규칙.
    pub(crate) fn current() -> Self {
        SPELLING.get()
    }

    /// 돌려준 값이 살아 있는 동안 이 스레드의 이름을 이 규칙으로 읽는다.
    ///
    /// 문서 하나는 한 스레드에서 한 방언으로 읽는다. 텍스트를 훑는 도우미마다 방언을 인자로 넘기면 한 곳만 빠져도
    /// 스캐너끼리 인용 경계가 어긋나므로, 문서의 진입점에서 한 번 정한다.
    pub(crate) fn enter(self) -> SpellingScope {
        SpellingScope(SPELLING.replace(self))
    }

    /// 인용하지 않은 이름에 쓸 수 있는 글자인가.
    pub(crate) fn continues(self, character: char) -> bool {
        match character {
            '_' | '$' => true,
            '#' => !self.postgres,
            _ if character.is_ascii() => character.is_ascii_alphanumeric(),
            // 다른 방언에서는 전각 공백처럼 ASCII 밖의 공백이 이름을 끝낸다.
            _ => !self.is_space(character),
        }
    }

    /// 토큰을 가르는 공백인가. PostgreSQL의 공백은 ASCII뿐이라 U+00A0은 앞뒤 어디에 있어도 이름의 글자다.
    fn is_space(self, character: char) -> bool {
        character.is_whitespace() && (character.is_ascii() || !self.postgres)
    }
}

/// 지금 읽는 문서의 공백만 잘라 내는 `str::trim`.
///
/// Rust의 `trim`은 유니코드 공백을 모두 잘라, PostgreSQL에서 이름의 일부인 U+00A0을 지운다. 그러면 `"alt\u{a0}"`과
/// `alt\u{a0}`이 다른 변수가 된다. 원문 SQL의 앞뒤 공백은 이 함수들로만 자른다.
pub(crate) trait SqlTrim {
    fn sql_trim(&self) -> &str;
    fn sql_trim_start(&self) -> &str;
    fn sql_trim_end(&self) -> &str;
}

impl SqlTrim for str {
    fn sql_trim(&self) -> &str {
        let spelling = Spelling::current();
        self.trim_matches(|character| spelling.is_space(character))
    }

    fn sql_trim_start(&self) -> &str {
        let spelling = Spelling::current();
        self.trim_start_matches(|character| spelling.is_space(character))
    }

    fn sql_trim_end(&self) -> &str {
        let spelling = Spelling::current();
        self.trim_end_matches(|character| spelling.is_space(character))
    }
}

/// [`Spelling::enter`]가 끝나면 앞 규칙으로 되돌린다.
#[must_use]
pub(crate) struct SpellingScope(Spelling);

impl Drop for SpellingScope {
    fn drop(&mut self) {
        SPELLING.set(self.0);
    }
}

/// 텍스트 앞머리에서 인용하지 않은 이름의 글자가 이어지는 바이트 길이.
pub(crate) fn name_len(text: &str) -> usize {
    let spelling = Spelling::current();
    text.find(|character| !spelling.continues(character))
        .unwrap_or(text.len())
}

/// 글자마다 한 글자로 대응하는 대문자만 접는다.
pub(crate) fn upper(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            let mut mapped = character.to_uppercase();
            match (mapped.next(), mapped.next()) {
                (Some(single), None) => single,
                _ => character,
            }
        })
        .collect()
}

/// `a."b.c".d` 꼴의 원문 이름을 부분으로 나눈다. 인용 안의 점은 구분자가 아니다.
///
/// 돌려주는 값은 (접은 이름 부분, 이름 뒤 나머지)다. 이름으로 시작하지 않거나 인용이 닫히지 않으면
/// `None`이다. 파서가 읽지 못하는 자리(trigger의 `EXECUTE FUNCTION`, `nextval('…')` 문자열)에서만 쓴다.
pub(crate) fn split_name(text: &str, folding: Folding) -> Option<(Vec<String>, &str)> {
    let mut parts = Vec::new();
    let mut rest = text;
    loop {
        let (part, after) = name_part(rest, folding)?;
        parts.push(part);
        match after.sql_trim_start().strip_prefix('.') {
            Some(next) => rest = next.sql_trim_start(),
            None => return Some((parts, after)),
        }
    }
}

/// 원문에 적힌 이름 부분 하나를 따옴표와 `U&"…" UESCAPE '…'`까지 그대로 읽고, 그 뒤 나머지를 함께 돌려준다.
/// `UESCAPE` 절이 있는데 그 문자를 읽지 못하면 어느 이름인지 모르므로 None이다.
pub(crate) fn raw_name(text: &str) -> Option<(&str, &str)> {
    let after = match unicode_body(text) {
        Some(body) => {
            let (_, after) = name_part(body, Folding::Preserve)?;
            escape_clause(after)?.map_or(after, |(_, rest)| rest)
        }
        None => name_part(text, Folding::Preserve)?.1,
    };
    Some((&text[..text.len() - after.len()], after))
}

/// PostgreSQL `U&"…"`이면 여는 따옴표부터의 텍스트다.
pub(crate) fn unicode_body(text: &str) -> Option<&str> {
    text.strip_prefix(['U', 'u'])?
        .strip_prefix('&')
        .filter(|body| body.starts_with('"'))
}

/// `UESCAPE '!'`의 문자와 그 뒤 나머지. 절을 생략했으면 `Some(None)`, 절이 있는데 읽지 못하면 None이다.
///
/// PostgreSQL은 이 자리에 `E'!'`와 `$a$!$a$`도 받는다.
fn escape_clause(after: &str) -> Option<Option<(char, &str)>> {
    let tail = super::skip_ws_comments(after);
    if !super::starts_with_keyword(tail, "UESCAPE") {
        return Some(None);
    }
    let literal = super::skip_ws_comments(&tail["UESCAPE".len()..]);
    let (value, end) = parse_string(literal, 0, TextDialect::Postgres)?;
    let rest = &literal[end..];
    let mut characters = value.chars();
    let escape = characters.next().filter(|escape| {
        !escape.is_ascii_hexdigit()
            && !escape.is_whitespace()
            && !matches!(escape, '+' | '\'' | '"')
    })?;
    // 줄을 바꿔 이어 적은 리터럴(`'' ⏎ '!'`)은 한 문자열이다. 이어 붙이지 않고 읽지 못한 것으로 둔다.
    let continued = super::skip_ws_comments(rest).starts_with('\'');
    (characters.next().is_none() && !continued).then_some(Some((escape, rest)))
}

/// PostgreSQL `U&"sql\005fcmd"`의 이스케이프를 푼 이름. 잘못된 이스케이프면 None이다.
pub(crate) fn unicode_name(text: &str) -> Option<String> {
    let (value, after) = name_part(unicode_body(text)?, Folding::Preserve)?;
    let escape = escape_clause(after)?.map_or('\\', |(escape, _)| escape);
    let mut name = String::new();
    let mut rest = value.as_str();
    while let Some(position) = rest.find(escape) {
        name.push_str(&rest[..position]);
        rest = &rest[position + escape.len_utf8()..];
        if let Some(after) = rest.strip_prefix(escape) {
            name.push(escape);
            rest = after;
            continue;
        }
        let (digits, width) = match rest.strip_prefix('+') {
            Some(digits) => (digits, 6),
            None => (rest, 4),
        };
        let digits = digits
            .get(..width)
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
        // 서로게이트 쌍으로 적은 글자는 풀지 않는다.
        name.push(char::from_u32(u32::from_str_radix(digits, 16).ok()?)?);
        rest = &rest[rest.len().min(width + usize::from(rest.starts_with('+')))..];
    }
    name.push_str(rest);
    Some(name)
}

/// 이름 부분 하나와 그 뒤 나머지.
pub(crate) fn name_part(text: &str, folding: Folding) -> Option<(String, &str)> {
    let open = text.chars().next()?;
    let close = match open {
        '"' | '`' => open,
        '[' if Spelling::current().brackets => ']',
        _ => {
            let end = name_len(text);
            return (end > 0).then(|| (folding.fold(&text[..end]), &text[end..]));
        }
    };
    let mut value = String::new();
    let mut characters = text.char_indices().skip(1).peekable();
    while let Some((index, character)) = characters.next() {
        if character != close {
            value.push(character);
        } else if characters.peek().is_some_and(|&(_, next)| next == close) {
            value.push(close);
            characters.next();
        } else {
            return Some((value, &text[index + close.len_utf8()..]));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 접기는_방언마다_글자_범위가_다르다() {
        assert_eq!(Folding::AsciiLower.fold("ΑΣ_T"), "ΑΣ_t");
        assert_eq!(Folding::Upper.fold("étudiants"), "ÉTUDIANTS");
        assert_eq!(Folding::Upper.fold("straße"), "STRAßE");
        assert_eq!(Folding::Preserve.fold("Mixed"), "Mixed");
    }

    #[test]
    fn 이름의_글자와_대괄호는_문서의_방언을_따른다() {
        let read = |text| name_part(text, Folding::Preserve).map(|(name, _)| name);
        {
            let _scope = Spelling::for_dialect("postgres").enter();
            assert_eq!(
                read("alte\u{301}$x$ ALIAS").as_deref(),
                Some("alte\u{301}$x$")
            );
            assert_eq!(read("😀 + 1").as_deref(), Some("😀"));
            assert_eq!(read("v#1").as_deref(), Some("v"));
            assert_eq!(read("[a]"), None);
        }
        // 범위가 끝나면 앞 규칙으로 돌아온다.
        assert_eq!(read("v#1").as_deref(), Some("v#1"));
        assert_eq!(read("[a]").as_deref(), Some("a"));
        let _scope = Spelling::for_dialect("sqlserver").enter();
        assert_eq!(read("@a"), None);
        assert_eq!(read("a\u{3000}b").as_deref(), Some("a"));
    }

    #[test]
    fn 유니코드_이름은_이스케이프를_풀고_끝까지_읽는다() {
        for (text, name, after) in [
            ("U&\"sql\\005fcmd\" := 1", Some("sql_cmd"), " := 1"),
            ("u&\"a\\+00005Fb\".c", Some("a_b"), ".c"),
            ("U&\"a!005fb!!\" UESCAPE '!')", Some("a_b!"), ")"),
            ("U&\"a\\00\"", None, ""),
            ("U&\"a\\d83d\"", None, ""),
        ] {
            assert_eq!(raw_name(text).map(|(_, rest)| rest), Some(after), "{text}");
            assert_eq!(unicode_name(text).as_deref(), name, "{text}");
        }
        for clause in ["E'!'", "e'\\x21'", "$$!$$", "$a$!$a$", "/* 문자 */ '!'"] {
            let text = format!("U&\"a!005fb\" uescape {clause}, c");
            assert_eq!(
                raw_name(&text).map(|(_, rest)| rest),
                Some(", c"),
                "{clause}"
            );
            assert_eq!(unicode_name(&text).as_deref(), Some("a_b"), "{clause}");
        }
        // 절이 있는데 읽지 못하면 생략한 것으로 보지 않는다.
        for clause in [
            "", "!", "'!!'", "''", "'a'", "'+'", "E'!", "''\n'!'", "U&'!'",
        ] {
            let text = format!("U&\"a!005fb\" UESCAPE {clause}");
            assert_eq!(raw_name(&text), None, "{clause}");
            assert_eq!(unicode_name(&text), None, "{clause}");
        }
        assert_eq!(raw_name("U & \"a\""), Some(("U", " & \"a\"")));
    }

    #[test]
    fn 인용_이름의_점과_공백과_이중_인용은_이름의_일부다() {
        let split = |text| split_name(text, Folding::AsciiLower);
        assert_eq!(
            split("\"foo.bar\"()"),
            Some((vec!["foo.bar".to_owned()], "()"))
        );
        assert_eq!(
            split("App . \"Foo \"\"x\"\"\"(1)"),
            Some((vec!["app".to_owned(), "Foo \"x\"".to_owned()], "(1)"))
        );
        assert_eq!(split("\"open"), None);
        assert_eq!(split("(x)"), None);
    }
}
