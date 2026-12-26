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

fn hud_label_style(t: &ThemePalette) -> Style {
    let style = Style::default().fg(t.input_hint);
    if t.input_hint == Color::Reset {
        style.add_modifier(Modifier::DIM)
    } else {
        style
    }
}

pub fn build_hud_lines(
    app: &AppState,
    cols: u16,
) -> (Line<'static>, Option<Line<'static>>, Line<'static>) {
    let t = app.theme.palette();
    let frame_style = Style::default().fg(t.border);
    let label_style = hud_label_style(&t);
    let sep_slash = Span::styled(" ╱ ", frame_style);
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
        .map(|e| format!(" {e}"))
        .unwrap_or_default();
    let model_label = if cols < 55 {
        format!("{}{effort}", app.model)
    } else {
        format!("{}/{}{effort}", app.provider.as_str(), app.model)
    };
    l1.push(Span::styled(
        model_label,
        dim_hud_style(t.accent_alt, t.muted),
    ));
    if let Some(ref cm) = app.compaction_model
        && cols >= 110
    {
        l1.push(Span::styled(format!(" (compact:{cm})"), label_style));
    }

    // GAP status badge
    if cols >= 55 {
        l1.push(sep_slash.clone());
        let gap_color = if app.gap_status.contains("reviewing") {
            t.warning
        } else if app.gap_status.contains("goal") {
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

    // Compact counters (only when non-zero)
    if app.pruned_count > 0 && cols >= 110 {
        l1.push(sep_slash.clone());
        l1.push(Span::styled("pruned:", label_style));
        l1.push(Span::styled(
            app.pruned_count.to_string(),
            dim_hud_style(t.text_bright, t.muted),
        ));
    }

    // ── Line 2: Context Bar · Cache Hit Rate · Tokens · Turn Timer ──
    // (No quota, no hotkey clutter — hotkeys live in /hotkeys)
    let mut l2: Vec<Span<'static>> = Vec::new();
    if framed {
        l2.push(Span::styled("╰─ ", frame_style));
    }

    let bar_len = if cols >= 90 {
        12
    } else if cols >= 70 {
        8
    } else {
        0
    };
    l2.extend(format_context_spans(app, bar_len, &t));
    l2.push(sep_dot.clone());
    l2.extend(format_cache_spans(app, &t));

    if cols >= 80 && (app.usage.input_tokens > 0 || app.total_output_tokens > 0) {
        l2.push(sep_dot);
        l2.push(Span::styled("tok ", label_style));
        l2.push(Span::styled(
            format!("↑{}", fmt_tokens(app.usage.input_tokens)),
            dim_hud_style(t.text_secondary, t.muted),
        ));
        l2.push(Span::styled(" ", Style::default()));
        l2.push(Span::styled(
            format!("↓{}", fmt_tokens(app.total_output_tokens)),
            dim_hud_style(t.text_bright, t.muted),
        ));
    }

    let mut workspace = Line::from(Span::styled(
        app.cwd.display().to_string(),
        dim_hud_style(t.info, t.muted),
    ));
    if let Some(branch) = &app.vcs.branch {
        let mark = if app.vcs.dirty { "*" } else { "" };
        let b_color = if app.vcs.dirty { t.error } else { t.info };
        workspace.push_span(Span::styled(
            format!(" ({branch}{mark})"),
            dim_hud_style(b_color, t.muted),
        ));
    }
    let mut status = Line::from(l1);
    if status.width() + sep_slash.width() + workspace.width() <= usize::from(cols) {
        status.push_span(sep_slash);
        status.spans.extend(workspace.spans);
        (status, None, Line::from(l2))
    } else {
        if framed {
            workspace.spans.insert(0, Span::styled("│  ", frame_style));
        }
        (status, Some(workspace), Line::from(l2))
    }
}

fn format_state_span(state: &AgentUiState, tick: usize, t: &ThemePalette) -> Span<'static> {
    let spin = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
    match state {
        AgentUiState::Ready => Span::styled("● READY", dim_hud_style(t.success, t.muted)),
        AgentUiState::Working => {
            Span::styled(format!("{spin} WORKING"), dim_hud_style(t.accent, t.muted))
        }
        AgentUiState::Thinking => Span::styled(
            format!("{spin} THINKING"),
            dim_hud_style(t.warning, t.muted),
        ),
        AgentUiState::ToolUse(name) => Span::styled(
            format!("{spin} TOOL:{name}"),
            dim_hud_style(t.accent_alt, t.muted),
        ),
        AgentUiState::Reviewing => {
            Span::styled(format!("{spin} REVIEW"), dim_hud_style(t.warning, t.muted))
        }
        AgentUiState::Compacting => {
            Span::styled(format!("{spin} COMPACT"), dim_hud_style(t.warning, t.muted))
        }
        AgentUiState::Error => Span::styled("✖ ERROR", dim_hud_style(t.error, t.muted)),
    }
}

fn format_context_spans(app: &AppState, bar_len: usize, t: &ThemePalette) -> Vec<Span<'static>> {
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

fn format_cache_spans(app: &AppState, t: &ThemePalette) -> Vec<Span<'static>> {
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
    if app.usage.cached_tokens > 0 {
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
    fn hud_omits_hotkeys_and_quota_and_renders_antigravity_style() {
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
        };
        app.total_output_tokens = 1_500;

        let (l1, extra, l2) = build_hud_lines(&app, 120);
        assert!(extra.is_none());
        let s1: String = l1.spans.iter().map(|s| s.content.as_ref()).collect();
        let s2: String = l2.spans.iter().map(|s| s.content.as_ref()).collect();

        assert!(s1.starts_with("╭─ ● READY ╱ codebuddy/hy4flash-free"));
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
        let extra = extra.expect("long absolute path should move to dedicated line on 80 cols");
        let s1: String = l1.spans.iter().map(|s| s.content.as_ref()).collect();
        let se: String = extra.spans.iter().map(|s| s.content.as_ref()).collect();
        let s2: String = l2.spans.iter().map(|s| s.content.as_ref()).collect();

        assert!(s1.starts_with("╭─ "));
        assert!(se.starts_with("│  "));
        assert!(se.contains(&format!("{} (main)", long_path.display())));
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
    fn bar_and_token_formatting_match_antigravity_thresholds() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(4_500), "4.5k");
        assert_eq!(fmt_tokens(42_000), "42k");
        assert_eq!(fmt_tokens(1_250_000), "1.2M");
        assert_eq!(make_bar_string(0.0, 4), "····");
        assert_eq!(make_bar_string(100.0, 4), "████");
    }
}
