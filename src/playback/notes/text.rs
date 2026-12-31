use crate::NoteSelection;
use slint::StyledText;
use std::fmt::Write;

/// The first field can be an absolute minute count. Subfields are base 60.
pub(super) fn parse_time(value: &str) -> Option<i64> {
    let mut parts = value.trim().split(':');
    let first = parts.next()?;
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut seconds = first.parse::<i64>().ok()?;
    let mut count = 0;
    for part in parts {
        if count == 2 || part.len() != 2 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number = part.parse::<i64>().ok()?;
        if number >= 60 {
            return None;
        }
        seconds = seconds.checked_mul(60)?.checked_add(number)?;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    seconds.checked_mul(1000)
}

fn boundary(ch: char) -> bool {
    !ch.is_alphanumeric() && ch != '_'
}

/// Keep user text local: only generate links for complete, playable timecodes.
/// Escape other Markdown constructs, including arbitrary URLs and inline HTML.
fn markup(body: &str, duration: i64) -> (String, bool) {
    let mut out = String::new();
    let mut links = false;
    let mut chars = body.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        if ch.is_ascii_digit() || ch == ':' {
            while chars
                .peek()
                .is_some_and(|(_, next)| next.is_ascii_digit() || *next == ':')
            {
                chars.next();
            }
            let end = chars.peek().map_or(body.len(), |&(n, _)| n);
            let word = &body[i..end];
            if body[..i].chars().next_back().is_none_or(boundary)
                && body[end..].chars().next().is_none_or(boundary)
                && parse_time(word).is_some_and(|t| t < duration)
            {
                let _ = write!(out, "[{word}]({word})");
                links = true;
            } else {
                out.push_str(word);
            }
        } else {
            if ch.is_ascii_punctuation() && !matches!(ch, '*' | '~') {
                out.push('\\');
            }
            out.push(ch);
        }
    }
    (out, links)
}

pub(super) fn render(body: &str, duration: i64) -> (StyledText, bool) {
    let (text, links) = markup(body, duration);
    match StyledText::from_markdown(&text) {
        Ok(styled) => (styled, links),
        Err(_) => (StyledText::from_plain_text(body), false),
    }
}

/// Slint reports UTF-8 byte offsets, including a backwards selection.
pub(super) fn format(text: &str, anchor: i32, cursor: i32, mark: &str) -> NoteSelection {
    let offset = |pos: i32| text.floor_char_boundary((pos.max(0) as usize).min(text.len()));
    let start = offset(anchor.min(cursor));
    let end = offset(anchor.max(cursor));
    let (left, mid, right) = (&text[..start], &text[start..end], &text[end..]);
    let (body, from, to) = if mark.contains(':') {
        let before = if left.ends_with(char::is_alphanumeric) {
            " "
        } else {
            ""
        };
        let after = if right.starts_with(char::is_alphanumeric) {
            " "
        } else {
            ""
        };
        let pos = start + before.len() + mark.len() + after.len();
        (format!("{left}{before}{mark}{after}{right}"), pos, pos)
    } else if let (Some(a), Some(b)) = (left.strip_suffix(mark), right.strip_prefix(mark)) {
        (format!("{a}{mid}{b}"), a.len(), a.len() + mid.len())
    } else {
        (
            format!("{left}{mark}{mid}{mark}{right}"),
            start + mark.len(),
            end + mark.len(),
        )
    };
    NoteSelection {
        body: body.into(),
        start: from as i32,
        end: to as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timed_notes_format_unicode_and_parse_inline_links() {
        assert_eq!(parse_time("1:02:03"), Some(3_723_000));
        assert_eq!(parse_time(" 62:03 "), Some(3_723_000));
        for value in [
            "",
            "-1:15",
            "0:60",
            "1:3",
            "1:60:03",
            "99",
            "3:00:00:00",
            "9223372036854775807:00",
        ] {
            assert_eq!(parse_time(value), None);
        }
        let result = format("что 📌", 6, 0, "**");
        assert_eq!(result.body, "**что** 📌");
        assert_eq!(
            format(&result.body, result.start, result.end, "**").body,
            "что 📌"
        );
        assert_eq!(format("а", 2, 2, "1:20").body, "а 1:20");
        let body = "**Пример** (0:03), *1:01* и 0:00:09. abc0:01, 1:70, 5:03, 1:10сек";
        let (md, links) = markup(body, 90_000);
        assert!(links && render(body, 90_000).1);
        assert_eq!(md.matches("](").count(), 3);
        assert!(md.contains("[0:03](0:03)"));
        assert!(!markup("[текст](https://site.test)", 90_000).1);
    }
}
