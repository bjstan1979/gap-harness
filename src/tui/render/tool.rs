//! How a tool call looks: what it does in one line, then as much of the result
//! as helps to follow along. Everything is available in the expanded view.
use super::*;
use crate::agent::tool::Tool;
use crate::tui::text::{clean, duration, one_line};
use serde_json::Value;

/// Rows of output shown before expanding (completed non-error tools stay single-line).
const ERROR_HEAD: usize = 1;
const ERROR_TAIL: usize = 2;
const LIVE_ROWS: usize = 1;
/// Even expanded, one result must not dominate the transcript.
const EXPANDED_ROWS: usize = 400;

pub(super) struct ToolView<'a> {
    pub name: &'a str,
    pub args: &'a Value,
    pub output: &'a str,
    pub done: bool,
    pub is_error: bool,
    pub elapsed_ms: Option<u64>,
}

pub(super) fn draw(
    view: &ToolView,
    expanded: bool,
    spinner: &'static str,
    width: usize,
    t: &ThemePalette,
) -> Vec<Line<'static>> {
    let err_color = soft_error_color(t);
    let exit_code = shell_exit_code(view);
    let non_zero_exit = exit_code.is_some();
    let (icon, icon_color) = match (view.done, view.is_error, non_zero_exit) {
        (false, _, _) => (spinner, t.warning),
        (true, true, _) => ("✗", err_color),
        (true, false, true) => ("▲", t.warning),
        (true, false, false) => ("✓", t.success),
    };
    let read_only = crate::agent::tool::is_harmless(view.name);
    let name_color = if view.is_error {
        err_color
    } else if non_zero_exit {
        t.warning
    } else if read_only {
        t.text_secondary
    } else {
        t.accent
    };
    let head_style = |color| {
        if view.is_error || non_zero_exit || read_only {
            Style::default().fg(color)
        } else {
            Style::default().fg(color).add_modifier(Modifier::BOLD)
        }
    };
    let body = body(view, expanded);
    let body = body.trim_matches('\n');
    let rows: Vec<&str> = if body.is_empty() {
        Vec::new()
    } else {
        body.lines().collect()
    };
    let collapsed_done = !expanded && view.done && !view.is_error && !non_zero_exit;
    let exit_badge = exit_code
        .map(|code| format!("  exit {code}"))
        .unwrap_or_default();
    let meta = if collapsed_done && !rows.is_empty() {
        let n = rows.len();
        if n == 1 {
            "  (1 line)".to_owned()
        } else {
            format!("  ({n} lines)")
        }
    } else {
        String::new()
    };
    let time = view
        .elapsed_ms
        .map(|ms| format!("  {}", duration(ms)))
        .unwrap_or_default();
    let head = format!("{} {}", tool_icon(view.name), view.name);
    let room = width
        .saturating_sub(4 + head.width() + 2 + exit_badge.width() + meta.width() + time.width());
    // Mutating calls carry a left bar so a fast-scrolling run of reads never
    // hides the moment something on disk actually changed.
    // Running calls only: finished history stays marker-free so copied
    // transcripts keep their common left margin.
    let lead = if read_only || view.done {
        Span::raw("  ")
    } else {
        Span::styled("▎ ", Style::default().fg(name_color))
    };
    let mut head_spans = vec![
        lead,
        Span::styled(format!("{icon} "), head_style(icon_color)),
        Span::styled(head, head_style(name_color)),
        Span::raw("  "),
    ];
    head_spans.extend(summary_spans(view, room, t));
    if !exit_badge.is_empty() {
        head_spans.push(Span::styled(exit_badge, Style::default().fg(t.warning)));
    }
    head_spans.push(Span::styled(meta, Style::default().fg(t.muted)));
    head_spans.push(Span::styled(time, Style::default().fg(t.muted)));
    let mut out = vec![Line::from(head_spans)];

    let command = view.args["command"].as_str().unwrap_or_default();
    if expanded && command.trim().contains('\n') {
        for line in clean(command.trim()).lines() {
            out.push(row(line, Style::default().fg(t.text)));
        }
    }
    if rows.is_empty() || collapsed_done {
        return out;
    }
    let body_err_color = muted_error_color(t);
    let is_diff = view.name == "edit" && !view.is_error || view.name == "write" && !view.is_error;
    let style = |line: &str| {
        let color = if view.is_error {
            body_err_color
        } else if non_zero_exit && line.starts_with("Command exited with code ") {
            t.warning
        } else if is_diff && line.starts_with('+') {
            t.success
        } else if is_diff && line.starts_with('-') {
            err_color
        } else if is_diff && line.starts_with("@@") {
            t.accent
        } else if is_diff {
            t.text_secondary
        } else {
            t.muted
        };
        Style::default().fg(color)
    };
    let (head_n, tail_n) = if expanded {
        (EXPANDED_ROWS, EXPANDED_ROWS / 4)
    } else if !view.done {
        (0, LIVE_ROWS)
    } else {
        (ERROR_HEAD, ERROR_TAIL)
    };
    let push = |out: &mut Vec<Line<'static>>, line: &str| {
        if expanded {
            out.push(row(line, style(line)));
        } else {
            out.push(row(&clip_text(line, width.saturating_sub(6)), style(line)));
        }
    };
    // Hiding a single row would take a row to say so.
    if rows.len() <= head_n + tail_n + 1 {
        rows.iter().for_each(|line| push(&mut out, line));
        return out;
    }
    rows[..head_n].iter().for_each(|line| push(&mut out, line));
    let hidden = rows.len() - head_n - tail_n;
    let note = if expanded { " (not shown)" } else { "" };
    out.push(row(
        &format!("… +{hidden} lines{note}"),
        Style::default().fg(t.muted).add_modifier(Modifier::ITALIC),
    ));
    rows[rows.len() - tail_n..]
        .iter()
        .for_each(|line| push(&mut out, line));
    out
}

