use crate::agent::context::effective_context_limit;
use crate::tui::app::{AgentUiState, AppState};
use crate::tui::theme::ThemePalette;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const GIT_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VcsInfo {
    pub branch: Option<String>,
    pub dirty: bool,
}

fn git_cmd(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

fn run_git_bounded(cwd: &Path, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let mut child = git_cmd(cwd).args(args).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };
    let output = reader.join().ok()?;
    status.success().then_some(output)
}

/// Fast, best-effort Git branch + dirty probe for the HUD (strictly bounded, never hangs the UI).
pub fn probe_vcs(cwd: &Path) -> VcsInfo {
    let branch = run_git_bounded(
        cwd,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        GIT_PROBE_TIMEOUT,
    )
    .map(|o| String::from_utf8_lossy(&o).trim().to_string())
    .filter(|s| !s.is_empty());

    if branch.is_none() {
        return VcsInfo::default();
    }

    let dirty = run_git_bounded(
        cwd,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=no",
        ],
        GIT_PROBE_TIMEOUT,
    )
    .map(|o| !o.is_empty())
    .unwrap_or(false);

    VcsInfo { branch, dirty }
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.0}k", (n as f64) / 1_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn make_bar_string(pct: f64, length: usize) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    let scaled = clamped * (length as f64) / 100.0;
    let filled = scaled.floor() as usize;
    let rem = (scaled - (filled as f64)) * 100.0;
    let mut out = String::with_capacity(length * 3);
    for i in 0..length {
        if i < filled {
            out.push('█');
        } else if i == filled {
            if rem >= 75.0 {
                out.push('▓');
            } else if rem >= 50.0 {
                out.push('▒');
            } else if rem >= 25.0 {
                out.push('░');
            } else {
                out.push('·');
            }
        } else {
            out.push('·');
        }
    }
    out
}

/// Blend toward readable secondary ink. Dimming toward black also hides low-light colors.
fn dim_hud_style(fg: Color, muted: Color) -> Style {
    let color = match (fg, muted) {
        (Color::Rgb(r, g, b), Color::Rgb(mr, mg, mb)) => {
            let mix = |a: u8, b: u8| ((a as u16 * 2 + b as u16 * 3) / 5) as u8;
            Color::Rgb(mix(r, mr), mix(g, mg), mix(b, mb))
        }
        // ANSI colors already follow the terminal's brightness settings.
        _ => fg,
    };
    Style::default().fg(color)
}

/// Blend two RGB colors; `k` is the weight of `b` in percent.
fn blend(a: Color, b: Color, k: u16) -> Color {
    match (a, b) {
        (Color::Rgb(r, g, bl), Color::Rgb(mr, mg, mb)) => {
            let mix = |x: u8, y: u8| ((x as u16 * (100 - k) + y as u16 * k) / 100) as u8;
            Color::Rgb(mix(r, mr), mix(g, mg), mix(bl, mb))
        }
        (c, _) => c,
    }
}

/// Breathing pulse for live states: brightness swells and settles over ~1.6s
/// (16 animation ticks at 100ms), so a long turn reads as alive, not stuck.
fn breathe(fg: Color, bg: Color, tick: usize) -> Color {
    // Triangle wave 0..8..0 mapped to a 0..38% lift toward the text color.
    let phase = (tick % 16) as i32;
    let tri = if phase <= 8 { phase } else { 16 - phase };
    blend(fg, bg, (tri * 38 / 8) as u16)
}

fn hud_label_style(t: &ThemePalette) -> Style {
    let style = Style::default().fg(t.input_hint);
    if t.input_hint == Color::Reset {
        style.add_modifier(Modifier::DIM)
    } else {
        style
    }
}

pub(super) fn codex_quota_label(quota: &crate::provider::codex::AccountQuota) -> Option<String> {
    let windows = [quota.primary.as_ref(), quota.secondary.as_ref()]
        .into_iter()
        .flatten()
        .filter(|w| w.window_seconds > 0)
        .collect::<Vec<_>>();
    if windows.is_empty() {
        return None;
    }
    let show_reset = windows
        .iter()
        .any(|w| w.reset_after_seconds.is_some_and(|s| s > 0));
    let labels = windows
        .into_iter()
        .map(|w| {
            let mut label = format!("{} {}%", w.label(), w.remaining_percent());
            if show_reset {
                label.push_str(" left");
                if let Some(seconds) = w.reset_after_seconds.filter(|s| *s > 0) {
                    label.push_str(" (");
                    label.push_str(&crate::provider::codex::format_quota_reset(seconds));
                    label.push(')');
                }
            }
            label
        })
        .collect::<Vec<_>>();
    let mut label = labels.join(" / ");
    if !show_reset {
        label.push_str(" left");
    }
    Some(label)
}

