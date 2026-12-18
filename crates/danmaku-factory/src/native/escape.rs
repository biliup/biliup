//! ASS escaping receives logical text, never XML source or entity syntax.

use std::io::{self, Write};

/// Stream unchanged runs and escapes without allocating a second full body.
pub(crate) fn write_ordinary(mut writer: impl Write, text: &str) -> io::Result<()> {
    let mut chars = text.char_indices().peekable();
    let mut start = 0;
    while let Some((at, ch)) = chars.next() {
        let replacement = match ch {
            '{' => Some("\\{"),
            '}' => Some("\\}"),
            ' ' => Some("\\h"),
            '\n' => Some("\\N"),
            _ => None,
        };
        if ch == '\\' && matches!(chars.peek(), Some((_, 'n' | 'N' | 'h'))) {
            writer.write_all(&text.as_bytes()[start..at])?;
            writer.write_all("\\\u{200b}".as_bytes())?;
            let (_, next) = chars.next().expect("peeked character");
            writer.write_all(&[next as u8])?;
            start = at + 2;
        } else if let Some(replacement) = replacement {
            writer.write_all(&text.as_bytes()[start..at])?;
            writer.write_all(replacement.as_bytes())?;
            start = at + ch.len_utf8();
        }
    }
    writer.write_all(&text.as_bytes()[start..])
}

pub(crate) fn is_safe_special_font_char(ch: char) -> bool {
    !ch.is_control() && !matches!(ch, ',' | '{' | '}' | '\\')
}

pub(crate) fn write_special_font_name(mut writer: impl Write, font_name: &str) -> io::Result<()> {
    let mut any = false;
    for ch in font_name.chars().filter(|&ch| is_safe_special_font_char(ch)) {
        if !any {
            writer.write_all(b"\\fn")?;
            any = true;
        }
        let mut utf8 = [0; 4];
        writer.write_all(ch.encode_utf8(&mut utf8).as_bytes())?;
    }
    Ok(())
}

/// Escape special (type 7) danmaku text after its generated `{...}` prefix.
/// Convert `/n` and any CR/LF line breaks into `\N` so a special event never
/// splits onto a new physical ASS line, and escape `{`/`}` and literal ASS
/// escape sequences while keeping spaces literal per type 7 convention.
pub(crate) fn write_special(mut writer: impl Write, text: &str) -> io::Result<()> {
    let mut chars = text.char_indices().peekable();
    let mut start = 0;
    while let Some((at, ch)) = chars.next() {
        if ch == '/' && matches!(chars.peek(), Some((_, 'n'))) {
            writer.write_all(&text.as_bytes()[start..at])?;
            writer.write_all(b"\\N")?;
            chars.next();
            start = at + 2;
        } else if ch == '\r' {
            writer.write_all(&text.as_bytes()[start..at])?;
            writer.write_all(b"\\N")?;
            if matches!(chars.peek(), Some((_, '\n'))) {
                chars.next();
                start = at + 2;
            } else {
                start = at + 1;
            }
        } else if ch == '\\' && matches!(chars.peek(), Some((_, 'n' | 'N' | 'h'))) {
            writer.write_all(&text.as_bytes()[start..at])?;
            writer.write_all("\\\u{200b}".as_bytes())?;
            let (_, next) = chars.next().expect("peeked character");
            writer.write_all(&[next as u8])?;
            start = at + 2;
        } else {
            let replacement = match ch {
                '{' => Some("\\{"),
                '}' => Some("\\}"),
                '\n' => Some("\\N"),
                _ => None,
            };
            if let Some(replacement) = replacement {
                writer.write_all(&text.as_bytes()[start..at])?;
                writer.write_all(replacement.as_bytes())?;
                start = at + ch.len_utf8();
            }
        }
    }
    writer.write_all(&text.as_bytes()[start..])
}

#[cfg(test)]
pub(crate) fn ordinary(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if matches!(chars.peek(), Some('n' | 'N' | 'h')) => {
                escaped.push_str("\\\u{200b}");
                escaped.push(chars.next().expect("peeked character"));
            }
            '{' => escaped.push_str("\\{"),
            '}' => escaped.push_str("\\}"),
            ' ' => escaped.push_str("\\h"),
            '\n' => escaped.push_str("\\N"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn entities_are_literal_and_ass_escapes_remain_text() {
        assert_eq!(
            ordinary("&lt; &#55357; {x} \\N \\h\n"),
            "&lt;\\h&#55357;\\h\\{x\\}\\h\\\u{200b}N\\h\\\u{200b}h\\N"
        );
        let text = "字😀e\u{301}".repeat(2048);
        assert_eq!(ordinary(&text), text);
        for text in [text.as_str(), "&lt; {中} \\N \\h\n", "abc\\", "\\\\N", ""] {
            let mut output = Vec::new();
            write_ordinary(&mut output, text).unwrap();
            assert_eq!(output, ordinary(text).into_bytes());
        }
    }

    #[test]
    fn special_text_and_font_names_neutralize_newlines_and_override_tags() {
        let mut out = Vec::new();
        write_special(
            &mut out,
            "x/nDialogue: 0,0:00:00.00,99:00:00.00,SP,,0000,0000,0000,,{\\p1}m 0 0\r\na\rb\nc \\N",
        )
        .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains('\n') && !rendered.contains('\r'));
        assert_eq!(
            rendered,
            "x\\NDialogue: 0,0:00:00.00,99:00:00.00,SP,,0000,0000,0000,,\\{\\p1\\}m 0 0\\Na\\Nb\\Nc \\\u{200b}N"
        );

        let mut font = Vec::new();
        write_special_font_name(&mut font, "微软雅黑\r\n,{}\\p1").unwrap();
        assert_eq!(String::from_utf8(font).unwrap(), "\\fn微软雅黑p1");

        let mut empty_font = Vec::new();
        write_special_font_name(&mut empty_font, "\r\n,{}\\").unwrap();
        assert!(empty_font.is_empty());
    }
}
