//! 주석의 경계를 스캐너마다 다르게 읽지 않게, 몸체를 읽기 전에 주석을 한 가지 모양으로 바꾼다.
//!
//! 문장 분할은 중첩 주석을 알지만 이름 앞의 주석을 건너뛰는 코드와 sqlparser의 줄 주석은 그렇지 않다. 한 곳이라도
//! 경계를 다르게 읽으면 `ALIAS FOR` 선언이나 문장이 소리 없이 사라진다. 그래서 주석 안의 `/*`·`*/`를 지우고, 줄
//! 주석을 끝내는 홀로 선 CR을 LF로 바꾼다. 바이트 길이와 글자 수는 그대로다. MySQL은 `mysql_text`가 따로 바꾼다.

use std::borrow::Cow;

use super::{skip_line_comment, QuoteScanner};

/// 주석을 바꾼 텍스트와, 닫히지 않은 블록 주석이 있는가. `nests`는 방언이 블록 주석을 중첩해 읽는가다.
pub(crate) fn flatten(text: &str, mut nests: bool) -> (Cow<'_, str>, bool) {
    let lone_cr = text.contains('\r') && text.contains("--");
    if !lone_cr && !text.contains("/*") {
        return (Cow::Borrowed(text), false);
    }
    let quotes = QuoteScanner::new(text);
    let bytes = text.as_bytes();
    let mut output: Option<Vec<u8>> = None;
    let mut unclosed = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"--") {
            let end = skip_line_comment(text, i);
            if bytes[end - 1] == b'\r' {
                output.get_or_insert_with(|| bytes.to_vec())[end - 1] = b'\n';
            }
            i = end;
        } else if bytes[i..].starts_with(b"/*") {
            let Some(flat) = text[i + 2..].find("*/").map(|at| i + 2 + at + 2) else {
                unclosed = true;
                break;
            };
            // 안쪽에 `/*`가 있거나 `/*/`처럼 닫는 표시와 겹치면 스캐너마다 끝이 다르다.
            let mut end = flat;
            if text[i + 2..flat - 1].contains("/*") {
                if nests {
                    match closed_block_comment(text, i) {
                        Some(nested) => end = nested,
                        // 중첩을 모르는 방언의 텍스트로 보고 읽되, 경계가 확실하지 않다고 알린다. 다시 끝까지 훑지
                        // 않아 길이에 선형이다.
                        None => (nests, unclosed) = (false, true),
                    }
                }
                let output = output.get_or_insert_with(|| bytes.to_vec());
                for byte in &mut output[i + 2..end - 2] {
                    if matches!(*byte, b'/' | b'*') {
                        *byte = b' ';
                    }
                }
            }
            i = end;
        } else {
            i = quotes.end(i).unwrap_or(i + 1);
        }
    }
    let text = match output {
        // ASCII 한 바이트를 ASCII 한 바이트로만 바꾸므로 UTF-8이 깨지지 않는다.
        Some(bytes) => String::from_utf8(bytes).map_or(Cow::Borrowed(text), Cow::Owned),
        None => Cow::Borrowed(text),
    };
    (text, unclosed)
}

/// 중첩으로 읽은 블록 주석의 끝 다음 위치. 텍스트 끝까지 닫히지 않으면 None이다.
fn closed_block_comment(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let (mut depth, mut at) = (1usize, start + 2);
    while at + 1 < bytes.len() {
        match &bytes[at..at + 2] {
            b"/*" => depth += 1,
            b"*/" => depth -= 1,
            _ => {
                at += 1;
                continue;
            }
        }
        at += 2;
        if depth == 0 {
            return Some(at);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 주석_경계를_한_모양으로_바꾸고_나머지는_그대로_둔다() {
        for (text, expected, unclosed) in [
            ("a /* x /* y */ z */ b", "a /* x    y    z */ b", false),
            // 중첩을 모르는 방언의 주석은 첫 `*/`에서 끝난다.
            (
                "a /* x /* y */ b; /* c */",
                "a /* x    y */ b; /* c */",
                true,
            ),
            ("a /* x /*/ b", "a /* x  */ b", true),
            (
                "a -- x\r b -- y\r\n c -- z\n",
                "a -- x\n b -- y\r\n c -- z\n",
                false,
            ),
            ("a -- x /* y\n b", "a -- x /* y\n b", false),
            (
                "'/* x /* y */ */' \"--\r\" $$ -- x\r $$",
                "'/* x /* y */ */' \"--\r\" $$ -- x\r $$",
                false,
            ),
            (
                "a /* 한글 /* 가 */ 나 */ b\r",
                "a /* 한글    가    나 */ b\r",
                false,
            ),
            ("a /* x", "a /* x", true),
            ("a\r\nb", "a\r\nb", false),
        ] {
            let (flat, open) = flatten(text, true);
            assert_eq!((flat.as_ref(), open), (expected, unclosed), "{text:?}");
            assert_eq!(flat.len(), text.len(), "{text:?}");
        }
    }

    #[test]
    fn 중첩하지_않는_방언은_첫_끝_표시에서_주석을_끝낸다() {
        let (flat, open) = flatten("/* a /* b */ DELETE FROM t; -- c */", false);
        assert_eq!(
            (flat.as_ref(), open),
            ("/* a    b */ DELETE FROM t; -- c */", false)
        );
    }

    #[test]
    fn 긴_중첩_주석과_닫히지_않는_주석을_선형으로_읽는다() {
        let long = format!("alt /* a /* b */ {} */ ALIAS", "x".repeat(200_000));
        let flat = flatten(&long, true).0;
        assert!(flat.ends_with("x */ ALIAS"));
        assert_eq!(flat.matches("*/").count(), 1);
        let open = "BEGIN /* /* */ ".repeat(100_000);
        assert_eq!(flatten(&open, true).0.matches("/*").count(), 100_000);
    }
}
