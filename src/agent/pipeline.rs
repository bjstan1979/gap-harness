//! Bash alone knows PIPESTATUS. Keep it off both user streams and out of the
//! command's exit status. No parsing or rewriting of the user's shell syntax.
use std::io::{Read, Seek};

pub(super) struct Probe(Option<tempfile::NamedTempFile>);

impl Probe {
    pub fn launch(script: &str) -> anyhow::Result<(tokio::process::Command, Self)> {
        let root = std::env::var_os("GAP_SHELL_WRITE_ROOT").map(std::path::PathBuf::from);
        let root = root.as_deref().map(write_root).transpose()?;
        Ok(Self::build(script, root.as_deref()))
    }

    fn build(script: &str, root: Option<&std::path::Path>) -> (tokio::process::Command, Self) {
        let plain = || (super::shell_launch::command(script, root), Self(None));
        let body = crate::gap::evidence::without_pipefail(script);
        let compound = body.contains([';', '\n']) || body.contains("&&") || body.contains("||");
        if !(body.contains('|') || compound && crate::gap::evidence::is_check(body))
            || !matches!(super::shell_launch::name(), "bash" | "Git Bash")
        {
            return plain();
        }
        let Ok(file) = root.map_or_else(tempfile::NamedTempFile::new, |dir| {
            tempfile::NamedTempFile::new_in(dir)
        }) else {
            return plain();
        };
        let Some(path) = file.path().to_str() else {
            return plain();
        };
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        let path = path.replace('\'', "'\\''");
        // DEBUG runs before each simple command, once per stage, and once
        // before the EXIT handler. Save previous statuses, never command text.
        // The common single pipeline needs only the EXIT handler.
        let history = if compound {
            r#"__gap_prev() { local IFS=' '; if (( ${#__gap_rows} < 8192 )); then __gap_rows+="$*"$'\n'; else trap - DEBUG; __gap_rows=''; fi; }; trap '__gap_prev "${PIPESTATUS[@]}"' DEBUG; "#
        } else {
            ""
        };
        // Leave existing pipefail setup before our hooks, without trimming
        // whitespace or changing the line numbering of the original script.
        let (prefix, script) = if body != script.trim() {
            script.split_at(script.len() - script.trim_start().len() + "set -o pipefail;".len())
        } else {
            ("", script)
        };
        let wrapped = format!(
            r#"{prefix}__gap_rows=''; __gap_done() {{ local IFS=' '; builtin printf '%s=%s\n' "$__gap_rows" "$*" >|'{path}'; }}; trap '__gap_done "${{PIPESTATUS[@]}}"' EXIT; {history}{script}"#
        );
        (
            super::shell_launch::command(&wrapped, root),
            Self(Some(file)),
        )
    }

    pub fn finish(self) -> Vec<Vec<i32>> {
        let Some(mut f) = self.0 else { return vec![] };
        let mut buf = String::new();
        if f.rewind().is_err()
            || f.take(32769).read_to_string(&mut buf).is_err()
            || buf.len() > 32768
        {
            return vec![];
        }
        decode(&buf).unwrap_or_default()
    }
}

fn decode(buf: &str) -> Option<Vec<Vec<i32>>> {
    let (prior, last) = buf.split_once('=')?;
    let row = |line: &str| -> Option<Vec<i32>> {
        let codes = line
            .split_whitespace()
            .map(|s| s.parse::<u8>().ok().map(i32::from))
            .collect::<Option<Vec<_>>>()?;
        (!codes.is_empty()).then_some(codes)
    };
    let mut rows = vec![row(last)?];
    let mut history = prior.lines().rev();
    // Discard the DEBUG invocation for the EXIT handler. Walk backwards
    // because the width of each pipeline tells us how many hooks it ran.
    history.next();
    while let Some(previous) = history.nth(rows.last()?.len() - 1) {
        rows.push(row(previous)?);
    }
    // The first command sees the trap installation status.
    if rows.len() > 1 {
        rows.pop();
    }
    rows.reverse();
    Some(rows)
}

fn write_root(path: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::{Context, ensure};
    ensure!(
        cfg!(target_os = "linux"),
        "GAP_SHELL_WRITE_ROOT requires Linux and bubblewrap"
    );
    ensure!(
        path.is_absolute(),
        "GAP_SHELL_WRITE_ROOT requires an absolute directory"
    );
    let root = path
        .canonicalize()
        .context("Invalid GAP_SHELL_WRITE_ROOT")?;
    ensure!(
        root.is_dir() && root.parent().is_some(),
        "GAP_SHELL_WRITE_ROOT must be a directory other than /"
    );
    Ok(root)
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn shell_write_root_covers_children_and_pipeline_probe() {
    assert!(write_root(std::path::Path::new("/")).is_err());
    assert!(write_root(std::path::Path::new(".")).is_err());
    if !std::process::Command::new("/usr/bin/bwrap")
        .args(["--ro-bind", "/", "/", "true"])
        .status()
        .is_ok_and(|s| s.success())
    {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let (mut cmd, probe) = Probe::build(
        r#"echo ok | cat > local && python3 -c 'open("../escape", "w")'"#,
        Some(&root),
    );
    let out = cmd.current_dir(&root).output().await.unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Read-only file system"),
        "{out:?}"
    );
    assert_eq!(std::fs::read_to_string(root.join("local")).unwrap(), "ok\n");
    assert!(!tmp.path().join("escape").exists());
    assert!(!probe.finish().is_empty());
}
