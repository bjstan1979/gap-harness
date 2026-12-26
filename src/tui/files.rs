//! `@` completion: the workspace files and how well they match.
use std::path::Path;
use std::process::Command;

const MAX_FILES: usize = 20_000;

/// Tracked and new files when Git knows the workspace, otherwise a bounded walk.
pub fn list(cwd: &Path) -> Vec<String> {
    let mut cmd = Command::new("git");
    cmd.args(["ls-files", "-co", "--exclude-standard", "-z"])
        .current_dir(cwd)
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let git = cmd.output();
    if let Ok(out) = git
        && out.status.success()
    {
        let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|f| !f.is_empty())
            .take(MAX_FILES)
            .map(str::to_owned)
            .collect();
        files.sort_unstable();
        files.dedup();
        return files;
    }
    let limits = crate::gap::workspace::Limits {
        entries: MAX_FILES,
        budget: std::time::Duration::from_millis(500),
    };
    crate::gap::workspace::Workspace::capture_within(cwd, limits, &Default::default())
        .iter()
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .collect()
}

/// Best first: file name prefix, file name, path, then letters in order.
pub fn matching<'a>(files: &'a [String], query: &str, limit: usize) -> Vec<&'a str> {
    let query = query.to_lowercase();
    let mut hits: Vec<(u8, usize, &str)> = files
        .iter()
        .filter_map(|file| {
            let lower = file.to_lowercase();
            let name = lower.rsplit('/').next().unwrap_or(&lower);
            let rank = if query.is_empty() || name.starts_with(&query) {
                0
            } else if name.contains(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else if in_order(&lower, &query) {
                3
            } else {
                return None;
            };
            Some((rank, file.len(), file.as_str()))
        })
        .collect();
    hits.sort_unstable();
    hits.into_iter()
        .take(limit)
        .map(|(_, _, file)| file)
        .collect()
}

fn in_order(text: &str, letters: &str) -> bool {
    let mut rest = text.chars();
    letters.chars().all(|c| rest.any(|t| t == c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_names_before_paths_before_loose_matches() {
        let files = [
            "app/readme.md",
            "src/tui/app.rs",
            "src/map_p.rs",
            "docs/x.txt",
        ]
        .map(String::from);
        assert_eq!(
            matching(&files, "app", 9),
            ["src/tui/app.rs", "app/readme.md", "src/map_p.rs"]
        );
        assert_eq!(matching(&files, "TUI/", 9), ["src/tui/app.rs"]);
        assert_eq!(matching(&files, "", 2).len(), 2);
    }
}
