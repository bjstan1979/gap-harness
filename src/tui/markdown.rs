use crate::tui::selection::{LineBreak, RowWrap};
use crate::tui::theme::ThemePalette;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Comfortable reading measure for prose (Codex-style, avoids 180-col walls of text).
const MAX_PROSE_WIDTH: usize = 94;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::mem::take;

type Spans = Vec<Span<'static>>;

struct Layout {
    width: usize,
    lines: Vec<(Line<'static>, RowWrap)>,
    indent: String,
    marker: String,
    spans: Spans,
    palette: ThemePalette,
}

impl Layout {
    fn flush(&mut self) {
        if self.spans.is_empty() && self.marker.is_empty() {
            return;
        }
        let first = format!("{}{}", self.indent, self.marker);
        self.indent.push_str(&" ".repeat(self.marker.width()));
        let first_is_item = !self.marker.is_empty();
        self.marker.clear();
        let link_fg = self.palette.info;
        let prefix = |s: String| vec![Span::styled(s, Style::default().fg(link_fg))];
        let start = self.lines.len();
        self.lines.extend(wrap_spans(
            take(&mut self.spans),
            prefix(first),
            prefix(self.indent.clone()),
            self.width.min(MAX_PROSE_WIDTH),
        ));
        if self.lines.len() > start + 1 && first_is_item {
            push_blank(&mut self.lines);
        }
    }

    fn gap(&mut self) {
        if self.marker.is_empty() {
            self.flush();
            push_blank(&mut self.lines);
        }
    }

    fn table(&mut self, rows: &[Vec<Spans>], align: &[Alignment]) {
        let mut widths = vec![0; align.len()];
        let measure = |cell: &Spans| cell.iter().map(Span::width).sum::<usize>();
        for row in rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(measure(cell));
            }
        }
        let total = widths.iter().sum::<usize>() + widths.len().saturating_sub(1) * 3;
        if total + self.indent.width() > self.width && rows.len() > 1 {
            // Pair each value with its header instead of splitting a row across the screen.
            for row in &rows[1..] {
                push_blank(&mut self.lines);
                for (label, value) in rows[0].iter().zip(row) {
                    self.spans.extend_from_slice(label);
                    self.spans.push(Span::raw("  "));
                    self.spans.extend_from_slice(value);
                    self.flush();
                }
            }
            return;
        }
        for (i, row) in rows.iter().enumerate() {
            let mut line = vec![Span::raw(self.indent.clone())];
            for ((cell, width), alignment) in row.iter().zip(&widths).zip(align) {
                if line.len() > 1 {
                    line.push(Span::styled(
                        " │ ",
                        Style::default().fg(self.palette.md_syntax),
                    ));
                }
                let space = width - measure(cell);
                let left = match alignment {
                    Alignment::Right => space,
                    Alignment::Center => space / 2,
                    _ => 0,
                };
                line.push(Span::raw(" ".repeat(left)));
                line.extend_from_slice(cell);
                line.push(Span::raw(" ".repeat(space - left)));
            }
            self.lines.push((Line::from(line), RowWrap::default()));
            if i == 0 {
                self.lines.push((
                    Line::from(Span::styled(
                        format!("{}{}", self.indent, "─".repeat(total)),
                        Style::default().fg(self.palette.md_syntax),
                    )),
                    RowWrap::default(),
                ));
            }
        }
    }
}

fn closed_fence(source: &str) -> bool {
    let mut lines = source.lines();
    let fence = lines.next().unwrap_or_default().trim_start();
    let len = fence
        .bytes()
        .take_while(|b| matches!(b, b'~' | b'`'))
        .count();
    len >= 3
        && lines
            .next_back()
            .is_some_and(|last| last.trim().starts_with(&fence[..len]))
}

