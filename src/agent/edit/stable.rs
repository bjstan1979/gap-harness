use super::{EditOp, FileView, FileViewTracker, file_key};
use anyhow::{Result, ensure};
use std::path::{Path, PathBuf};

pub(in crate::agent) fn enabled() -> bool {
    automatic() || explicit()
}

pub(in crate::agent) fn automatic() -> bool {
    static AUTO: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        !explicit()
            && !std::env::var_os("GAP_STABLE_VIEWS").is_some_and(|v| {
                v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false")
            })
    });
    *AUTO
}

pub(in crate::agent) fn explicit() -> bool {
    static EXPLICIT: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("GAP_STABLE_VIEWS").is_some_and(|v| v == "1"));
    *EXPLICIT
}

fn valid_id(id: &str) -> bool {
    id.len() == 33 && id.starts_with('V') && id[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

// Parsing a journal header never recreates the in-memory receipt.
pub(in crate::agent) fn header(line: &str) -> Option<(&str, &str)> {
    let (path, info) = line.strip_prefix("File: ")?.rsplit_once(" (")?;
    let info = info.strip_suffix(')')?;
    let tags = info
        .rsplit_once(", view ")
        .filter(|(_, id)| valid_id(id))
        .map_or(info, |(tags, _)| tags);
    Some((path, tags))
}

#[derive(Debug)]
pub(super) struct Receipt {
    id: String,
    key: PathBuf,
    raw: String,
    hash: String,
    ranges: Vec<(usize, usize)>,
    empty: bool,
    published: bool,
    preloaded: bool,
    body_hash: String,
}

impl FileViewTracker {
    pub(in crate::agent) fn revoke_views(&mut self) {
        self.receipts.clear();
    }

    // Reads without a numbered page still observe external changes.
    pub(in crate::agent) fn observe(&mut self, path: &Path, bytes: &[u8]) {
        if self.receipts.is_empty() {
            return;
        }
        let key = file_key(path);
        if self.receipts.iter().any(|r| r.key == key) {
            let hash = super::sha256_hex(bytes);
            self.receipts.retain(|r| r.key != key || r.hash == hash);
        }
    }

    pub(in crate::agent) fn invalidate(&mut self, key: &Path) {
        self.receipts.retain(|r| r.key != key);
    }

    // Only the outgoing projection loses IDs. Journal entries stay intact for
    // audit, and even expired IDs must disappear from later model requests.
    pub(in crate::agent) fn project_views(
        &mut self,
        messages: &mut [crate::provider::types::ChatMessage],
    ) {
        use crate::provider::types::ChatMessage;
        self.auto_lines = automatic();
        if self.auto_lines {
            let assignments = std::cell::LazyCell::new(|| {
                messages
                    .iter()
                    .filter_map(|msg| match msg {
                        ChatMessage::User { content, .. } => {
                            Some(super::sha256_hex(content.as_bytes()))
                        }
                        _ => None,
                    })
                    .collect::<std::collections::HashSet<_>>()
            });
            for r in &mut self.receipts {
                r.published = r.preloaded && assignments.contains(&r.body_hash);
            }
        }
        self.publish_views(messages);
        if automatic() {
            for msg in messages {
                if let ChatMessage::Tool {
                    tool_name,
                    content,
                    is_error: false,
                    ..
                } = msg
                    && tool_name == "read"
                    && let Some((line, _)) = content.split_once('\n')
                    && let Some((head, id)) = line
                        .strip_suffix(')')
                        .and_then(|s| s.rsplit_once(", view "))
                    && head.starts_with("File: ")
                    && valid_id(id)
                {
                    content.replace_range(head.len()..line.len() - 1, "");
                }
            }
        }
    }

    fn publish_views(&mut self, messages: &[crate::provider::types::ChatMessage]) {
        use crate::provider::types::ChatMessage;
        let mut pending: std::collections::HashMap<_, _> = self
            .receipts
            .iter_mut()
            .filter(|r| !r.published && !r.preloaded)
            .map(|r| (r.id.clone(), r))
            .collect();
        for msg in messages.iter().rev() {
            if pending.is_empty() {
                break;
            }
            let ChatMessage::Tool {
                tool_name,
                content,
                is_error: false,
                ..
            } = msg
            else {
                continue;
            };
            if tool_name == "read"
                && let Some((line, body)) = content.split_once('\n')
                && let Some((_, id)) = line
                    .strip_suffix(')')
                    .and_then(|s| s.rsplit_once(", view "))
                && let Some(r) = pending.remove(id)
            {
                r.published = super::sha256_hex(body.as_bytes()) == r.body_hash;
            }
        }
        self.receipts.retain(|r| r.published);
    }

    pub(in crate::agent) fn issue_view(
        &mut self,
        path: &Path,
        raw: &str,
        ranges: &[(usize, usize)],
        empty: bool,
        body: &str,
    ) -> String {
        if !enabled()
            || (!empty && ranges.is_empty())
            || raw.len() > 4096
            || raw.contains(['\n', '\r'])
        {
            return String::new();
        }
        let key = file_key(path);
        let Some(current) = self.views.get(&key) else {
            return String::new();
        };
        let id = format!("V{}", uuid::Uuid::new_v4().simple());
        if self.receipts.len() >= 256 {
            self.receipts.pop_front();
        }
        self.receipts.push_back(Receipt {
            id: id.clone(),
            key,
            raw: raw.to_owned(),
            hash: current.hash.clone(),
            ranges: ranges.to_vec(),
            empty,
            published: false,
            preloaded: false,
            body_hash: super::sha256_hex(body.as_bytes()),
        });
        format!(", view {id}")
    }

    pub(super) fn issue_preloaded(
        &mut self,
        key: PathBuf,
        hash: String,
        total_lines: usize,
        prompt_hash: &str,
    ) {
        if !automatic() {
            return;
        }
        if self.receipts.len() >= 256 {
            self.receipts.pop_front();
        }
        let empty = total_lines == 0;
        let ranges = if empty {
            Vec::new()
        } else {
            vec![(1, total_lines)]
        };
        self.receipts.push_back(Receipt {
            id: String::new(),
            key,
            raw: String::new(),
            hash,
            ranges,
            empty,
            published: false,
            preloaded: true,
            body_hash: prompt_hash.to_owned(),
        });
    }

    pub(in crate::agent) fn bind_lines(
        &self,
        path: &Path,
        raw: &str,
        id: Option<&str>,
        ops: &[EditOp],
    ) -> Result<FileView> {
        let key = file_key(path);
        let Some((r, current)) = self
            .receipts
            .iter()
            .rev()
            .find(|r| {
                r.published
                    && id.is_none_or(|id| r.id == id)
                    && (r.preloaded || r.raw == raw)
                    && r.key == key
                    && (id.is_some() || ops.iter().all(|op| r.covers(op)))
            })
            .zip(self.views.get(&key))
            .filter(|(r, v)| r.hash == v.hash)
        else {
            if id.is_none() {
                anyhow::bail!(
                    "No current read covers these lines. Read the range together and send a fresh edit."
                );
            }
            anyhow::bail!(
                "Unknown, expired or mismatched view. Read the target and send a fresh edit."
            );
        };
        for op in ops {
            let Some((start, end)) = line_range(op) else {
                anyhow::bail!("Use one line locator per view edit")
            };
            let seen = r.covers(op);
            ensure!(
                seen && current.covers(start, end),
                "Outside this view's complete lines. Read the target range and send a fresh edit."
            );
        }
        // Preserve the aggregate tracker for post-commit coverage propagation.
        Ok(current.clone())
    }
}

fn line_range(op: &EditOp) -> Option<(usize, usize)> {
    let start = op.start_line.filter(|&n| n > 0);
    let end = op.end_line.filter(|&n| n > 0);
    let before = op.before_line.filter(|&n| n > 0);
    let after = op.after_line.filter(|&n| n > 0);
    match (start, end, before, after) {
        (Some(n), end, None, None) => Some((n, end.unwrap_or(n))),
        (None, None, Some(n), None) => Some((n, n)),
        (None, None, None, Some(n)) => Some((n, n)),
        (None, None, None, None) if op.after_line == Some(0) => Some((1, 1)),
        _ => None,
    }
}

impl Receipt {
    fn covers(&self, op: &EditOp) -> bool {
        let Some((start, end)) = line_range(op) else {
            return false;
        };
        if self.empty {
            op.after_line == Some(0)
        } else {
            start > 0 && start <= end && self.ranges.iter().any(|&(a, b)| a <= start && end <= b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::types::ChatMessage;

    #[test]
    fn preloaded_lines_require_visible_assignment() {
        if !automatic() {
            return;
        }
        let mut tracker = FileViewTracker::default();
        let path = Path::new("a");
        let prompt = "--- a ---\nfirst\n";
        tracker.record_preloaded(
            path,
            b"first\n",
            &super::super::sha256_hex(prompt.as_bytes()),
        );
        tracker.project_views(&mut [ChatMessage::user(prompt)]);
        assert!(tracker.bind_lines(path, "a", None, &[]).is_ok());
        tracker.project_views(&mut [ChatMessage::user("--- a ---\n...")]);
        assert!(tracker.bind_lines(path, "a", None, &[]).is_err());
    }

    #[test]
    fn receipt_lifecycle() {
        let mut tracker = FileViewTracker::default();
        let path = Path::new("a");
        tracker.record_ranges(path, b"a\n", 1, &[(1, 1)], true);
        let issue =
            |t: &mut FileViewTracker| t.issue_view(path, "a", &[(1, 1)], false, "    1 | a\n");
        let tag = issue(&mut tracker);
        if !enabled() {
            assert!(tag.is_empty());
            return;
        }
        let id = tag.strip_prefix(", view ").unwrap();
        let valid = |t: &FileViewTracker| t.bind_lines(path, "a", Some(id), &[]).is_ok();
        let msg = |tag: &str, body: &str| ChatMessage::Tool {
            process: None,
            tool_name: "read".into(),
            tool_call_id: "read1".into(),
            content: format!("File: a (1 lines, showing 1..1{tag})\n{body}"),
            is_error: false,
            images: vec![],
        };
        assert!(!valid(&tracker));
        let truncated = issue(&mut tracker);
        tracker.publish_views(&[msg(&tag, "    1 | a\n"), msg(&truncated, "...")]);
        assert!(valid(&tracker));
        assert_eq!(tracker.receipts.len(), 1);
        assert!(!valid(&FileViewTracker::resume(&tracker.line_stamps())));
        tracker.retain_after_compaction(&[path.to_path_buf()].into());
        assert!(!valid(&tracker));
        assert!(tracker.snapshot(path).is_some());
        let first = issue(&mut tracker);
        for _ in 0..256 {
            issue(&mut tracker);
        }
        assert_eq!(tracker.receipts.len(), 256);
        assert!(!tracker.receipts.iter().any(|r| first.ends_with(&r.id)));
        tracker.clear();
        assert!(tracker.receipts.is_empty());
    }
}
