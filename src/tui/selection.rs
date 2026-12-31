//! Text selection in screen columns, aware of double-width characters.

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionTarget {
    Transcript,
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub target: SelectionTarget,
    /// Document-space coordinates inside the target viewport: `(display_col, visual_line_idx)`.
    pub anchor: (u16, usize),
    pub cursor: (u16, usize),
    pub dragging: bool,
}

/// How a rendered transcript row connects to the row immediately below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineBreak {
    /// Explicit newline or block boundary; copy preserves `'\n'`.
    #[default]
    Hard,
    /// Soft wrap where a whitespace separator was elided; copy joins with `' '`.
    SoftSpace,
    /// Soft wrap inside a token or after preserved whitespace/CJK; copy joins directly.
    SoftDirect,
}

/// Soft-wrap metadata for one rendered transcript visual row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RowWrap {
    pub break_after: LineBreak,
    /// Synthetic UI margin/hanging indent columns prepended on a soft continuation row.
    pub cont_indent: u16,
}

/// One wrapped visual row of the input editor, keeping raw characters so tabs
/// and soft-wrapped lines copy back as the exact original text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorRow {
    pub text: String,
    pub has_newline: bool,
}

impl TextSelection {
    pub fn normalized(&self) -> ((u16, usize), (u16, usize)) {
        let (ax, ay) = self.anchor;
        let (cx, cy) = self.cursor;
        if (ay, ax) <= (cy, cx) {
            ((ax, ay), (cx, cy))
        } else {
            ((cx, cy), (ax, ay))
        }
    }

    pub fn is_non_empty(&self) -> bool {
        self.anchor != self.cursor
    }
}

/// Slice a single rendered visual line by inclusive display-column range `[col_start..=col_end]`,
/// preserving full CJK double-width characters cleanly without splitting glyphs.
pub fn slice_by_display_cols(line: &str, col_start: u16, col_end: u16) -> String {
    line[column_bytes(line, col_start, col_end, false)].to_owned()
}

fn column_bytes(line: &str, start: u16, end: u16, editor: bool) -> Range<usize> {
    let mut first = None;
    let mut last = 0;
    let mut col = 0usize;
    let mut selected = false;
    for (at, ch) in line.char_indices() {
        let display = if editor && ch == '\t' { '⇥' } else { ch };
        let width = unicode_width::UnicodeWidthChar::width(display).unwrap_or(0);
        // A combining mark belongs to the preceding cell, including at the right edge.
        if width > 0 {
            if col > usize::from(end) {
                break;
            }
            col += width;
            selected = col > usize::from(start) && start <= end;
        }
        if selected {
            first.get_or_insert(at);
            last = at + ch.len_utf8();
        }
    }
    first.map_or(line.len()..line.len(), |first| first..last)
}

/// Extract 1:1 WYSIWYG text from document-space visual lines across any number of screens.
#[cfg(test)]
pub fn extract_transcript_selection(lines: &[String], sel: &TextSelection) -> String {
    extract_transcript_selection_with_wraps(lines, &[], sel)
}

