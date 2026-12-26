//! Background read-only shadow verification channel (GAP Tier-1.5).
//!
//! Runs zero-side-effect, strictly read-only syntax/parse probes asynchronously
//! in background Tokio tasks right after file writes/edits or worktree merges.
//! - Adds `0ms` to the critical path (never blocks tool waves).
//! - Completely silent when files parse cleanly (zero token noise).
//! - Immediately surfaces syntax/JSON errors in `<channels>` (`[verify]`) before
//!   the agent spends extra turns running tests or reloading external tools.
//! - Opt out anytime via `GAP_SHADOW_VERIFY=0`.

use crate::agent::channels::ChannelHub;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_FILES_PER_WAVE: usize = 8;
const MAX_PROBE_BYTES: u64 = 512 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
const MAX_ERROR_CHARS: usize = 220;

fn shadow_verify_enabled() -> bool {
    !matches!(
        std::env::var("GAP_SHADOW_VERIFY").ok().as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

fn rel_display(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Spawn non-blocking background read-only syntax probes (and Rust LSP diagnostics)
/// for recently modified files.
pub fn spawn_for_paths(paths: Vec<PathBuf>, cwd: PathBuf, channels: ChannelHub) {
    if paths.is_empty() || !shadow_verify_enabled() {
        return;
    }
    let mut targets: Vec<(PathBuf, String, u64)> = Vec::new();
    let mut rust_targets: Vec<(PathBuf, String, u64)> = Vec::new();
    for path in paths.into_iter().take(MAX_FILES_PER_WAVE) {
        let rel = rel_display(&path, &cwd);
        let generation = channels.clear_verify_alert(&rel);
        if is_rust_file(&path) {
            rust_targets.push((path, rel, generation));
        } else if supports_probe(&path) {
            targets.push((path, rel, generation));
        }
    }
    if !rust_targets.is_empty() {
        crate::agent::lsp_verify::spawn_for_rust_paths(
            rust_targets,
            cwd.clone(),
            channels.clone(),
        );
    }
    if targets.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for (path, rel, generation) in targets {
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_PROBE_BYTES {
                continue;
            }
            if let Some(err) = probe_file(&path).await {
                channels.set_verify_alert(rel, generation, err);
            }
        }
    });
}

fn is_rust_file(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
}

fn supports_probe(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "json" | "py" | "js" | "mjs" | "cjs" | "sh" | "bash"
    )
}

async fn probe_file(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "json" => {
            let text = tokio::fs::read_to_string(path).await.ok()?;
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(_) => None,
                Err(e) => Some(compact_error(&e.to_string())),
            }
        }
        "py" => {
            let path_str = path.to_string_lossy().into_owned();
            run_readonly_probe(
                "python3",
                &[
                    "-B",
                    "-c",
                    "import ast,sys; ast.parse(open(sys.argv[1], encoding='utf-8').read(), filename=sys.argv[1])",
                    &path_str,
                ],
            )
            .await
        }
        "js" | "mjs" | "cjs" => {
            let path_str = path.to_string_lossy().into_owned();
            run_readonly_probe("node", &["--check", &path_str]).await
        }
        "sh" | "bash" => {
            let path_str = path.to_string_lossy().into_owned();
            run_readonly_probe("bash", &["-n", &path_str]).await
        }
        _ => None,
    }
}

async fn run_readonly_probe(program: &str, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().ok()?;
    let output = tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if output.status.success() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let raw = if !stderr.trim().is_empty() {
        stderr.as_ref()
    } else {
        stdout.as_ref()
    };
    let compact = compact_error(raw);
    if compact.is_empty() {
        None
    } else {
        Some(compact)
    }
}

fn compact_error(raw: &str) -> String {
    let meaningful = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>();
    // Prefer the most informative error line (last lines for Python tracebacks, first for bash/node).
    let summary = if meaningful.len() <= 2 {
        meaningful.join(" | ")
    } else {
        let first = meaningful[0];
        let last = meaningful[meaningful.len() - 1];
        if first == last {
            last.to_owned()
        } else {
            format!("{first} | {last}")
        }
    };
    let mut chars = summary.chars();
    let kept: String = chars.by_ref().take(MAX_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shadow_verifier_flags_broken_json_and_stays_silent_on_valid_files() {
        let dir = tempfile::tempdir().unwrap();
        let bad_json = dir.path().join("broken.json");
        let ok_json = dir.path().join("ok.json");
        std::fs::write(&bad_json, r#"{"a": 1,}"#).unwrap();
        std::fs::write(&ok_json, r#"{"a": 1}"#).unwrap();

        let hub = ChannelHub::new();
        spawn_for_paths(
            vec![bad_json.clone(), ok_json.clone()],
            dir.path().to_path_buf(),
            hub.clone(),
        );
        // Background probe for JSON finishes in <5ms; wait briefly.
        let mut frame = None;
        for _ in 0..40 {
            if let Some(f) =
                hub.build_ingress_frame(None, crate::agent::channels::RuntimeStatus::Empty)
            {
                frame = Some(f);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let f = frame.expect("expected [verify] alert for broken.json");
        assert!(f.contains("[verify] syntax issue in broken.json:"), "{f}");
        assert!(!f.contains("ok.json"), "{f}");
        assert_eq!(
            hub.build_ingress_frame(None, crate::agent::channels::RuntimeStatus::Empty),
            Some(f)
        );
        hub.commit_ingress_frame();
        assert!(
            hub.build_ingress_frame(None, crate::agent::channels::RuntimeStatus::Empty)
                .is_none()
        );
    }

    #[tokio::test]
    async fn shadow_verifier_detects_python_syntax_error_without_writing_pyc() {
        let dir = tempfile::tempdir().unwrap();
        let bad_py = dir.path().join("bad.py");
        std::fs::write(&bad_py, "def broken(:\n    pass\n").unwrap();
        if tokio::process::Command::new("python3")
            .arg("--version")
            .output()
            .await
            .is_err()
        {
            return;
        }
        let err = probe_file(&bad_py).await.expect("expected syntax error");
        assert!(err.contains("SyntaxError"), "{err}");
        assert!(!dir.path().join("__pycache__").exists());
    }
}