pub fn build_hud_lines(
    app: &AppState,
    cols: u16,
) -> (Line<'static>, Option<Line<'static>>, Line<'static>) {
    let t = app.theme.palette();
    let frame_style = Style::default().fg(t.border);
    let label_style = hud_label_style(&t);
    let sep_slash = Span::styled(" · ", frame_style);
    let sep_dot = Span::styled(" · ", frame_style);
    let framed = cols >= 75;

    // ── Line 1: State ╱ Background ╱ Model ╱ GAP Mode ╱ Workspace (git) ╱ Counters ──
    let mut l1: Vec<Span<'static>> = Vec::new();
    if framed {
        l1.push(Span::styled("╭─ ", frame_style));
    }
    l1.push(format_state_span(&app.ui_state, app.spinner_tick, &t));

    // Keep the background summary visible even with long model names.
    let jobs = &app.monitor.counts;
    let mut parts = Vec::new();
    for (count, label, color) in [
        (jobs.running, "running", t.info),
        (jobs.quiet, "quiet", t.warning),
        (jobs.failed, "failed", t.error),
        (jobs.timed_out, "timed out", t.error),
        (jobs.interrupted, "interrupted", t.warning),
        (jobs.unreadable, "unreadable", t.warning),
    ] {
        if count == 0 {
            continue;
        }
        if label == "quiet" {
            parts.push(Span::styled(
                format!(" ({count} quiet)"),
                Style::default().fg(color),
            ));
            continue;
        }
        if !parts.is_empty() {
            parts.push(sep_dot.clone());
        }
        parts.push(Span::styled(
            format!("{count} {label}"),
            Style::default().fg(color),
        ));
    }
    if !parts.is_empty() {
        l1.push(sep_slash.clone());
        l1.push(Span::styled(
            if cols >= 65 { "Background " } else { "BG " },
            label_style,
        ));
        l1.extend(parts);
    }

    // Model (+ optional compact model badge)
    l1.push(sep_slash.clone());
    let effort = app
        .effort
        .as_deref()
        .or((app.provider == crate::provider::types::ProviderKind::Codex).then_some("default"))
        .map(|e| format!(" {e}"))
        .unwrap_or_default();
    let model_label = if cols < 55 {
        format!("{}{effort}", app.model)
    } else {
        format!("{}/{}{effort}", app.provider.as_str(), app.model)
    };
    l1.push(Span::styled(
        model_label,
        Style::default().fg(t.pill_fg).bg(t.pill_bg),
    ));
    if let Some(ref cm) = app.compaction_model
        && cols >= 110
    {
        l1.push(Span::styled(format!(" (compact:{cm})"), label_style));
    }

    // Active account username (CodeBuddy / Codex)
    if let Some(account) = app
        .active_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let max_acc = if cols >= 110 {
            24
        } else if cols >= 75 {
            16
        } else {
            12
        };
        let raw_label = if account.starts_with('@') {
            account.to_string()
        } else {
            format!("@{account}")
        };
        let clipped = crate::tui::render::clip_text(&raw_label, max_acc);
        l1.push(sep_slash.clone());
        l1.push(Span::styled(clipped, dim_hud_style(t.text_bright, t.muted)));
    }

    let after_account = l1.len();
    // GAP status badge
    if cols >= 55 {
        l1.push(sep_slash.clone());
        let gap_color = if app.gap_status.contains("goal") {
            t.accent
        } else {
            t.success
        };
        l1.push(Span::styled(
            format!("[{}]", app.gap_status),
            dim_hud_style(gap_color, t.muted),
        ));
    }

    if let Some(next) = app.alarms.first() {
        l1.push(sep_slash.clone());
        let at = next.due.with_timezone(&chrono::Local);
        let soon = next.due - chrono::Utc::now() < chrono::Duration::hours(24);
        let at = at.format(if soon { "%H:%M" } else { "%m-%d %H:%M" });
        let more = match app.alarms.len() - 1 {
            0 => String::new(),
            n => format!(" +{n}"),
        };
        l1.push(Span::styled(
            format!("alarm {at}{more}"),
            dim_hud_style(t.info, t.muted),
        ));
    }

    if cols >= 75 && !app.plugin_statuses.is_empty() {
        let mut budget = usize::from(cols).saturating_div(3).max(16);
        for text in app.plugin_statuses.values() {
            if budget < 6 {
                break;
            }
            let clipped = crate::tui::render::clip_text(text, budget);
            let w = clipped.len().min(budget);
            l1.push(sep_slash.clone());
            l1.push(Span::styled(clipped, dim_hud_style(t.accent, t.muted)));
            budget = budget.saturating_sub(w + 3);
        }
    }

    // ── Line 2: Context Bar · Cache Hit Rate · Tokens · Turn Timer ──
    let bar_len = if cols >= 90 {
        12
    } else if cols >= 70 {
        8
    } else {
        0
    };
    let metrics = |bar_len, compact| {
        let mut spans = Vec::new();
        if framed {
            spans.push(Span::styled("╰─ ", frame_style));
        }
        spans.extend(format_context_spans(app, bar_len, compact, &t));
        spans.push(sep_dot.clone());
        spans.extend(format_cache_spans(app, compact, &t));
        spans
    };
    let mut l2 = metrics(bar_len, false);
    let width = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
    let mut quota_on_metrics = false;
    if let Some(label) = &app.hud_quota {
        let codex = app.provider == crate::provider::types::ProviderKind::Codex;
        let text = if codex && cols < 70 {
            label.replace(" left (", " (")
        } else {
            label.clone()
        };
        let quota = Span::styled(text, dim_hud_style(t.info, t.muted));
        let room = usize::from(cols).saturating_sub(quota.width() + sep_slash.width());
        if width(&l1) <= room {
            l1.splice(after_account..after_account, [sep_slash.clone(), quota]);
        } else {
            // Drop the bar before dropping numeric context and cache details.
            if width(&l2) > room && codex {
                for compact in [false, true] {
                    let candidate = metrics(0, compact);
                    if width(&candidate) <= room {
                        l2 = candidate;
                        break;
                    }
                }
            }
            if width(&l2) <= room {
                l2.extend([sep_dot.clone(), quota]);
                quota_on_metrics = codex;
            }
        }
    }

    if cols >= 80 && (app.usage.input_tokens > 0 || app.total_output_tokens > 0) {
        let tokens = [
            sep_dot,
            Span::styled("tok ", label_style),
            Span::styled(
                format!("↑{}", fmt_tokens(app.usage.input_tokens)),
                dim_hud_style(t.text_secondary, t.muted),
            ),
            Span::raw(" "),
            Span::styled(
                format!("↓{}", fmt_tokens(app.total_output_tokens)),
                dim_hud_style(t.text_bright, t.muted),
            ),
        ];
        if !quota_on_metrics || width(&l2) + width(&tokens) <= usize::from(cols) {
            l2.extend(tokens);
        }
    }

    let cwd_str = app.cwd.display().to_string();
    let branch_span = app.vcs.branch.as_ref().map(|branch| {
        let mark = if app.vcs.dirty { "*" } else { "" };
        let b_color = if app.vcs.dirty { t.error } else { t.info };
        Span::styled(
            format!(" ({branch}{mark})"),
            dim_hud_style(b_color, t.muted),
        )
    });
    let mut workspace = Line::from(Span::styled(
        cwd_str.clone(),
        dim_hud_style(t.info, t.muted),
    ));
    if let Some(ref b) = branch_span {
        workspace.push_span(b.clone());
    }
    let mut status = Line::from(l1);
    let room_for_ws = usize::from(cols).saturating_sub(status.width() + sep_slash.width());
    if workspace.width() <= room_for_ws {
        status.push_span(sep_slash);
        status.spans.extend(workspace.spans);
        (status, None, Line::from(l2))
    } else {
        let branch_w = branch_span.as_ref().map_or(0, |s| s.width());
        let path_room = room_for_ws.saturating_sub(branch_w);
        if cols >= 75 && path_room >= 14 {
            let clipped = crate::tui::render::clip_path(&cwd_str, path_room);
            status.push_span(sep_slash);
            status.push_span(Span::styled(clipped, dim_hud_style(t.info, t.muted)));
            if let Some(b) = branch_span {
                status.push_span(b);
            }
            (status, None, Line::from(l2))
        } else {
            if framed {
                workspace.spans.insert(0, Span::styled("│  ", frame_style));
            }
            (status, Some(workspace), Line::from(l2))
        }
    }
}