/// Detect non-zero shell exit codes returned with `is_error = false`.
fn shell_exit_code(view: &ToolView) -> Option<i32> {
    if !view.done || view.is_error || !matches!(view.name, "bash" | "shell") {
        return None;
    }
    let first = view.output.lines().next()?.trim();
    let code = first
        .strip_prefix("Command exited with code ")?
        .parse::<i32>()
        .ok()?;
    (code != 0).then_some(code)
}

fn row(text: &str, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::raw("    "),
        Span::styled(text.to_owned(), style),
    ])
}

/// Light, low-glare red for tool error headers (avoids harsh ANSI dark red).
fn soft_error_color(t: &ThemePalette) -> ratatui::style::Color {
    match t.error {
        ratatui::style::Color::Red => ratatui::style::Color::Rgb(230, 150, 156),
        other => other,
    }
}

/// Slightly softer tint for multi-line tool error output bodies.
fn muted_error_color(t: &ThemePalette) -> ratatui::style::Color {
    match (soft_error_color(t), t.text_secondary) {
        (ratatui::style::Color::Rgb(r, g, b), ratatui::style::Color::Rgb(sr, sg, sb)) => {
            let mix = |a: u8, b: u8| ((a as u16 * 7 + b as u16 * 3) / 10) as u8;
            ratatui::style::Color::Rgb(mix(r, sr), mix(g, sg), mix(b, sb))
        }
        (c, _) => c,
    }
}

fn tool_icon(name: &str) -> &'static str {
    match Tool::parse(name) {
        Some(tool) => tool.traits().icon,
        None => match name {
            "shell" => "!", // `!command` typed by the user.
            _ => "⚙",
        },
    }
}

