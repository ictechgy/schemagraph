//! MySQL·MariaDB 원문의 주석과 문자열 이스케이프를 공통 스캐너가 아는 모양으로 바꾼다.
//!
//! 문장 분할·키워드 탐색·동적 SQL 추출은 모두 `''` 이스케이프와 `--`·`/* */` 주석만 안다. 스캐너마다
//! MySQL 분기를 두면 하나만 빠져도 주석 속 SQL이 쓰기 간선이 된다. 그래서 몸체를 읽기 전에 한 번만
//! 바꾼다 — 주석은 공백으로, `\'`는 `''`로, 주석이 아닌 `--1`은 뜻이 같은 `+ 1`로 쓴다. 글자 수와
//! 줄바꿈을 지키므로 AST 위치는 원문 좌표 그대로다.

use std::borrow::Cow;

/// 정규화한 원문과, 문서만으로 확정할 수 없는 해석.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MysqlText<'a> {
    /// 글자 수와 줄이 원문과 같은 텍스트.
    pub(crate) text: Cow<'a, str>,
    /// 서버가 버전에 따라 실행하는 주석(`/*!…*/`·`/*M!…*/`) 수. 내용은 읽지 않는다.
    pub(crate) executable_comments: usize,
    /// `NO_BACKSLASH_ESCAPES`에서도 문자열이 모두 닫혀, `sql_mode`를 모르면 문장 경계가 갈리는가.
    pub(crate) ambiguous_escapes: bool,
}

impl MysqlText<'_> {
    /// 분석을 완전하다고 주장할 수 없는 이유들.
    pub(crate) fn limitations(&self) -> Vec<String> {
        let mut messages = Vec::new();
        if self.executable_comments > 0 {
            messages.push(format!(
                "{} executable comment(s) (/*! ... */ or /*M! ... */) run only on some server versions and were not analyzed",
                self.executable_comments
            ));
        }
        if self.ambiguous_escapes {
            messages.push(
                "a backslash before a quote ends or continues the string depending on sql_mode NO_BACKSLASH_ESCAPES, which was not collected; the default mode was assumed".to_owned(),
            );
        }
        messages
    }
}

/// MySQL 어휘 규칙으로 읽어 공통 스캐너용 텍스트를 만든다.
pub(crate) fn normalize(body: &str) -> MysqlText<'_> {
    let scan = scan(body, true);
    // 저장된 몸체는 서버가 이미 읽은 텍스트다. 다른 해석에서 문자열이 닫히지 않으면 그 모드로는
    // 만들어질 수 없었으므로 모호하지 않다.
    let ambiguous_escapes = scan.escaped_quote && self::scan(body, false).closed;
    MysqlText {
        text: if scan.text == body {
            Cow::Borrowed(body)
        } else {
            Cow::Owned(scan.text)
        },
        executable_comments: scan.executable_comments,
        ambiguous_escapes,
    }
}

struct Scan {
    text: String,
    executable_comments: usize,
    escaped_quote: bool,
    /// 문자열·인용 식별자·블록 주석이 모두 닫혔는가.
    closed: bool,
}

fn scan(body: &str, backslash_escapes: bool) -> Scan {
    let characters: Vec<char> = body.chars().collect();
    let at = |index: usize| characters.get(index).copied();
    let mut scan = Scan {
        text: String::with_capacity(body.len()),
        executable_comments: 0,
        escaped_quote: false,
        closed: true,
    };
    let mut i = 0;
    while let Some(character) = at(i) {
        let end = match character {
            '\'' | '"' | '`' => {
                let escapes = backslash_escapes && character != '`';
                i = scan.copy_quoted(&characters, i, escapes);
                continue;
            }
            '#' => line_end(&characters, i),
            // `--` 뒤에 공백이나 제어 문자가 없으면 주석이 아니라 부호 두 개다.
            '-' if at(i + 1) == Some('-') => {
                if at(i + 2).is_some_and(|next| !next.is_whitespace() && !next.is_control()) {
                    scan.text.push_str("+ ");
                    i += 2;
                    continue;
                }
                line_end(&characters, i)
            }
            '/' if at(i + 1) == Some('*') => {
                let executable =
                    at(i + 2) == Some('!') || (at(i + 2) == Some('M') && at(i + 3) == Some('!'));
                scan.executable_comments += usize::from(executable);
                scan.block_comment_end(&characters, i + 2)
            }
            _ => {
                scan.text.push(character);
                i += 1;
                continue;
            }
        };
        scan.blank(&characters[i..end]);
        i = end;
    }
    scan
}

