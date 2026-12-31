//! Makes foreign text safe to draw. Command output, file contents and model
//! text may hold terminal control sequences; written as they are, they would
//! move the cursor, recolour or retitle the user's terminal.
use std::borrow::Cow;

const TAB: usize = 4;

pub fn clean(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|c| c.is_control() && c != '\n') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut line_start = 0;
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                out.push('\n');
                line_start = out.len();
            }
            '\t' => {
                let column = unicode_width::UnicodeWidthStr::width(&out[line_start..]);
                out.extend(std::iter::repeat_n(' ', TAB - column % TAB));
            }
            // A progress bar redraws its line; keep the last state only.
            '\r' if !matches!(chars.peek(), None | Some('\n' | '\r')) => out.truncate(line_start),
            '\u{8}' if out.len() > line_start => {
                out.pop();
            }
            '\u{1b}' => skip_escape(&mut chars),
            '\u{9b}' => skip_csi(&mut chars),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => skip_csi(chars),
        // Strings (titles, clipboard, hyperlinks) end with BEL or ESC \.
        Some(']' | 'P' | 'X' | '^' | '_') => {
            while let Some(c) = chars.next() {
                if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                    break;
                }
                // Unterminated: do not swallow the rest of the output.
                if chars.peek() == Some(&'\n') {
                    break;
                }
            }
        }
        Some('(' | ')' | '#' | '%') => {
            chars.next();
        }
        _ => {}
    }
}

fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next_if(|c| *c != '\n') {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            break;
        }
    }
}

pub fn one_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Break one line into rows of at most `width` columns, keeping its indent.
pub fn wrap(line: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let indent: String = line.chars().take_while(|c| *c == ' ').collect();
    let indent = if indent.len() + 10 > width {
        ""
    } else {
        &indent
    };
    let width = width.max(2);
    let mut rows = vec![String::new()];
    let mut used = 0;
    for c in line.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            rows.push(indent.to_owned());
            used = indent.len();
        }
        used += w;
        rows.last_mut().unwrap().push(c);
    }
    rows
}

pub fn duration(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        60_000..3_600_000 => format!("{}m {:02}s", ms / 60_000, ms / 1000 % 60),
        3_600_000..86_400_000 => format!("{}h {:02}m", ms / 3_600_000, ms / 60_000 % 60),
        _ => format!("{}d {:02}h", ms / 86_400_000, (ms / 3_600_000) % 24),
    }
}

/// Format top-bar turn elapsed time with adaptive units (s -> m -> h -> d).
pub fn turn_duration(ms: u64) -> String {
    match ms {
        0..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        60_000..3_600_000 => format!("{}m {:02}s", ms / 60_000, ms / 1000 % 60),
        3_600_000..86_400_000 => format!("{}h {:02}m", ms / 3_600_000, ms / 60_000 % 60),
        _ => format!("{}d {:02}h", ms / 86_400_000, (ms / 3_600_000) % 24),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_control_sequences_but_keeps_text() {
        for (raw, shown) in [
            ("plain 中文\nnext", "plain 中文\nnext"),
            ("\u{1b}[1;31mred\u{1b}[0m", "red"),
            ("\u{1b}]0;evil title\u{7}ok", "ok"),
            ("\u{1b}]52;c;ZXZpbA==\u{1b}\\ok", "ok"),
            ("\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\", "link"),
            ("\u{1b}]open\nkept", "\nkept"),
            ("a\tb\n\tc", "a   b\n    c"),
            ("10%\r50%\r100%\r\ndone", "100%\ndone"),
            ("ab\u{8}c\u{7}", "ac"),
            ("\u{1b}[2J\u{1b}[H\u{1b}(Bx\u{1b}", "x"),
        ] {
            assert_eq!(clean(raw), shown, "{raw:?}");
        }
    }

    #[test]
    fn wrapping_keeps_indent_and_every_character() {
        assert_eq!(wrap("  abcdefghijklmno", 12), ["  abcdefghij", "  klmno"]);
        assert_eq!(wrap("提醒用户", 5), ["提醒", "用户"]);
        assert_eq!(wrap("", 5), [""]);
        assert_eq!(wrap("宽", 1).concat(), "宽");
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration(16), "16ms");
        assert_eq!(duration(2_540), "2.5s");
        assert_eq!(duration(125_000), "2m 05s");
        assert_eq!(duration(3_720_000), "1h 02m");
        assert_eq!(duration(97_200_000), "1d 03h");

        assert_eq!(turn_duration(450), "0.5s");
        assert_eq!(turn_duration(12_340), "12.3s");
        assert_eq!(turn_duration(125_000), "2m 05s");
        assert_eq!(turn_duration(3_720_000), "1h 02m");
        assert_eq!(turn_duration(97_200_000), "1d 03h");
    }
}