fn edit_label(args: &Value) -> String {
    let mut label = if let Some(patch) = args["patch"].as_str() {
        let paths = crate::agent::edit::patch::extract_paths(patch);
        match paths.as_slice() {
            [] => "patch".to_owned(),
            [single] => one_line(single),
            many => format!("{} files", many.len()),
        }
    } else if let Some(files) = args["files"].as_array() {
        format!("{} files", files.len())
    } else {
        one_line(args["path"].as_str().unwrap_or_default())
    };
    if let Some(command) = args["verify"].as_str() {
        label.push_str(&format!(" → {}", one_line(command)));
    }
    label
}

fn edit_diff(view: &ToolView) -> (usize, usize) {
    let diff =
        crate::gap::evidence::split_verification(view.output).map_or(view.output, |(_, diff)| diff);
    let additions = |entry: &Value| entry["content"].as_str().map_or(0, |c| c.lines().count());
    let created = if let Some(patch) = view.args["patch"].as_str() {
        crate::agent::edit::patch::parse_patch(patch).map_or(0, |parsed| {
            parsed
                .hunks
                .iter()
                .map(|h| match h {
                    crate::agent::edit::patch::PatchHunk::Add { content, .. } => {
                        content.lines().count()
                    }
                    _ => 0,
                })
                .sum()
        })
    } else {
        view.args["files"].as_array().map_or_else(
            || additions(view.args),
            |files| files.iter().map(additions).sum(),
        )
    };
    (
        created + diff.lines().filter(|l| l.starts_with('+')).count(),
        diff.lines().filter(|l| l.starts_with('-')).count(),
    )
}

/// Semantic summary spans: file paths highlight basename over directory, diff counts
/// use green/red, and long paths elide from the left so the filename stays readable.
fn summary_spans(view: &ToolView, room: usize, t: &ThemePalette) -> Vec<Span<'static>> {
    if room == 0 {
        return Vec::new();
    }
    let args = view.args;
    let text = |key: &str| args[key].as_str().map(one_line).unwrap_or_default();
    let dir_style = muted_dir_style(t);
    let file_style = Style::default().fg(t.text_bright);
    let secondary = Style::default().fg(t.text_secondary);

    match view.name {
        "read" => {
            let path = text("path");
            let mode = text("mode");
            let suffix = if mode == "outline" {
                " (outline)".to_owned()
            } else {
                match (args["offset"].as_u64(), args["limit"].as_u64()) {
                    (None, None) => String::new(),
                    (from, None) => format!(" from line {}", from.unwrap_or(1)),
                    (from, Some(n)) => {
                        let from = from.unwrap_or(1).max(1);
                        format!(" lines {from}-{}", from + n.max(1) - 1)
                    }
                }
            };
            let suffix_w = suffix.width();
            if suffix_w >= room {
                return styled_path_spans(&path, room, dir_style, file_style);
            }
            let mut spans = styled_path_spans(&path, room - suffix_w, dir_style, file_style);
            if !suffix.is_empty() {
                spans.push(Span::styled(suffix, dir_style));
            }
            spans
        }
        "write" => {
            let path = text("path");
            let lines = args["content"].as_str().map_or(0, |c| c.lines().count());
            let suffix = format!(" ({lines} lines)");
            let suffix_w = suffix.width();
            if suffix_w >= room {
                return styled_path_spans(&path, room, dir_style, file_style);
            }
            let mut spans = styled_path_spans(&path, room - suffix_w, dir_style, file_style);
            spans.push(Span::styled(suffix, dir_style));
            spans
        }
        "edit" => {
            let path = edit_label(args);
            if view.done && !view.is_error {
                let (added, removed) = edit_diff(view);
                let plus = format!("+{added}");
                let minus = format!("-{removed}");
                let suffix_w = 2 + plus.width() + 1 + minus.width() + 1;
                if suffix_w >= room {
                    return styled_path_spans(&path, room, dir_style, file_style);
                }
                let mut spans = styled_path_spans(&path, room - suffix_w, dir_style, file_style);
                spans.push(Span::styled(" (", dir_style));
                spans.push(Span::styled(plus, Style::default().fg(t.success)));
                spans.push(Span::raw(" "));
                spans.push(Span::styled(
                    minus,
                    Style::default().fg(soft_error_color(t)),
                ));
                spans.push(Span::styled(")", dir_style));
                spans
            } else {
                styled_path_spans(&path, room, dir_style, file_style)
            }
        }
        "glob" | "grep" => {
            let pat = text("pattern");
            let path = text("path");
            if path.is_empty() {
                return vec![Span::styled(clip_text(&pat, room), secondary)];
            }
            let pat_shown = clip_text(&pat, room.saturating_sub(6).max(1));
            let used = pat_shown.width() + 4; // " in "
            if used >= room {
                return vec![Span::styled(
                    clip_text(&format!("{pat} in {path}"), room),
                    secondary,
                )];
            }
            let mut spans = vec![
                Span::styled(pat_shown, secondary),
                Span::styled(" in ", dir_style),
            ];
            spans.extend(styled_path_spans(&path, room - used, dir_style, file_style));
            spans
        }
        "undo" => {
            let action = if text("action").is_empty() {
                "undo".to_owned()
            } else {
                text("action")
            };
            let path = text("path");
            if path.is_empty() {
                return vec![Span::styled(clip_text(&action, room), secondary)];
            }
            let prefix = format!("{action} ");
            if prefix.width() >= room {
                return vec![Span::styled(clip_text(&prefix, room), secondary)];
            }
            let mut spans = vec![Span::styled(prefix.clone(), secondary)];
            spans.extend(styled_path_spans(
                &path,
                room - prefix.width(),
                dir_style,
                file_style,
            ));
            spans
        }
        _ => vec![Span::styled(clip_text(&summary(view), room), secondary)],
    }
}

