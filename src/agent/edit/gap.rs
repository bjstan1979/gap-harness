//! A short gap in a partially read range can be shown with the rejected draft.
//! Only the subsequent model call may act on that extra context.
use super::{FileView, FileViewTracker, file_key};
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug)]
pub(in crate::agent) struct ReadGap {
    hash: String,
    start: usize,
    end: usize,
    excerpt: String,
}

impl std::fmt::Display for ReadGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Unread or truncated lines in {}..={}",
            self.start, self.end
        )
    }
}
impl std::error::Error for ReadGap {}

impl ReadGap {
    pub(super) fn new(view: &FileView, lines: &[String], start: usize, end: usize) -> Option<Self> {
        // Only bridge a single small hole in a range already partially seen.
        let mut cursor = start;
        for &(lo, hi) in &view.ranges {
            if lo > cursor {
                break;
            }
            cursor = cursor.max(hi + 1);
        }
        let stop = view
            .ranges
            .iter()
            .find(|&&(lo, _)| lo > cursor)
            .map_or(end, |&(lo, _)| end.min(lo - 1));
        if stop < cursor
            || stop - cursor >= 8
            || (cursor == start && stop == end)
            || (stop < end && !view.covers(stop + 1, end))
        {
            return None;
        }
        let mut excerpt = String::new();
        for n in cursor..=stop {
            let line = &lines[n - 1];
            if excerpt.len() + line.len() > 1600 {
                return None;
            }
            excerpt.push_str(&format!("{n:>5} | {line}\n"));
        }
        Some(Self {
            hash: view.hash.clone(),
            start: cursor,
            end: stop,
            excerpt,
        })
    }

    pub(super) fn include(&self, view: &mut FileView) {
        view.ranges.push((self.start, self.end));
        view.merge_coverage();
    }

    pub(in crate::agent) fn publish(&self, path: &Path, views: &Mutex<FileViewTracker>) {
        let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(view) = guard.views.get_mut(&file_key(path))
            && view.hash == self.hash
            && !view.full
        {
            self.include(view);
        }
    }

    pub(in crate::agent) fn report(
        error: anyhow::Error,
        path: &Path,
        pending: &mut Vec<(std::path::PathBuf, Self)>,
    ) -> String {
        if let Some(problems) = error.downcast_ref::<super::plan::Problems>()
            && problems.0.iter().any(|(_, e)| e.is::<Self>())
        {
            let problems = error.downcast::<super::plan::Problems>().unwrap();
            return problems
                .0
                .into_iter()
                .map(|(op, err)| {
                    let text = if err.is::<Self>() {
                        Self::report(err, path, pending)
                    } else {
                        super::truncate_utf8_bytes(&err.to_string(), 1200).to_owned()
                    };
                    format!("[op {op}] {text}")
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        match error.downcast::<Self>() {
            Ok(gap) => {
                let text = format!(
                    "Missing lines supplied from {}. Review before retrying.\n{}",
                    path.display(),
                    gap.excerpt
                );
                pending.push((path.to_owned(), gap));
                text
            }
            Err(err) => err.to_string(),
        }
    }
}

// A clean cancellation can leave a complete read in the live conversation
// without a completion stamp. Recover only numbered line authority, never
// whole-file rewrite permission. plan_edits still checks the exact byte hash.
impl FileViewTracker {
    pub(in crate::agent) fn cancelled_reads(
        cwd: &Path,
        entries: &[crate::agent::session::SessionEntry],
    ) -> Self {
        use crate::agent::session::SessionPayload;
        use crate::provider::types::ChatMessage;
        let mut tracker = Self::default();
        let mut seen = std::collections::HashSet::new();
        for (index, entry) in entries.iter().enumerate().rev().skip(1) {
            let message = match &entry.payload {
                SessionPayload::Run { .. } | SessionPayload::Compaction { .. } => break,
                SessionPayload::Message { message } => message,
                _ => continue,
            };
            if matches!(message, ChatMessage::User { .. }) {
                break;
            }
            let ChatMessage::Tool {
                tool_name,
                tool_call_id,
                content,
                is_error: false,
                ..
            } = message
            else {
                continue;
            };
            if tool_name != "read" {
                continue;
            }
            let Some((path, body)) = content
                .strip_prefix("File: ")
                .and_then(|s| s.split_once('\n'))
            else {
                continue;
            };
            let Some((raw, header)) = path.rsplit_once(" (") else {
                continue;
            };
            if !crate::agent::session::receipt_args(&entries[..index], tool_name, tool_call_id)
                .is_some_and(|args| args["path"] == raw)
            {
                continue;
            }
            let path = crate::agent::tools::resolve_path(cwd, raw);
            if !seen.insert(path.clone()) {
                continue;
            }
            if seen.len() > super::MAX_LINE_STAMPS {
                break;
            }
            // Reconstruct the exact bytes described by the read receipt.
            // Mixed endings lose per-line information, so require a fresh read.
            // Partial pages, images, outlines and truncated lines are ineligible.
            let total = body.lines().count();
            if total == 0 || body.contains("… [line truncated:") || !body.ends_with('\n') {
                continue;
            }
            let Some(tags) = header
                .strip_prefix(&format!("{total} lines, showing 1..{total}"))
                .and_then(|s| s.strip_suffix(')'))
            else {
                continue;
            };
            let mut source = String::with_capacity(body.len());
            let tags = if let Some(rest) = tags.strip_prefix(", BOM") {
                source.push('\u{feff}');
                rest
            } else {
                tags
            };
            let (eol, tags) = match tags.strip_prefix(", CRLF") {
                Some(rest) => ("\r\n", rest),
                None => ("\n", tags),
            };
            let final_newline = match tags {
                "" => true,
                ", no final newline" => false,
                _ => continue,
            };
            for (i, line) in body.lines().enumerate() {
                let Some(text) = line.strip_prefix(&format!("{:>5} | ", i + 1)) else {
                    source.clear();
                    break;
                };
                source.push_str(text);
                if i + 1 < total || final_newline {
                    source.push_str(eol);
                }
            }
            if !source.is_empty() {
                tracker
                    .views
                    .entry(file_key(&path))
                    .or_insert_with(|| FileView {
                        hash: super::sha256_hex(source.as_bytes()),
                        full: false,
                        read_full: false,
                        created_in_session: false,
                        ranges: vec![(1, total)],
                    });
            }
        }
        tracker
    }
}
