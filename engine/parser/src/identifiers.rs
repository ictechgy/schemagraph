//! 인용하지 않은 식별자를 방언이 접는 규칙 하나를 모든 분석 경로가 함께 쓰게 한다.
//!
//! 뷰의 컬럼 해석(`scope`)과 routine·trigger의 객체 단위 해석이 서로 다른 규칙을 쓰면 같은 몸체의
//! 객체 간선과 컬럼 간선이 다른 테이블을 가리킨다. 접기는 인용 여부를 아는 AST 단계에서 끝내고,
//! 그 뒤의 카탈로그 조회는 접은 철자를 그대로 비교한다.

use sqlparser::ast::Ident;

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
        match after.trim_start().strip_prefix('.') {
            Some(next) => rest = next.trim_start(),
            None => return Some((parts, after)),
        }
    }
}

/// 이름 부분 하나와 그 뒤 나머지.
pub(crate) fn name_part(text: &str, folding: Folding) -> Option<(String, &str)> {
    let open = text.chars().next()?;
    let close = match open {
        '"' | '`' => open,
        '[' => ']',
        _ => {
            let end = text
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '#')))
                .unwrap_or(text.len());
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