/// The part of the arguments a person would mention.
fn summary(view: &ToolView) -> String {
    let args = view.args;
    let text = |key: &str| args[key].as_str().map(one_line).unwrap_or_default();
    match view.name {
        "bash" | "shell" => {
            let command = args["command"].as_str().unwrap_or_default().trim();
            let first = one_line(command.lines().next().unwrap_or_default());
            let more = command.lines().count().saturating_sub(1);
            let mut out = first;
            if more > 0 {
                out.push_str(&format!(" … (+{more} lines)"));
            }
            if !text("cwd").is_empty() {
                out.push_str(&format!("  in {}", text("cwd")));
            }
            out
        }
        "read" => {
            let mode = text("mode");
            if mode == "outline" {
                format!("{} (outline)", text("path"))
            } else {
                match (args["offset"].as_u64(), args["limit"].as_u64()) {
                    (None, None) => text("path"),
                    (from, None) => format!("{} from line {}", text("path"), from.unwrap_or(1)),
                    (from, Some(n)) => {
                        let from = from.unwrap_or(1).max(1);
                        format!("{} lines {from}-{}", text("path"), from + n.max(1) - 1)
                    }
                }
            }
        }
        "glob" => {
            if text("path").is_empty() {
                text("pattern")
            } else {
                format!("{} in {}", text("pattern"), text("path"))
            }
        }
        "grep" => {
            if text("path").is_empty() {
                text("pattern")
            } else {
                format!("{} in {}", text("pattern"), text("path"))
            }
        }
        "write" => {
            let lines = args["content"].as_str().map_or(0, |c| c.lines().count());
            format!("{} ({lines} lines)", text("path"))
        }
        "edit" => {
            let (added, removed) = edit_diff(view);
            if view.done && !view.is_error {
                format!("{} (+{added} -{removed})", edit_label(args))
            } else {
                edit_label(args)
            }
        }
        "bg_task" => {
            let what = if text("command").is_empty() {
                text("id")
            } else {
                text("command")
            };
            let state = serde_json::from_str::<Value>(view.output)
                .ok()
                .and_then(|v| Some(format!(" → {}", v["status"].as_str()?)))
                .unwrap_or_default();
            format!("{} {what}{state}", text("action"))
        }
        "schedule" => {
            let result = serde_json::from_str::<Value>(view.output).unwrap_or_default();
            let when = match result["due"].as_str() {
                Some(due) => format!(" → {}", one_line(due)),
                None => String::new(),
            };
            let what = if text("message").is_empty() {
                text("id")
            } else {
                text("message")
            };
            format!("{}{when} {what}", text("action")).trim().to_owned()
        }
        "undo" => {
            let action = if text("action").is_empty() {
                "undo".to_owned()
            } else {
                text("action")
            };
            format!("{action} {}", text("path")).trim().to_owned()
        }
        "subagent" => {
            let action = text("action");
            if let Some(tasks) = args["tasks"].as_array() {
                let names: Vec<String> = tasks
                    .iter()
                    .filter_map(|t| t["name"].as_str().map(one_line))
                    .take(3)
                    .collect();
                let verb = if action.is_empty() || action == "run" {
                    "parallel".to_owned()
                } else {
                    action
                };
                if names.is_empty() {
                    format!("{verb} {} task(s)", tasks.len())
                } else if tasks.len() > names.len() {
                    format!(
                        "{verb} {} task(s): {}, +{}",
                        tasks.len(),
                        names.join(", "),
                        tasks.len() - names.len()
                    )
                } else {
                    format!("{verb} {} task(s): {}", tasks.len(), names.join(", "))
                }
            } else if matches!(action.as_str(), "wait" | "status" | "cancel") {
                let ids = args["ids"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    action
                } else {
                    format!("{action} {ids}")
                }
            } else {
                let mode = if text("mode").is_empty() {
                    "explore".to_owned()
                } else {
                    text("mode")
                };
                let label = if text("name").is_empty() {
                    text("prompt")
                } else {
                    text("name")
                };
                format!("{mode} {label}").trim().to_owned()
            }
        }
        "history_ref" => text("entryId"),
        "update_plan" => {
            if let Some(steps) = args["steps"].as_array() {
                let total = steps.len();
                let done = steps
                    .iter()
                    .filter(|s| s["status"].as_str() == Some("completed"))
                    .count();
                let active = steps
                    .iter()
                    .find(|s| s["status"].as_str() == Some("in_progress"))
                    .and_then(|s| s["id"].as_str().or_else(|| s["goal"].as_str()));
                match active {
                    Some(cur) => format!("{done}/{total} completed · {cur}"),
                    None => format!("{done}/{total} completed"),
                }
            } else {
                String::new()
            }
        }
        _ if args.as_object().is_none_or(|o| o.is_empty()) => String::new(),
        _ => one_line(&args.to_string()),
    }
}