// CommonMark treats punctuation against a neighboring letter as non-flanking.
// Only separate unmatched prose delimiters, leaving code, escapes and URLs untouched.
fn cjk_spacing(md: &str, options: Options) -> std::borrow::Cow<'_, str> {
    const OPEN: &str = "“‘（【《「『";
    const CLOSE: &str = "”’）】》」』，。！？：；、";
    if !md.match_indices("**").any(|(i, _)| {
        md[..i].ends_with(|c: char| CLOSE.contains(c))
            || md[i + 2..].starts_with(|c: char| OPEN.contains(c))
    }) {
        return md.into();
    }
    let mut result = String::new();
    let mut from = 0;
    for (event, r) in Parser::new_ext(md, options).into_offset_iter() {
        if !matches!(event, Event::Text(ref t) if t.as_ref() == "*")
            || !md[r.start..].starts_with("**")
            || md[..r.start].ends_with(['\\', '*'])
        {
            continue;
        }
        let end = r.start + 2;
        let before = md[..r.start].chars().next_back();
        let after = md[end..].chars().next();
        let pos = match (before, after) {
            (Some(a), Some(b)) if a.is_alphanumeric() && OPEN.contains(b) => r.start,
            (Some(a), Some(b)) if CLOSE.contains(a) && b.is_alphanumeric() => end,
            _ => continue,
        };
        result.push_str(&md[from..pos]);
        result.push(' ');
        from = pos;
    }
    if from == 0 {
        return md.into();
    }
    result.push_str(&md[from..]);
    result.into()
}

#[cfg(test)]
pub fn render_markdown(md: &str, max_width: usize, streaming: bool) -> Vec<Line<'static>> {
    use crate::tui::theme::ThemeId;
    render_markdown_with_palette(md, max_width, streaming, &ThemeId::default().palette())
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

