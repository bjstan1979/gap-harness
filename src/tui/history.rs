//! Prompts typed in this workspace, kept across sessions like a shell history.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const KEEP: usize = 1_000;
const MAX_ENTRY: usize = 20_000;

#[derive(Serialize, Deserialize)]
struct Entry {
    cwd: String,
    text: String,
}

fn file() -> Option<PathBuf> {
    Some(
        crate::agent::home_dir()?
            .join(".gap-harness")
            .join("input-history.jsonl"),
    )
}

pub fn load(cwd: &Path) -> Vec<String> {
    file().map(|path| load_from(&path, cwd)).unwrap_or_default()
}

fn load_from(path: &Path, cwd: &Path) -> Vec<String> {
    let raw = fs::read(path).unwrap_or_default();
    let cwd = cwd.to_string_lossy();
    let mut out: Vec<String> = Vec::new();
    for entry in String::from_utf8_lossy(&raw)
        .lines()
        .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
        .filter(|entry| entry.cwd == cwd)
    {
        if out.last() != Some(&entry.text) {
            out.push(entry.text);
        }
    }
    out
}

/// Best effort: losing history must never get in the way of a prompt.
pub fn append(cwd: &Path, text: &str) {
    if text.len() <= MAX_ENTRY
        && let Some(path) = file()
    {
        let _ = append_to(&path, cwd, text);
    }
}

fn append_to(path: &Path, cwd: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut line = serde_json::to_string(&Entry {
        cwd: cwd.to_string_lossy().into_owned(),
        text: text.to_owned(),
    })?;
    line.push('\n');
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(line.as_bytes())?;
    // Rewrite rarely, once the file has doubled.
    let raw = fs::read_to_string(path)?;
    let count = raw.lines().count();
    if count > 2 * KEEP {
        let kept: String = raw
            .lines()
            .skip(count - KEEP)
            .flat_map(|l| [l, "\n"])
            .collect();
        crate::agent::edit::atomic_write_checked(path, kept.as_bytes(), || Ok(()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_workspaces_apart_and_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h/history.jsonl");
        let (a, b) = (Path::new("/a"), Path::new("/b"));
        for (cwd, text) in [
            (a, "one"),
            (b, "other"),
            (a, "two\nlines"),
            (a, "two\nlines"),
        ] {
            append_to(&path, cwd, text).unwrap();
        }
        fs::write(
            &path,
            [fs::read(&path).unwrap(), b"broken\n".to_vec()].concat(),
        )
        .unwrap();
        assert_eq!(load_from(&path, a), ["one", "two\nlines"]);
        assert_eq!(load_from(&path, b), ["other"]);
        for i in 0..2 * KEEP {
            append_to(&path, a, &i.to_string()).unwrap();
        }
        assert!(fs::read_to_string(&path).unwrap().lines().count() <= 2 * KEEP);
        assert_eq!(
            load_from(&path, a).last().unwrap(),
            &(2 * KEEP - 1).to_string()
        );
    }
}