/// Extract selected text from transcript visual lines, rejoining soft-wrapped rows
/// losslessly (so long paths, URLs, and prose copy without injected newlines) while
/// preserving explicit line breaks and visual alignment.
pub fn extract_transcript_selection_with_wraps(
    lines: &[String],
    wraps: &[RowWrap],
    sel: &TextSelection,
) -> String {
    if lines.is_empty() || !sel.is_non_empty() {
        return String::new();
    }
    let ((sx, sy), (ex, ey)) = sel.normalized();
    let last_idx = lines.len().saturating_sub(1);
    let y_start = sy.min(last_idx);
    let y_end = ey.min(last_idx);
    let mut logical_lines: Vec<String> = Vec::with_capacity(y_end - y_start + 1);
    let mut prev_break = LineBreak::Hard;

    for (y, line) in lines.iter().enumerate().take(y_end + 1).skip(y_start) {
        let cur_wrap = wraps.get(y).copied().unwrap_or_default();
        let is_soft_cont = y > y_start && prev_break != LineBreak::Hard;
        let x_start = if y == y_start {
            sx
        } else if is_soft_cont {
            cur_wrap.cont_indent
        } else {
            0
        };
        let x_end = if y == y_end { ex } else { u16::MAX };
        let raw = slice_by_display_cols(line, x_start, x_end);
        let part = if y < y_end && cur_wrap.break_after == LineBreak::SoftDirect {
            raw
        } else {
            raw.trim_end().to_string()
        };

        if is_soft_cont {
            if let Some(last) = logical_lines.last_mut() {
                if prev_break == LineBreak::SoftSpace
                    && !last.is_empty()
                    && !part.is_empty()
                    && !last.ends_with(' ')
                    && !part.starts_with(' ')
                {
                    last.push(' ');
                }
                last.push_str(&part);
            } else {
                logical_lines.push(part);
            }
        } else {
            logical_lines.push(part);
        }
        prev_break = cur_wrap.break_after;
    }

    // Preserve 1:1 visual alignment for multi-line selections:
    // - If line 1 started at column `sx > 0`, continuation lines started at col 0
    //   and carry the TUI left margin/hanging indent up to `sx`. Strip the shared
    //   leading spaces (capped at `sx`) so wrapped lists, paragraphs, and tables align
    //   identically to what is visible on screen.
    // - If line 1 started at column 0, strip any common outer margin shared by all lines.
    if logical_lines.len() > 1 {
        if sx > 0 {
            let min_cont_indent = logical_lines[1..]
                .iter()
                .filter(|l| !l.is_empty())
                .map(|l| l.bytes().take_while(|&b| b == b' ').count())
                .min()
                .unwrap_or(0);
            let strip_n = min_cont_indent.min(sx as usize);
            if strip_n > 0 {
                for l in &mut logical_lines[1..] {
                    if l.len() >= strip_n && l.as_bytes()[..strip_n].iter().all(|&b| b == b' ') {
                        l.drain(..strip_n);
                    }
                }
            }
        } else {
            let common = logical_lines
                .iter()
                .filter(|l| !l.is_empty())
                .map(|l| l.bytes().take_while(|&b| b == b' ').count())
                .min()
                .unwrap_or(0);
            if common > 0 {
                for l in &mut logical_lines {
                    if l.len() >= common {
                        l.drain(..common);
                    }
                }
            }
        }
    }

    logical_lines.join("\n").trim_end_matches('\n').to_string()
}

/// Byte range in the raw input corresponding to the selection. Soft wraps
/// add no bytes; hard breaks count as one newline each.
pub fn editor_selection_range(rows: &[EditorRow], sel: &TextSelection) -> Option<Range<usize>> {
    if rows.is_empty() || !sel.is_non_empty() {
        return None;
    }
    let ((sx, sy), (ex, ey)) = sel.normalized();
    let last_idx = rows.len() - 1;
    let y_start = sy.min(last_idx);
    let y_end = ey.min(last_idx);
    let row_bytes = |row: &EditorRow| row.text.len() + usize::from(row.has_newline);
    let start_offset: usize = rows[..y_start].iter().map(row_bytes).sum();
    let start_row = &rows[y_start].text;
    if y_start == y_end {
        let bytes = column_bytes(start_row, sx, ex, true);
        return Some(start_offset + bytes.start..start_offset + bytes.end);
    }
    let end_offset = start_offset + rows[y_start..y_end].iter().map(row_bytes).sum::<usize>();
    let start = start_offset + column_bytes(start_row, sx, u16::MAX, true).start;
    let end = end_offset + column_bytes(&rows[y_end].text, 0, ex, true).end;
    Some(start..end)
}

#[cfg(test)]
pub fn extract_editor_selection(rows: &[EditorRow], sel: &TextSelection) -> String {
    let Some(bytes) = editor_selection_range(rows, sel) else {
        return String::new();
    };
    let mut input = String::new();
    for row in rows {
        input.push_str(&row.text);
        if row.has_newline {
            input.push('\n');
        }
    }
    input[bytes].to_owned()
}