pub fn render_markdown_with_palette(
    md: &str,
    max_width: usize,
    streaming: bool,
    t: &ThemePalette,
) -> Vec<(Line<'static>, RowWrap)> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM
        | Options::ENABLE_MATH
        | Options::ENABLE_DEFINITION_LIST
        | Options::ENABLE_HEADING_ATTRIBUTES;
    let spaced = cjk_spacing(md, options);
    let md = spaced.as_ref();
    let mut layout = Layout {
        width: max_width,
        lines: vec![],
        indent: "  ".into(),
        marker: String::new(),
        spans: vec![],
        palette: *t,
    };
    let mut style = Style::default().fg(t.text);
    let mut styles = vec![];
    let mut indents = vec![];
    let mut lists = vec![];
    let mut links = vec![];
    let mut rows: Vec<Vec<Spans>> = vec![];
    let mut align = vec![];
    let last_line = md.rfind('\n').map_or(0, |n| n + 1);
    let mut events = Parser::new_ext(md, options).into_offset_iter();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                layout.gap();
                layout.flush();
                let lang = match &kind {
                    CodeBlockKind::Fenced(s) => s.split_whitespace().next().unwrap_or(""),
                    _ => "",
                };
                if !lang.is_empty() {
                    layout.lines.push((
                        Line::from(vec![
                            Span::styled(
                                format!("{}── ", layout.indent),
                                Style::default().fg(t.border),
                            ),
                            Span::styled(lang.to_owned(), style.fg(t.muted)),
                        ]),
                        RowWrap::default(),
                    ));
                }
                let mut code = String::new();
                for (part, _) in events.by_ref() {
                    match part {
                        Event::Text(t) => code.push_str(&t),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                for line in code.lines() {
                    let mut line = render_code_line(&line.replace('\t', "    "), lang, t);
                    line.spans[0] = Span::raw(layout.indent.clone());
                    layout.lines.push((line, RowWrap::default()));
                }
                if streaming
                    && kind.is_fenced()
                    && range.end == md.len()
                    && !closed_fence(&md[range])
                {
                    layout
                        .lines
                        .push((Line::raw(format!("{}…", layout.indent)), RowWrap::default()));
                }
            }
            Event::Start(tag) => {
                styles.push(style);
                match tag {
                    Tag::Paragraph | Tag::HtmlBlock | Tag::DefinitionListTitle => layout.gap(),
                    Tag::Heading { level, .. } => {
                        layout.gap();
                        style = style
                            .fg(match level as usize {
                                1 => t.md_h1,
                                2 => t.md_h2,
                                3 => t.md_h3,
                                _ => t.text_bright,
                            })
                            .add_modifier(Modifier::BOLD);
                    }
                    Tag::BlockQuote(kind) => {
                        layout.gap();
                        layout.flush();
                        indents.push(layout.indent.len());
                        layout.indent.push_str("▏ ");
                        style = style.fg(t.muted).add_modifier(Modifier::ITALIC);
                        if let Some(kind) = kind {
                            layout.spans.push(Span::styled(
                                format!("{kind:?}"),
                                Style::default().fg(t.md_h3).add_modifier(Modifier::BOLD),
                            ));
                            layout.flush();
                        }
                    }
                    Tag::List(start) => {
                        if lists.is_empty() {
                            layout.gap();
                        }
                        layout.flush();
                        lists.push(start);
                    }
                    Tag::Item => {
                        layout.flush();
                        indents.push(layout.indent.len());
                        layout.marker = if let Some(Some(n)) = lists.last_mut() {
                            let marker = format!("{n}. ");
                            *n += 1;
                            marker
                        } else {
                            "• ".into()
                        };
                    }
                    Tag::DefinitionListDefinition => {
                        indents.push(layout.indent.len());
                        layout.marker = "– ".into();
                    }
                    Tag::FootnoteDefinition(label) => {
                        layout.gap();
                        indents.push(layout.indent.len());
                        layout.marker = format!("⁕{label} ");
                    }
                    Tag::Table(cols) => {
                        layout.gap();
                        layout.flush();
                        align = cols;
                        rows.clear();
                    }
                    Tag::TableHead | Tag::TableRow => {
                        if rows.is_empty() {
                            style = style.fg(t.text_bright).add_modifier(Modifier::BOLD);
                        }
                        rows.push(vec![]);
                    }
                    Tag::Strong => style = style.add_modifier(Modifier::BOLD),
                    Tag::Emphasis => style = style.add_modifier(Modifier::ITALIC),
                    Tag::Strikethrough => style = style.add_modifier(Modifier::CROSSED_OUT),
                    Tag::Image { dest_url, .. } | Tag::Link { dest_url, .. } => {
                        links.push((dest_url, layout.spans.len()));
                        style = style.fg(t.info).add_modifier(Modifier::UNDERLINED);
                    }
                    _ => {}
                }
            }
            Event::End(tag) => {
                style = styles.pop().unwrap();
                match tag {
                    TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::HtmlBlock
                    | TagEnd::DefinitionListTitle => layout.flush(),
                    TagEnd::DefinitionListDefinition
                    | TagEnd::Item
                    | TagEnd::BlockQuote(_)
                    | TagEnd::FootnoteDefinition => {
                        layout.flush();
                        layout.indent.truncate(indents.pop().unwrap());
                    }
                    TagEnd::List(_) => {
                        lists.pop();
                    }
                    TagEnd::TableCell => rows.last_mut().unwrap().push(take(&mut layout.spans)),
                    TagEnd::Table => {
                        layout.table(&rows, &align);
                        align.clear();
                    }
                    TagEnd::Link | TagEnd::Image => {
                        let (url, start) = links.pop().unwrap();
                        let label = layout
                            .spans
                            .get(start..)
                            .unwrap_or_default()
                            .iter()
                            .map(|s| s.content.as_ref())
                            .collect::<String>();
                        if !url.is_empty()
                            && label != url.as_ref()
                            && url.strip_prefix("mailto:") != Some(&label)
                        {
                            layout.spans.push(Span::styled(
                                if label.is_empty() {
                                    url.to_string()
                                } else {
                                    format!(" ⟨{url}⟩")
                                },
                                style.fg(t.muted),
                            ));
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(t) => {
                if streaming
                    && range.start >= last_line
                    && matches!(t.as_ref(), "*" | "**" | "~~" | "`" | "__" | "[")
                    && !md[..range.start].ends_with('\\')
                {
                    continue;
                }
                layout.spans.push(Span::styled(t.into_string(), style));
            }
            Event::Code(code_txt) => layout
                .spans
                .push(Span::styled(code_txt.into_string(), style.fg(t.md_code_fg))),
            Event::InlineMath(math_txt) => layout
                .spans
                .push(Span::styled(math_txt.into_string(), style.fg(t.md_math))),
            Event::DisplayMath(math_txt) => {
                layout.flush();
                for line in math_txt.trim().lines() {
                    layout
                        .spans
                        .push(Span::styled(line.to_owned(), style.fg(t.md_math)));
                    layout.flush();
                }
            }
            Event::FootnoteReference(label) => layout
                .spans
                .push(Span::styled(format!("⁕{label}"), style.fg(t.info))),
            Event::TaskListMarker(done) => {
                layout.marker = if done { "☑ ".into() } else { "☐ ".into() }
            }
            Event::SoftBreak | Event::HardBreak => layout.flush(),
            Event::Rule => {
                layout.gap();
                layout.spans.push(Span::styled(
                    "─".repeat(max_width.min(60).saturating_sub(layout.indent.width())),
                    style.fg(t.md_syntax),
                ));
                layout.flush();
            }
            Event::InlineHtml(t) | Event::Html(t) => {
                let is_break = matches!(
                    t.trim().to_ascii_lowercase().as_str(),
                    "<br>" | "<br/>" | "<br />"
                );
                if is_break && align.is_empty() {
                    layout.flush();
                } else if is_break {
                    layout.spans.push(Span::raw(" "));
                } else if !t.starts_with("<!--") {
                    static TAGS: std::sync::LazyLock<regex::Regex> =
                        std::sync::LazyLock::new(|| {
                            regex::Regex::new(
                                r#"(?i)</?[a-z][\w-]*(?:\s+(?:"[^"]*"|'[^']*'|[^'">])*)?\s*/?>"#,
                            )
                            .unwrap()
                        });
                    let visible = TAGS.replace_all(&t, |caps: &regex::Captures| {
                        if caps[0].to_ascii_lowercase().starts_with("<br") {
                            " "
                        } else {
                            ""
                        }
                    });
                    if !visible.trim().is_empty() {
                        layout
                            .spans
                            .push(Span::styled(visible.trim_end().to_string(), style));
                    }
                    if t.ends_with('\n') {
                        layout.flush();
                    }
                }
            }
        }
    }
    layout.flush();
    layout.lines
}
/// Wraps plain text with a fixed prefix on every line (used for User messages & system blocks).
pub fn wrap_plain_lines(
    text: &str,
    prefix: Span<'static>,
    text_style: Style,
    max_width: usize,
) -> Vec<(Line<'static>, RowWrap)> {
    wrap_plain_lines_with(text, prefix, max_width, |line| {
        vec![Span::styled(line.to_string(), text_style)]
    })
}

/// Wraps plain text with a fixed prefix and custom per-line span styler.
pub fn wrap_plain_lines_with(
    text: &str,
    prefix: Span<'static>,
    max_width: usize,
    mut style_line: impl FnMut(&str) -> Vec<Span<'static>>,
) -> Vec<(Line<'static>, RowWrap)> {
    let prose_w = max_width.clamp(24, MAX_PROSE_WIDTH);
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            out.push((Line::from(prefix.clone()), RowWrap::default()));
        } else {
            let spans = style_line(line);
            out.extend(wrap_spans(
                spans,
                vec![prefix.clone()],
                vec![prefix.clone()],
                prose_w,
            ));
        }
    }
    out
}

fn push_blank(out: &mut Vec<(Line<'static>, RowWrap)>) {
    if !out.is_empty() && out.last().map(|(l, _)| l.width() > 0).unwrap_or(false) {
        out.push((Line::raw(""), RowWrap::default()));
    }
}

/// Unicode-width-aware word & CJK span wrapper preserving hanging indents.
fn wrap_spans(
    spans: Vec<Span<'static>>,
    first_prefix: Vec<Span<'static>>,
    cont_prefix: Vec<Span<'static>>,
    max_col: usize,
) -> Vec<(Line<'static>, RowWrap)> {
    // Flatten spans into atomic wrappable chunks: ASCII words, spaces, or individual wide/CJK chars.
    #[derive(Clone)]
    struct Piece {
        text: String,
        style: Style,
        width: usize,
        is_space: bool,
    }

    let mut pieces: Vec<Piece> = Vec::new();
    for sp in spans {
        let style = sp.style;
        let s = sp.content.as_ref();
        let mut word = String::new();
        let mut word_w = 0usize;

        let flush_word = |word: &mut String, word_w: &mut usize, pieces: &mut Vec<Piece>| {
            if !word.is_empty() {
                pieces.push(Piece {
                    text: std::mem::take(word),
                    style,
                    width: *word_w,
                    is_space: false,
                });
                *word_w = 0;
            }
        };

        for ch in s.chars() {
            let cw = ch.width().unwrap_or(0);
            if ch == ' ' || ch == '\t' {
                flush_word(&mut word, &mut word_w, &mut pieces);
                pieces.push(Piece {
                    text: " ".into(),
                    style,
                    width: 1,
                    is_space: true,
                });
            } else if cw >= 2 {
                // CJK / fullwidth characters can wrap between characters cleanly
                flush_word(&mut word, &mut word_w, &mut pieces);
                pieces.push(Piece {
                    text: ch.to_string(),
                    style,
                    width: cw,
                    is_space: false,
                });
            } else {
                word.push(ch);
                word_w += cw;
            }
        }
        flush_word(&mut word, &mut word_w, &mut pieces);
    }

    let prefix_w = |p: &[Span<'static>]| -> usize { p.iter().map(|s| s.content.width()).sum() };
    let first_pw = prefix_w(&first_prefix);
    let cont_pw = prefix_w(&cont_prefix);
    let cont_indent = u16::try_from(cont_pw).unwrap_or(u16::MAX);

    let mut lines: Vec<(Line<'static>, RowWrap)> = Vec::new();
    let mut cur: Vec<Span<'static>> = first_prefix;
    let mut cur_w = first_pw;
    let mut cur_cont_indent: u16 = 0;
    let mut has_content = false;

    let available = max_col.saturating_sub(first_pw.max(cont_pw)).max(1);
    for piece in pieces {
        if piece.width > available && piece.text.is_ascii() {
            for chunk in piece.text.as_bytes().chunks(available) {
                if has_content && cur_w + chunk.len() > max_col {
                    lines.push((
                        Line::from(cur),
                        RowWrap {
                            break_after: LineBreak::SoftDirect,
                            cont_indent: cur_cont_indent,
                        },
                    ));
                    cur = cont_prefix.clone();
                    cur_w = cont_pw;
                    cur_cont_indent = cont_indent;
                }
                cur.push(Span::styled(
                    String::from_utf8(chunk.to_vec()).unwrap(),
                    piece.style,
                ));
                cur_w += chunk.len();
                has_content = true;
            }
            continue;
        }
        if !has_content && piece.is_space {
            // Skip leading whitespace at the start of a wrapped continuation line
            if !lines.is_empty() {
                if let Some((_, wrap)) = lines.last_mut()
                    && wrap.break_after == LineBreak::SoftDirect
                {
                    wrap.break_after = LineBreak::SoftSpace;
                }
                continue;
            }
        }

        if has_content && cur_w + piece.width > max_col {
            let break_after = if piece.is_space {
                LineBreak::SoftSpace
            } else {
                LineBreak::SoftDirect
            };
            lines.push((
                Line::from(cur),
                RowWrap {
                    break_after,
                    cont_indent: cur_cont_indent,
                },
            ));
            cur = cont_prefix.clone();
            cur_w = cont_pw;
            cur_cont_indent = cont_indent;
            has_content = false;
            if piece.is_space {
                continue;
            }
        }

        // Merge adjacent spans with identical styles to keep Ratatui buffer light
        if let Some(last) = cur.last_mut() {
            if last.style == piece.style {
                last.content.to_mut().push_str(&piece.text);
            } else {
                cur.push(Span::styled(piece.text, piece.style));
            }
        } else {
            cur.push(Span::styled(piece.text, piece.style));
        }
        cur_w += piece.width;
        if !piece.is_space {
            has_content = true;
        }
    }

    if has_content || lines.is_empty() {
        lines.push((
            Line::from(cur),
            RowWrap {
                break_after: LineBreak::Hard,
                cont_indent: cur_cont_indent,
            },
        ));
    } else if let Some((_, wrap)) = lines.last_mut() {
        wrap.break_after = LineBreak::Hard;
    }
    lines
}

fn render_code_line(line: &str, lang: &str, t: &ThemePalette) -> Line<'static> {
    let gutter = Span::raw("  ");
    let lang_l = lang.to_ascii_lowercase();

    if lang_l == "diff" || lang_l == "patch" {
        let style = if line.starts_with("+++") || line.starts_with("---") {
            Style::default().fg(t.warning).add_modifier(Modifier::BOLD)
        } else if line.starts_with("@@") {
            Style::default().fg(t.accent)
        } else if line.starts_with('+') {
            Style::default().fg(t.success)
        } else if line.starts_with('-') {
            Style::default().fg(t.error)
        } else {
            Style::default().fg(t.text)
        };
        return Line::from(vec![gutter, Span::styled(line.to_string(), style)]);
    }

    let trimmed = line.trim_start();
    let is_comment = trimmed.starts_with("//")
        || (matches!(lang_l.as_str(), "sql" | "lua" | "hs" | "haskell")
            && trimmed.starts_with("--"))
        || ((matches!(
            lang_l.as_str(),
            "py" | "python" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml"
        ) || lang_l.is_empty())
            && trimmed.starts_with('#'));
    if is_comment {
        return Line::from(vec![
            gutter,
            Span::styled(
                line.to_string(),
                Style::default().fg(t.muted).add_modifier(Modifier::ITALIC),
            ),
        ]);
    }

    let mut spans = vec![gutter];
    let bytes = line.as_bytes();
    let mut pos = 0usize;
    let mut buf = String::new();

    let flush_buf = |buf: &mut String, spans: &mut Vec<Span<'static>>| {
        if !buf.is_empty() {
            spans.push(Span::styled(
                std::mem::take(buf),
                Style::default().fg(t.text),
            ));
        }
    };

    while pos < bytes.len() {
        let ch = line[pos..].chars().next().unwrap();
        if ch == '"' {
            flush_buf(&mut buf, &mut spans);
            let start = pos;
            pos += ch.len_utf8();
            let mut esc = false;
            while pos < bytes.len() {
                let c2 = line[pos..].chars().next().unwrap();
                pos += c2.len_utf8();
                if esc {
                    esc = false;
                } else if c2 == '\\' {
                    esc = true;
                } else if c2 == '"' {
                    break;
                }
            }
            spans.push(Span::styled(
                line[start..pos].to_string(),
                Style::default().fg(t.code_string),
            ));
            continue;
        }
        if ch == '\'' {
            if let Some(end) = single_quote_end(line, pos, &lang_l) {
                flush_buf(&mut buf, &mut spans);
                spans.push(Span::styled(
                    line[pos..end].to_string(),
                    Style::default().fg(t.code_string),
                ));
                pos = end;
                continue;
            }
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = pos;
            while pos < bytes.len() {
                let c2 = line[pos..].chars().next().unwrap();
                if c2.is_ascii_alphanumeric() || c2 == '_' {
                    pos += c2.len_utf8();
                } else {
                    break;
                }
            }
            let word = &line[start..pos];
            if is_code_keyword(word) {
                flush_buf(&mut buf, &mut spans);
                spans.push(Span::styled(
                    word.to_string(),
                    Style::default().fg(t.code_keyword),
                ));
            } else if is_type_keyword(word) {
                flush_buf(&mut buf, &mut spans);
                spans.push(Span::styled(
                    word.to_string(),
                    Style::default().fg(t.code_type),
                ));
            } else {
                buf.push_str(word);
            }
            continue;
        }
        buf.push(ch);
        pos += ch.len_utf8();
    }
    flush_buf(&mut buf, &mut spans);
    Line::from(spans)
}

/// Find the end byte offset of a closed single-quoted literal on this line.
/// Avoids treating Rust lifetimes (`'a`) or unmatched apostrophes as strings.
fn single_quote_end(line: &str, start: usize, lang_l: &str) -> Option<usize> {
    let rest = &line[start + 1..];
    if matches!(lang_l, "rs" | "rust") {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        if first == '\'' {
            return None;
        }
        if first == '\\' {
            for (idx, c) in chars {
                if c == '\'' {
                    return Some(start + 1 + idx + 1);
                }
            }
            return None;
        }
        return match chars.next() {
            Some((idx, '\'')) => Some(start + 1 + idx + 1),
            _ => None,
        };
    }
    let mut esc = false;
    for (idx, c) in rest.char_indices() {
        if esc {
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '\'' {
            return Some(start + 1 + idx + 1);
        }
    }
    None
}

fn is_code_keyword(w: &str) -> bool {
    matches!(
        w,
        "fn" | "pub"
            | "let"
            | "mut"
            | "const"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "use"
            | "mod"
            | "def"
            | "class"
            | "import"
            | "from"
            | "try"
            | "except"
            | "with"
            | "function"
            | "export"
            | "interface"
            | "type"
            | "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "null"
    )
}

fn is_type_keyword(w: &str) -> bool {
    matches!(
        w,
        "String"
            | "Vec"
            | "Option"
            | "Result"
            | "Self"
            | "usize"
            | "u64"
            | "i64"
            | "bool"
            | "str"
            | "dict"
            | "list"
            | "int"
            | "float"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, widgets::Paragraph};

    fn screen(source: &str, width: u16, streaming: bool) -> String {
        let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
        let lines = render_markdown(source, width.into(), streaming);
        term.draw(|f| f.render_widget(Paragraph::new(lines), f.area()))
            .unwrap();
        let buffer = term.backend().buffer();
        buffer
            .content
            .chunks(width.into())
            .map(|row| {
                let mut skip = 0;
                row.iter()
                    .filter_map(|c| {
                        if skip > 0 {
                            skip -= 1;
                            return None;
                        }
                        skip = c.symbol().width().saturating_sub(1);
                        Some(c.symbol())
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    #[test]
    fn formatted_screen() {
        let text = screen(
            "# 概览\n\n- [x] **完成** 与 [文档][ref]\n- ~~过期~~ 和 `a_b`\n\n> [!WARNING]\n> 注意 <b>内容</b><br>下一行\n\n[ref]: https://example.org\n\n公式 $E=mc^2$ 与脚注[^1]\n\n[^1]: 来源",
            80,
            false,
        );
        for token in [
            "概览",
            "☑ 完成",
            "文档",
            "https://example.org",
            "过期",
            "a_b",
            "Warning",
            "注意 内容",
            "下一行",
            "E=mc^2",
            "来源",
        ] {
            assert!(text.contains(token), "{token}");
        }
        for token in ["#", "*", "[", "]", "~~", "`", "<b>", "<br>", "$"] {
            assert!(!text.contains(token), "{token}");
        }
    }
    #[test]
    fn nested_styles() {
        let lines = render_markdown("**bold *both*** normal", 80, false);
        let spans = &lines[0].spans;
        assert!(spans.iter().any(|s| {
            s.content == "both"
                && s.style
                    .add_modifier
                    .contains(Modifier::ITALIC | Modifier::BOLD)
        }));
        assert!(spans.last().unwrap().style.add_modifier.is_empty());
    }
    #[test]
    fn tables() {
        let md = "指标 | 数值\n:---|---:\n**延迟** | 12ms\n吞吐量 | 5000/s";
        for width in [16, 60] {
            let text = screen(md, width, false);
            for value in ["指标", "数值", "延迟", "12ms", "吞吐量", "5000/s"] {
                assert!(text.contains(value));
            }
            assert!(!text.contains(['*', '|']));
        }
    }
    #[test]
    fn literals_and_streams() {
        let text = screen(
            "~~~rust\n  **literal** <b>\n~~~\n\n\\*literal\\*",
            60,
            false,
        );
        assert!(text.contains("    **literal** <b>"));
        assert!(text.contains("*literal*"));
        assert!(!text.contains("~~~"));
        assert!(screen("```python\ndef hello():", 40, true).contains('…'));
        assert!(!screen("正在 **生成", 40, true).contains('*'));
        assert!(!screen("```rs\nhello\n```", 40, true).contains('…'));
    }

    #[test]
    fn html_and_math() {
        let text = screen("<div>左<br>右</div>\n\n$$\nx^2 + y^2\n$$", 60, false);
        assert!(text.contains("左 右"));
        assert!(text.contains("x^2 + y^2"));
        assert!(!text.contains(['<', '$']));
    }
    #[test]
    fn cjk_punctuation() {
        let text = screen("这是**“重点”**内容和**注意：**这里", 60, false);
        assert!(!text.contains('*'), "{text}");
        let code = "这是**“原文”**内容";
        assert!(screen(&format!("`{code}`"), 60, false).contains(code));
    }
    #[test]
    fn wraps_long_list_items_with_hanging_indent_and_breathing_room() {
        let md = "1. **以色列新总理首次访美**：这是一段很长的中文新闻描述，用于验证在宽终端下也会按舒适阅读宽度自动折行并保持悬挂缩进对齐。\n2. 第二条新闻。";
        let lines = render_markdown(md, 180, false);
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        // Line 1 starts with "  1. " and continuation line must be indented by 5 spaces ("     ")
        assert!(rendered[0].starts_with("  1. "));
        assert!(rendered[1].starts_with("     "));
        // Blank breathing line after multi-line list item before item 2
        assert!(rendered.iter().any(|l| l.is_empty()));
        assert!(rendered.iter().any(|l| l.starts_with("  2. ")));
    }

    #[test]
    fn rust_lifetimes_and_cli_flags_are_not_miscolored() {
        let t = crate::tui::theme::ThemeId::TokyoNight.palette();
        let line = render_code_line("fn draw<'a>(v: &'a str) -> Option<usize>", "rust", &t);
        assert!(
            !line.spans.iter().any(|s| s.style.fg == Some(t.code_string)),
            "lifetime must not trigger string color: {:?}",
            line.spans
        );
        assert!(
            line.spans
                .iter()
                .any(|s| s.content == "str" && s.style.fg == Some(t.code_type)),
            "type after lifetime must still highlight: {:?}",
            line.spans
        );
        let flag = render_code_line("--release", "bash", &t);
        assert_ne!(flag.spans[1].style.fg, Some(t.muted));
    }
}