fn format_state_span(state: &AgentUiState, tick: usize, t: &ThemePalette) -> Span<'static> {
    let spin = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
    // Live states get a badge background and a breathing foreground so the eye
    // lands on "what is it doing right now" before anything else in the HUD.
    let live = |label: String, color: Color| {
        Span::styled(
            label,
            Style::default()
                .fg(breathe(color, t.text_bright, tick))
                .bg(t.active_bg)
                .add_modifier(Modifier::BOLD),
        )
    };
    match state {
        AgentUiState::Ready => Span::styled("● READY", dim_hud_style(t.success, t.muted)),
        AgentUiState::Working => live(format!("{spin} WORKING"), t.accent),
        AgentUiState::Thinking => live(format!("{spin} THINKING"), t.warning),
        AgentUiState::ToolUse(name) => live(format!("{spin} TOOL:{name}"), t.accent_alt),
        AgentUiState::Compacting => live(format!("{spin} COMPACT"), t.warning),
        AgentUiState::Error => Span::styled(
            "✖ ERROR",
            Style::default()
                .fg(t.error)
                .bg(t.active_bg)
                .add_modifier(Modifier::BOLD),
        ),
    }
}

fn format_context_spans(
    app: &AppState,
    bar_len: usize,
    compact: bool,
    t: &ThemePalette,
) -> Vec<Span<'static>> {
    let label_style = hud_label_style(t);
    let actual_tokens = if app.usage.input_tokens > 0 {
        app.usage.input_tokens as usize
    } else {
        app.est_context_tokens
    };
    let limit = effective_context_limit(app.context_window);

    if actual_tokens == 0 {
        let mut s = vec![Span::styled("ctx ", label_style)];
        if bar_len > 0 {
            s.push(Span::styled(
                format!("{} ", "·".repeat(bar_len)),
                label_style,
            ));
        }
        s.push(Span::styled("--", label_style));
        return s;
    }

    let pct = ((actual_tokens as f64) / (limit as f64)) * 100.0;
    let color = if pct >= 80.0 {
        t.error
    } else if pct >= 50.0 {
        t.warning
    } else {
        t.success
    };
    let val_style = dim_hud_style(color, t.muted);

    let mut spans = vec![Span::styled("ctx ", label_style)];
    if bar_len > 0 {
        spans.push(Span::styled(
            format!("{} ", make_bar_string(pct, bar_len)),
            val_style,
        ));
    }
    spans.push(Span::styled(format!("{pct:.1}%"), val_style));
    if compact {
        return spans;
    }
    spans.push(Span::styled(
        format!(
            " ({}/{})",
            fmt_tokens(actual_tokens as u64),
            fmt_tokens(limit as u64)
        ),
        label_style,
    ));
    spans
}