impl Scan {
    /// 주석을 줄바꿈만 남긴 공백으로 바꾼다. 앞뒤 단어가 붙지 않게 글자 수를 지킨다.
    fn blank(&mut self, comment: &[char]) {
        self.text.extend(comment.iter().map(|&character| {
            if matches!(character, '\n' | '\r') {
                character
            } else {
                ' '
            }
        }));
    }

    /// 인용 하나를 옮기며 `\'`를 `''`로 바꾸고, 끝 다음 위치를 돌려준다.
    fn copy_quoted(&mut self, characters: &[char], start: usize, escapes: bool) -> usize {
        let quote = characters[start];
        self.text.push(quote);
        let mut i = start + 1;
        while let Some(&character) = characters.get(i) {
            let next = characters.get(i + 1).copied();
            if escapes && character == '\\' {
                if next == Some(quote) {
                    self.escaped_quote = true;
                    self.text.push(quote);
                } else {
                    self.text.push(character);
                }
                self.text.extend(next);
                i += 2;
            } else if character == quote && next == Some(quote) {
                self.text.extend([quote, quote]);
                i += 2;
            } else {
                self.text.push(character);
                i += 1;
                if character == quote {
                    return i;
                }
            }
        }
        self.closed = false;
        characters.len()
    }

    /// 블록 주석이 끝난 다음 위치. MySQL은 주석을 중첩하지 않는다.
    fn block_comment_end(&mut self, characters: &[char], from: usize) -> usize {
        let close = characters
            .get(from..)
            .and_then(|rest| rest.windows(2).position(|pair| pair == ['*', '/']));
        match close {
            Some(offset) => from + offset + 2,
            None => {
                self.closed = false;
                characters.len()
            }
        }
    }
}

/// 줄 끝 위치. 줄바꿈 글자는 주석에 넣지 않는다.
fn line_end(characters: &[char], from: usize) -> usize {
    characters[from..]
        .iter()
        .position(|&character| character == '\n')
        .map_or(characters.len(), |offset| from + offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 주석은_글자_수와_줄을_지킨_공백이_된다() {
        for (source, expected) in [
            ("a # don't; b\nc", "a           \nc"),
            ("a -- don't\nc", "a         \nc"),
            ("a --\tx\nc", "a     \nc"),
            ("a /* 한글\n/* */ c", "a      \n      c"),
            ("SELECT 5--1", "SELECT 5+ 1"),
            ("'# x' `a#b` \"-- y\"", "'# x' `a#b` \"-- y\""),
        ] {
            let text = normalize(source).text;
            assert_eq!(text, expected, "{source}");
            assert_eq!(text.chars().count(), source.chars().count(), "{source}");
        }
    }

    #[test]
    fn 역슬래시_인용은_이중_인용으로_바뀌고_모호할_때만_알린다() {
        let single = normalize(r"VALUES('don\'t; x')");
        assert_eq!(single.text, "VALUES('don''t; x')");
        assert!(!single.ambiguous_escapes, "다른 모드에서는 닫히지 않는다");

        // 다른 모드에서는 뒤 따옴표가 주석 속이라 문자열이 모두 닫힌다.
        let commented = normalize(r"VALUES('a\'; DELETE FROM audit; -- ', 'b')");
        assert!(commented.ambiguous_escapes);
        let balanced = normalize(r"VALUES('a\'); DELETE FROM audit; \'')");
        assert!(balanced.ambiguous_escapes);
        assert_eq!(balanced.limitations().len(), 1);

        // `\\`는 역슬래시 하나라 뒤 따옴표가 문자열을 닫는다.
        assert_eq!(normalize(r"'a\\' # x").text, r"'a\\'    ");
        assert_eq!(normalize(r#""a\"b""#).text, r#""a""b""#);
    }

    #[test]
    fn 실행_주석만_센다() {
        let text = normalize("SELECT 1 /*!50000 , 2 */ /*M!100100 x */ /*+ hint */ /* c */");
        assert_eq!(text.executable_comments, 2);
        assert_eq!(text.text.trim_end(), "SELECT 1");
        assert_eq!(normalize("'/*! x */'").executable_comments, 0);
    }
}