fn body<'a>(view: &ToolView<'a>, expanded: bool) -> std::borrow::Cow<'a, str> {
    let output = view.output;
    if view.is_error {
        return clean(output.strip_prefix("Error: ").unwrap_or(output));
    }
    match view.name {
        "edit" if view.args["verify"].is_string() || view.args["files"].is_array() => clean(output),
        // The first line repeats the path; the rest is the diff.
        "edit" => clean(output.split_once('\n').map_or("", |(_, diff)| diff)),
        "write" if expanded => {
            let content = clean(view.args["content"].as_str().unwrap_or_default());
            let added: String = content.lines().map(|l| format!("+ {l}\n")).collect();
            format!(
                "{added}{}",
                clean(output.split_once('\n').map_or("", |(_, note)| note))
            )
            .into()
        }
        // Notes, such as having replaced unseen content, are always shown.
        "write" => clean(output.split_once('\n').map_or("", |(_, note)| note)),
        "bash" | "shell" if output == "(no output)" => "".into(),
        "bash" | "shell" => clean(output),
        _ if expanded => clean(output),
        _ => "".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn show(name: &str, args: Value, output: &str, is_error: bool, expanded: bool) -> Vec<String> {
        let view = ToolView {
            name,
            args: &args,
            output,
            done: true,
            is_error,
            elapsed_ms: Some(5),
        };
        draw(&view, expanded, "*", 80, &ThemeId::default().palette())
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn calls_read_like_actions_and_long_output_stays_compact_until_expanded() {
        let output: String = (1..=50).map(|i| format!("row {i}\n")).collect();
        let rows = show(
            "bash",
            json!({"command": "make test\necho x"}),
            &output,
            false,
            false,
        );
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(
            rows[0].contains("❯ bash")
                && rows[0].contains("(50 lines)")
                && !rows[0].contains("Ctrl+O")
                && rows[0].ends_with("5ms"),
            "{rows:?}"
        );
        assert_eq!(
            show("bash", json!({"command": "true"}), &output, false, true).len(),
            51
        );
        let rows = show(
            "read",
            json!({"path": "a.rs", "offset": 5, "limit": 10}),
            "File: …\nx",
            false,
            false,
        );
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("a.rs lines 5-14"));
    }

    #[test]
    fn errors_and_diffs_stay_bounded_when_collapsed() {
        let err_output: String = (1..=20).map(|i| format!("err {i}\n")).collect();
        let rows = show("bash", json!({"command": "x"}), &err_output, true, false);
        assert_eq!(rows.len(), 1 + ERROR_HEAD + 1 + ERROR_TAIL);
        assert!(rows[1].contains("err 1") && rows.last().unwrap().contains("err 20"));

        let diff_lines: String = (1..=20).map(|i| format!("+   {i} | line\n")).collect();
        let diff = format!("Applied 1 edit(s) to /w/a.rs:\n{diff_lines}");
        let collapsed = show("edit", json!({"path": "a.rs"}), &diff, false, false);
        assert_eq!(collapsed.len(), 1, "{collapsed:?}");
        assert!(
            collapsed[0].contains("a.rs (+20 -0)")
                && collapsed[0].contains("(20 lines)")
                && !collapsed[0].contains("Ctrl+O")
        );
        let expanded = show("edit", json!({"path": "a.rs"}), &diff, false, true);
        assert_eq!(expanded.len(), 21);
    }

    #[test]
    fn edits_show_their_diff_when_expanded_and_errors_show_their_reason() {
        let diff = "Applied 1 edit(s) to /w/a.rs:\n@@ -2,1 +2,1 @@\n-   2 | a\n+   2 | b\n";
        let collapsed = show("edit", json!({"path": "a.rs"}), diff, false, false);
        assert_eq!(collapsed.len(), 1, "{collapsed:?}");
        assert!(
            collapsed[0].contains("a.rs (+1 -1)")
                && collapsed[0].contains("(3 lines)")
                && !collapsed[0].contains("Ctrl+O")
        );
        let expanded = show("edit", json!({"path": "a.rs"}), diff, false, true);
        assert!(
            expanded[0].contains("a.rs (+1 -1)") && expanded[2].contains("-   2 | a"),
            "{expanded:?}"
        );
        let rows = show(
            "bash",
            json!({"command": "x"}),
            "Error: Command exited with code 2\n\u{1b}[31moops",
            true,
            false,
        );
        assert_eq!(rows[1..], ["    Command exited with code 2", "    oops"]);
        for theme in ThemeId::ALL {
            let p = theme.palette();
            let view = ToolView {
                name: "bash",
                args: &json!({"command": "x"}),
                output: "Error: boom",
                done: true,
                is_error: true,
                elapsed_ms: Some(5),
            };
            let lines = draw(&view, false, "*", 80, &p);
            assert_ne!(
                lines[0].spans[1].style.fg,
                Some(ratatui::style::Color::Red),
                "harsh dark red in {theme:?}"
            );
            assert!(
                !lines[0].spans[2]
                    .style
                    .add_modifier
                    .contains(Modifier::BOLD)
            );
        }
    }

    #[test]
    fn tool_paths_highlight_basename_elide_left_and_color_diff_counts() {
        let p = ThemeId::TokyoNight.palette();
        let diff =
            "Applied 1 edit(s) to src/agent/runner_dispatch.rs:\n@@ -1,1 +1,1 @@\n- a\n+ b\n";
        let view = ToolView {
            name: "edit",
            args: &json!({"path": "src/agent/subagent/runner_dispatch.rs"}),
            output: diff,
            done: true,
            is_error: false,
            elapsed_ms: Some(5),
        };
        let lines = draw(&view, false, "*", 80, &p);
        let spans = &lines[0].spans;
        assert!(
            spans
                .iter()
                .any(|s| s.content == "runner_dispatch.rs" && s.style.fg == Some(p.text_bright)),
            "{spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content.ends_with('/') && s.style.fg == Some(p.muted)),
            "{spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "+1" && s.style.fg == Some(p.success)),
            "{spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "-1" && s.style.fg == Some(soft_error_color(&p))),
            "{spans:?}"
        );

        // Narrow terminal elides from the left so basename stays visible.
        let narrow = draw(&view, false, "*", 58, &p);
        let joined: String = narrow[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(joined.contains("…/runner_dispatch.rs"), "{joined}");
    }

    #[test]
    fn nonzero_bash_exit_uses_warning_state_and_previews_output() {
        let p = ThemeId::TokyoNight.palette();
        let output = "Command exited with code 2\nline 1\nline 2\nline 3\nfailed here\n";
        let view = ToolView {
            name: "bash",
            args: &json!({"command": "pytest -q"}),
            output,
            done: true,
            is_error: false,
            elapsed_ms: Some(120),
        };
        let lines = draw(&view, false, "*", 80, &p);
        assert!(
            lines.len() > 1,
            "non-zero bash exit must preview output: {lines:?}"
        );
        assert_eq!(lines[0].spans[1].content, "▲ ");
        assert_eq!(lines[0].spans[1].style.fg, Some(p.warning));
        let head: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(head.contains("exit 2"), "{head}");

        // Read-only tools stay visually quieter than mutating/execution tools.
        let read_view = ToolView {
            name: "read",
            args: &json!({"path": "src/main.rs"}),
            output: "fn main() {}",
            done: true,
            is_error: false,
            elapsed_ms: Some(2),
        };
        let read_lines = draw(&read_view, false, "*", 80, &p);
        assert_eq!(read_lines[0].spans[2].style.fg, Some(p.text_secondary));
        assert!(
            !read_lines[0].spans[2]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn edit_diff_counts_lark_patch_add_file_and_mixed_updates() {
        let add_patch = "*** Begin Patch\n*** Add File: .audit_generate.py\n+import sys\n+print('hi')\n+sys.exit(0)\n*** End Patch";
        let add_rows = show(
            "edit",
            json!({"patch": add_patch}),
            "Wrote .audit_generate.py (36 bytes, 3 lines).",
            false,
            false,
        );
        assert!(
            add_rows[0].contains(".audit_generate.py (+3 -0)"),
            "{add_rows:?}"
        );

        let mixed_patch = "*** Begin Patch\n*** Add File: new.py\n+a = 1\n+b = 2\n*** Update File: old.py\n@@\n-old\n+new\n*** End Patch";
        let mixed_out = "Wrote new.py (12 bytes, 2 lines).\nApplied 1 edit(s) to old.py:\n@@ -1,1 +1,1 @@\n-   1 | old\n+   1 | new\n";
        let mixed_rows = show(
            "edit",
            json!({"patch": mixed_patch}),
            mixed_out,
            false,
            false,
        );
        assert!(mixed_rows[0].contains("2 files (+3 -1)"), "{mixed_rows:?}");
    }
}