fn format_cache_spans(app: &AppState, compact: bool, t: &ThemePalette) -> Vec<Span<'static>> {
    let label_style = hud_label_style(t);
    if app.usage.input_tokens == 0 {
        return vec![Span::styled("cache --", label_style)];
    }
    let rate = ((app.usage.cached_tokens as f64) / (app.usage.input_tokens as f64) * 100.0)
        .clamp(0.0, 100.0);
    let color = if rate >= 70.0 {
        t.success
    } else if rate >= 30.0 {
        t.warning
    } else {
        t.error
    };
    let val_style = dim_hud_style(color, t.muted);
    let mut spans = vec![
        Span::styled("cache ", label_style),
        Span::styled(format!("{rate:.0}%"), val_style),
    ];
    if !compact && app.usage.cached_tokens > 0 {
        spans.push(Span::styled(
            format!(" ({})", fmt_tokens(app.usage.cached_tokens)),
            label_style,
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::types::{ProviderKind, Usage};
    use std::path::PathBuf;

    #[test]
    fn hud_omits_hotkeys_and_unavailable_quota() {
        let mut app = AppState::new(
            PathBuf::from("/home/user/projects/gap-harness"),
            ProviderKind::CodeBuddy,
            "hy4flash-free".into(),
            "gap: auto".into(),
        );
        app.vcs = VcsInfo {
            branch: Some("main".into()),
            dirty: true,
        };
        app.usage = Usage {
            input_tokens: 42_000,
            output_tokens: 1_500,
            cached_tokens: 33_600,
            cache_creation_input_tokens: 0,
            cached_tokens_reported: true,
        };
        app.total_output_tokens = 1_500;

        let (l1, extra, l2) = build_hud_lines(&app, 120);
        assert!(extra.is_none());
        let s1: String = l1.spans.iter().map(|s| s.content.as_ref()).collect();
        let s2: String = l2.spans.iter().map(|s| s.content.as_ref()).collect();

        assert!(s1.starts_with("╭─ ● READY · codebuddy/hy4flash-free"));
        assert!(s1.contains("/home/user/projects/gap-harness (main*)"));
        assert!(s2.starts_with("╰─ ctx "));
        let expected_limit = fmt_tokens(effective_context_limit(app.context_window) as u64);
        assert!(
            s2.contains(&format!("(42k/{expected_limit})")),
            "HUD context denominator should track effective compaction limit, got: {s2}"
        );
        assert!(s2.contains("cache 80%"));
        assert!(!s2.contains("Ctrl+"));
        assert!(!s2.to_ascii_lowercase().contains("quota"));
        assert!(
            l1.spans
                .iter()
                .chain(l2.spans.iter())
                .all(|span| !span.style.add_modifier.contains(Modifier::BOLD)),
            "HUD spans should stay dimmed without bold styling"
        );
        // Verify semantic colors are preserved (not flattened to a single gray)
        let state_fg = l1.spans[1].style.fg;
        let model_fg = l1.spans[3].style.fg;
        let path_fg = l1
            .spans
            .iter()
            .find(|s| s.content.contains("/home/user/projects/gap-harness"))
            .unwrap()
            .style
            .fg;
        assert_ne!(state_fg, model_fg);
        assert_ne!(model_fg, path_fg);
        assert_ne!(state_fg, path_fg);
    }

    #[test]
    fn hud_moves_long_absolute_path_to_dedicated_line() {
        let long_path = PathBuf::from("/home/user/projects/very-long-workspace-name/nested/subdir");
        let mut app = AppState::new(
            long_path.clone(),
            ProviderKind::Codex,
            "gpt-6.2-sol".into(),
            "gap: auto".into(),
        );
        app.vcs = VcsInfo {
            branch: Some("main".into()),
            dirty: false,
        };

        let (l1, extra, l2) = build_hud_lines(&app, 80);
        assert!(
            extra.is_none(),
            "80-col HUD should clip long path on line 1 to stay a steady 2 lines"
        );
        let s1: String = l1.spans.iter().map(|s| s.content.as_ref()).collect();
        let s2: String = l2.spans.iter().map(|s| s.content.as_ref()).collect();

        assert!(s1.starts_with("╭─ "));
        assert!(s1.contains("…") && s1.contains("subdir (main)"), "{s1}");
        assert!(s2.starts_with("╰─ "));

        let (_, narrow_extra, _) = build_hud_lines(&app, 40);
        let narrow_se: String = narrow_extra
            .expect("narrow terminal should put absolute path on its own line")
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(!narrow_se.starts_with("│  "));
        assert!(narrow_se.contains(&long_path.display().to_string()));
    }

    #[test]
    fn hud_displays_active_account_for_codebuddy_and_codex() {
        let mut cb = AppState::new(
            PathBuf::from("/home/user/projects/gap-harness"),
            ProviderKind::CodeBuddy,
            "hy4flash-free".into(),
            "gap: auto".into(),
        );
        cb.active_account = Some("bjstan1979".into());
        let (l1, _, l2) = build_hud_lines(&cb, 120);
        let s1: String = l1.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            s1.contains("codebuddy/hy4flash-free · @bjstan1979 · [gap: auto]"),
            "unexpected CodeBuddy HUD line: {s1}"
        );
        assert!(
            l1.spans
                .iter()
                .chain(l2.spans.iter())
                .all(|span| !span.style.add_modifier.contains(Modifier::BOLD))
        );

        let mut codex = AppState::new(
            PathBuf::from("/home/user/projects/gap-harness"),
            ProviderKind::Codex,
            "gpt-5.4".into(),
            "gap: auto".into(),
        );
        codex.active_account = Some("very.long.codex.account@example.com".into());
        let (cl1, _, _) = build_hud_lines(&codex, 80);
        let cs1: String = cl1.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            cs1.contains("codex/gpt-5.4 default · @very.long.code…"),
            "expected clipped Codex account in HUD, got: {cs1}"
        );

        let quota = crate::provider::codex::parse_codex_quota(&serde_json::json!({"rate_limit":{
            "primary_window":{"used_percent":14,"limit_window_seconds":18000},
            "secondary_window":{"used_percent":100,"limit_window_seconds":604800}
        }}))
        .unwrap();
        codex.hud_quota = codex_quota_label(&quota);
        for cols in [80, 120] {
            let (a, _, b) = build_hud_lines(&codex, cols);
            assert!(
                a.to_string().contains("5h 86% / 7d 0% left")
                    || b.to_string().contains("5h 86% / 7d 0% left")
            );
        }
        cb.hud_quota = Some("12.25 pts left".into());
        assert!(
            build_hud_lines(&cb, 120)
                .0
                .to_string()
                .contains("@bjstan1979 · 12.25 pts left")
        );
        codex.active_account = Some("@already_prefixed".into());
        let (al1, _, _) = build_hud_lines(&codex, 120);
        let as1: String = al1.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(as1.contains("· @already_prefixed ·") && !as1.contains("@@"));
    }

    #[test]
    fn codex_reset_times_stay_with_their_own_windows() {
        let mut app = AppState::new(
            PathBuf::from("/work"),
            ProviderKind::Codex,
            "gpt-6.2-sol".into(),
            "gap: auto".into(),
        );
        app.active_account = Some("very.long.codex.account@example.com".into());
        app.usage.input_tokens = 42000;
        app.usage.cached_tokens = 33600;
        let mut quota = crate::provider::codex::parse_codex_quota(&serde_json::json!({"rate_limit":{
            "primary_window":{"used_percent":14,"limit_window_seconds":18000,"reset_after_seconds":9000},
            "secondary_window":{"used_percent":100,"limit_window_seconds":604800,"reset_after_seconds":302400}
        }})).unwrap();
        app.hud_quota = codex_quota_label(&quota);
        for cols in [60, 80, 100, 120] {
            let (status, _, metrics) = build_hud_lines(&app, cols);
            let text = format!("{status} {metrics}");
            let expected = if cols < 70 {
                "5h 86% (2h30m) / 7d 0% (3d12h)"
            } else {
                "5h 86% left (2h30m) / 7d 0% left (3d12h)"
            };
            assert!(text.contains(expected), "{cols}: {text}");
            assert!(metrics.width() <= cols as usize, "{cols}: {metrics}");
        }
        quota.primary.as_mut().unwrap().reset_after_seconds = Some(30);
        quota.secondary.as_mut().unwrap().reset_after_seconds = None;
        assert_eq!(
            codex_quota_label(&quota).unwrap(),
            "5h 86% left (<1m) / 7d 0% left"
        );
        quota.primary = None;
        assert_eq!(codex_quota_label(&quota).unwrap(), "7d 0% left");
    }

    #[test]
    fn bar_and_token_formatting_match_antigravity_thresholds() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(4_500), "4.5k");
        assert_eq!(fmt_tokens(42_000), "42k");
        assert_eq!(fmt_tokens(1_250_000), "1.2M");
        assert_eq!(make_bar_string(0.0, 4), "····");
        assert_eq!(make_bar_string(100.0, 4), "████");
    }

    #[test]
    fn hud_displays_plugin_status_badges_when_present() {
        let mut app = AppState::new(
            PathBuf::from("/work"),
            ProviderKind::Codex,
            "gpt-5.4".into(),
            "gap: auto".into(),
        );
        app.plugin_statuses
            .insert("herdr:state".into(), "watch:2".into());
        let (l1, _, _) = build_hud_lines(&app, 120);
        let text: String = l1.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.contains("watch:2"),
            "expected plugin status in HUD: {text}"
        );
    }
}
