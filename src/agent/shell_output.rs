//! Raw, session-local shell and edit output. A fixed number of shared slots bound
//! retained disk use; UUID headers prevent stale references from reading reused slots.
use anyhow::{Context, Result, ensure};
use regex::{Regex, RegexBuilder};
use std::{
    borrow::Cow,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

pub(in crate::agent) const PREFIX: &str = "bash-output:";
pub(in crate::agent) const EDIT_PREFIX: &str = "edit-output:";
pub(in crate::agent) const TOOL_PREFIX: &str = "tool-output:";
const SLOTS: u8 = 32;
pub(in crate::agent) const LIMIT: u64 = 8 * 1024 * 1024;
const PAGE: usize = 8192;
const HEADER: u64 = 24;
const SEARCH_MAX_BYTES: usize = 12_000;
const MAX_SEARCH_LINE_CHARS: usize = 1_000;
const MAX_SEARCH_PATTERN_BYTES: usize = 1_024;
const MAX_SEARCH_CONTEXT_LINES: usize = 10;
// High bits of the length field identify archive kind; legacy bash archives
// have them clear. References cannot be retagged by changing their prefix.
const EDIT_FLAG: u64 = 1 << 63;
const TOOL_FLAG: u64 = 1 << 62;
const KIND_MASK: u64 = EDIT_FLAG | TOOL_FLAG;

#[derive(Clone, Copy)]
enum Kind {
    Bash,
    Edit,
    Tool,
}

impl Kind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Bash => PREFIX,
            Self::Edit => EDIT_PREFIX,
            Self::Tool => TOOL_PREFIX,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Bash => "bash output",
            Self::Edit => "edit output",
            Self::Tool => "tool output",
        }
    }

    fn flag(self) -> u64 {
        match self {
            Self::Bash => 0,
            Self::Edit => EDIT_FLAG,
            Self::Tool => TOOL_FLAG,
        }
    }
}

fn sidecar(session: &Path, suffix: &str) -> PathBuf {
    let mut path = session.as_os_str().to_os_string();
    path.push(suffix);
    path.into()
}

fn slot_path(session: &Path, slot: u8) -> PathBuf {
    sidecar(session, &format!(".bash-output-{slot:02}"))
}

static PUBLISH: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Only on acquiring the session writer lock, before any tools start.
pub(in crate::agent) fn clear_staging(session: &Path) {
    for slot in 0..SLOTS {
        let _ = fs::remove_file(sidecar(session, &format!(".bash-staging-{slot:02}")));
    }
}

/// Called with the session writer lock held, after deletion checks pass.
pub(in crate::agent) fn delete_archives(session: &Path) -> Result<()> {
    for slot in 0..SLOTS {
        for path in [
            slot_path(session, slot),
            sidecar(session, &format!(".bash-staging-{slot:02}")),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => {
                    return Err(e).with_context(|| format!("Cannot delete {}", path.display()));
                }
            }
        }
    }
    Ok(())
}

pub(super) struct Archive {
    staging: Option<PathBuf>,
    id: Uuid,
}

impl Drop for Archive {
    fn drop(&mut self) {
        if let Some(path) = self.staging.as_ref() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Archive {
    pub(super) fn create(session: &Path) -> Result<(Self, tokio::fs::File)> {
        let (archive, file) = Self::create_file(session)?;
        Ok((archive, tokio::fs::File::from_std(file)))
    }

    fn create_file(session: &Path) -> Result<(Self, fs::File)> {
        let id = Uuid::new_v4();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        // Fixed staging names also bound disk use after a hard crash. Unique
        // suffixes would leave an unbounded collection of orphaned spool files.
        let (staging, mut file) = (0..SLOTS)
            .find_map(|slot| {
                let path = sidecar(session, &format!(".bash-staging-{slot:02}"));
                options.open(&path).ok().map(|file| (path, file))
            })
            .context("No output archive staging slot available")?;
        let archive = Self {
            staging: Some(staging),
            id,
        };
        file.write_all(id.as_bytes())?;
        file.write_all(&0u64.to_le_bytes())?;
        Ok((archive, file))
    }

    pub(super) async fn append(
        file: &mut tokio::fs::File,
        block: &[u8],
        saved: u64,
    ) -> Result<usize> {
        let n = block.len().min((LIMIT - saved) as usize);
        if n > 0 {
            file.write_all(&block[..n]).await?;
            file.flush().await?;
        }
        Ok(n)
    }

    pub(super) fn publish(self, session: &Path, saved: u64) -> Result<String> {
        self.publish_as(session, saved, Kind::Bash)
    }

    fn publish_as(mut self, session: &Path, saved: u64, kind: Kind) -> Result<String> {
        ensure!(saved <= LIMIT, "Output archive length exceeds limit");
        let staging = self.staging.as_ref().expect("unpublished archive");
        let mut file = open_regular(staging, true)?;
        let mut id = [0; 16];
        file.read_exact(&mut id)?;
        ensure!(
            &id == self.id.as_bytes(),
            "Output staging file was replaced"
        );
        file.write_all(&(saved | kind.flag()).to_le_bytes())?;
        drop(file);
        let _guard = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
        // Other processes can race for a slot, but the UUID prevents a stale
        // reference from reading another command's output.
        let slot = (0..SLOTS)
            .min_by_key(|&slot| {
                fs::symlink_metadata(slot_path(session, slot))
                    .and_then(|m| m.modified())
                    .ok()
            })
            .expect("nonzero slot count");
        fs::rename(staging, slot_path(session, slot))?;
        // The name is now free; Drop must not unlink its next owner's file.
        self.staging = None;
        Ok(format!("{}{slot}:{}", kind.prefix(), self.id))
    }
}

/// Archive a bash check result under `bash-output:` so it matches shell recall.
pub(in crate::agent) fn save_bash(session: &Path, text: &str) -> Result<(String, usize)> {
    save_text_as(session, text, Kind::Bash)
}

/// Archive an edit result up to the same limit as a shell stream, without
/// retaining a partial UTF-8 character at the end of an oversized result.
pub(super) fn save_edit(session: &Path, text: &str) -> Result<(String, usize)> {
    save_text_as(session, text, Kind::Edit)
}

/// Archive an external tool (MCP / script) output for `history_ref` recall.
pub(super) fn save_tool_output(session: &Path, text: &str) -> Result<(String, usize)> {
    save_text_as(session, text, Kind::Tool)
}

fn save_text_as(session: &Path, text: &str, kind: Kind) -> Result<(String, usize)> {
    let saved = text.floor_char_boundary(LIMIT as usize);
    let (archive, mut file) = Archive::create_file(session)?;
    file.write_all(&text.as_bytes()[..saved])?;
    drop(file);
    Ok((archive.publish_as(session, saved as u64, kind)?, saved))
}

fn open_verified_archive(session: &Path, reference: &str) -> Result<(fs::File, u64, &'static str)> {
    let (kind, rest) = [Kind::Bash, Kind::Edit, Kind::Tool]
        .into_iter()
        .find_map(|kind| {
            reference
                .strip_prefix(kind.prefix())
                .map(|rest| (kind, rest))
        })
        .context("Invalid output archive reference")?;
    let label = kind.label();
    let (slot, id) = rest
        .split_once(':')
        .with_context(|| format!("Invalid {label} reference"))?;
    let slot: u8 = slot.parse()?;
    ensure!(slot < SLOTS, "Invalid {label} slot");
    let id = Uuid::parse_str(id)?;
    let path = slot_path(session, slot);
    let unavailable = match kind {
        Kind::Bash => "Bash output is unavailable in this session (missing or expired)",
        Kind::Edit => "Edit output is unavailable in this session (missing or expired)",
        Kind::Tool => "Tool output is unavailable in this session (missing or expired)",
    };
    let mut file = open_regular(&path, false).context(unavailable)?;
    let mut header = [0; HEADER as usize];
    file.read_exact(&mut header).context(unavailable)?;
    let stored = u64::from_le_bytes(header[16..].try_into()?);
    ensure!(
        &header[..16] == id.as_bytes() && stored & KIND_MASK == kind.flag(),
        "{unavailable}"
    );
    Ok((file, stored & !KIND_MASK, label))
}

pub(in crate::agent) fn read_page(session: &Path, reference: &str, offset: u64) -> Result<String> {
    let (file, len, label) = open_verified_archive(session, reference)?;
    read_content(file, len, offset, label)
}

pub(in crate::agent) struct SearchResult {
    pub match_count: usize,
    pub shown_matches: usize,
    pub next_offset: Option<usize>,
    pub body: String,
}

struct LineSpan<'a> {
    line_no: usize,
    start_offset: usize,
    text: Cow<'a, str>,
}

fn compile_search_regex(pattern: &str) -> Result<Regex> {
    ensure!(
        pattern.len() <= MAX_SEARCH_PATTERN_BYTES,
        "Search pattern too long (max {MAX_SEARCH_PATTERN_BYTES} bytes)"
    );
    match RegexBuilder::new(pattern).size_limit(1 << 20).build() {
        Ok(re) => Ok(re),
        Err(_) => RegexBuilder::new(&regex::escape(pattern))
            .size_limit(1 << 20)
            .build()
            .context("Invalid search pattern"),
    }
}

fn clip_search_line(line: &str, matcher: Option<&Regex>) -> String {
    let total_chars = line.chars().count();
    if total_chars <= MAX_SEARCH_LINE_CHARS {
        return line.to_owned();
    }
    let Some(re) = matcher else {
        let head: String = line.chars().take(MAX_SEARCH_LINE_CHARS).collect();
        return format!("{head}...");
    };
    let Some(m) = re.find(line) else {
        let head: String = line.chars().take(MAX_SEARCH_LINE_CHARS).collect();
        return format!("{head}...");
    };
    let match_start_char = line[..m.start()].chars().count();
    let match_end_char = match_start_char + line[m.start()..m.end()].chars().count();
    let match_len = match_end_char.saturating_sub(match_start_char);
    let pad = MAX_SEARCH_LINE_CHARS.saturating_sub(match_len) / 2;
    let mut start = match_start_char.saturating_sub(pad);
    let end = (start + MAX_SEARCH_LINE_CHARS).min(total_chars);
    if end - start < MAX_SEARCH_LINE_CHARS {
        start = end.saturating_sub(MAX_SEARCH_LINE_CHARS);
    }
    let slice: String = line.chars().skip(start).take(end - start).collect();
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    out.push_str(&slice);
    if end < total_chars {
        out.push_str("...");
    }
    out
}

fn search_line_spans(
    lines: &[LineSpan<'_>],
    re: &Regex,
    unit_is_bytes: bool,
    context: usize,
) -> SearchResult {
    let match_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| re.is_match(line.text.as_ref()).then_some(idx))
        .collect();
    if match_indices.is_empty() {
        return SearchResult {
            match_count: 0,
            shown_matches: 0,
            next_offset: None,
            body: String::new(),
        };
    }

    let ctx = context.min(MAX_SEARCH_CONTEXT_LINES);
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for &idx in &match_indices {
        let start = idx.saturating_sub(ctx);
        let end = (idx + ctx + 1).min(lines.len());
        if let Some(last) = hunks.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            hunks.push((start, end));
        }
    }

    let is_match = {
        let mut flags = vec![false; lines.len()];
        for &idx in &match_indices {
            flags[idx] = true;
        }
        flags
    };
    let unit = if unit_is_bytes { "byte" } else { "char" };
    let mut body = String::new();
    let mut shown_matches = 0usize;
    let mut next_offset = None;

    'outer: for (hstart, hend) in hunks {
        let mut hunk_header = String::new();
        if !body.is_empty() {
            hunk_header.push_str("--\n");
        }
        hunk_header.push_str(&format!("@@ {unit} {} @@\n", lines[hstart].start_offset));
        let mut header_emitted = false;
        for idx in hstart..hend {
            let line_is_match = is_match[idx];
            let sep = if line_is_match { ':' } else { '-' };
            let clipped = clip_search_line(lines[idx].text.as_ref(), line_is_match.then_some(re));
            let rendered = format!("{:>6}{sep} {clipped}\n", lines[idx].line_no);
            let extra = if header_emitted { 0 } else { hunk_header.len() };
            if shown_matches > 0 && body.len() + extra + rendered.len() > SEARCH_MAX_BYTES {
                next_offset = match_indices
                    .iter()
                    .copied()
                    .find(|&m_idx| m_idx >= idx)
                    .map(|m_idx| lines[m_idx].start_offset);
                break 'outer;
            }
            if !header_emitted {
                if shown_matches == 0 && !line_is_match && rendered.len() > SEARCH_MAX_BYTES / 2 {
                    continue;
                }
                body.push_str(&hunk_header);
                header_emitted = true;
            }
            body.push_str(&rendered);
            if line_is_match {
                shown_matches += 1;
            }
        }
    }

    SearchResult {
        match_count: match_indices.len(),
        shown_matches,
        next_offset,
        body,
    }
}

pub(in crate::agent) fn search_text_lines(
    text: &str,
    pattern: &str,
    base_offset: usize,
    unit_is_bytes: bool,
    context: usize,
) -> Result<SearchResult> {
    let re = compile_search_regex(pattern)?;
    let mut lines = Vec::new();
    let mut byte_pos = 0usize;
    let mut char_pos = 0usize;
    for (line_no, chunk) in (1usize..).zip(text.split_inclusive('\n')) {
        let stripped = chunk
            .strip_suffix('\n')
            .unwrap_or(chunk)
            .strip_suffix('\r')
            .unwrap_or_else(|| chunk.strip_suffix('\n').unwrap_or(chunk));
        let start_offset = base_offset + if unit_is_bytes { byte_pos } else { char_pos };
        lines.push(LineSpan {
            line_no,
            start_offset,
            text: Cow::Borrowed(stripped),
        });
        byte_pos += chunk.len();
        char_pos += chunk.chars().count();
    }
    Ok(search_line_spans(&lines, &re, unit_is_bytes, context))
}

pub(in crate::agent) fn search_archive(
    session: &Path,
    reference: &str,
    pattern: &str,
    offset: u64,
    context: usize,
) -> Result<String> {
    let (mut file, len, label) = open_verified_archive(session, reference)?;
    ensure!(
        len <= LIMIT && offset <= len,
        "Invalid {label} byte offset (saved length: {len})"
    );
    let re = compile_search_regex(pattern)?;
    file.seek(SeekFrom::Start(HEADER + offset))?;
    let mut bytes = vec![0; (len - offset) as usize];
    file.read_exact(&mut bytes)
        .with_context(|| format!("Archived {label} was truncated"))?;
    let result = if let Ok(text) = std::str::from_utf8(&bytes) {
        search_text_lines(text, pattern, offset as usize, true, context)?
    } else {
        let mut lines = Vec::new();
        let mut pos = 0usize;
        for (line_no, chunk) in (1usize..).zip(bytes.split_inclusive(|&b| b == b'\n')) {
            let trimmed = chunk
                .strip_suffix(b"\n")
                .unwrap_or(chunk)
                .strip_suffix(b"\r")
                .unwrap_or_else(|| chunk.strip_suffix(b"\n").unwrap_or(chunk));
            lines.push(LineSpan {
                line_no,
                start_offset: offset as usize + pos,
                text: String::from_utf8_lossy(trimmed),
            });
            pos += chunk.len();
        }
        search_line_spans(&lines, &re, true, context)
    };
    if result.match_count == 0 {
        return Ok(format!(
            "[{label} search {pattern:?} in bytes {offset}..{len}/{len}: 0 matches]"
        ));
    }
    let header = if let Some(next) = result.next_offset {
        format!(
            "[{label} search {pattern:?} in bytes {offset}..{len}/{len}: showing {} of {} matching line(s); call history_ref with offset={next} and same pattern for more]",
            result.shown_matches, result.match_count
        )
    } else {
        format!(
            "[{label} search {pattern:?} in bytes {offset}..{len}/{len}: {} matching line(s)]",
            result.match_count
        )
    };
    Ok(format!("{header}\n{}", result.body))
}

fn open_regular(path: &Path, write: bool) -> Result<fs::File> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "Not a regular output file"
    );
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_file(), "Not a regular output file");
    Ok(file)
}

fn read_content(mut file: fs::File, len: u64, offset: u64, label: &str) -> Result<String> {
    ensure!(
        len <= LIMIT && offset <= len,
        "Invalid {label} byte offset (saved length: {len})"
    );
    file.seek(SeekFrom::Start(HEADER + offset))?;
    let mut bytes = vec![0; (len - offset).min(PAGE as u64) as usize];
    file.read_exact(&mut bytes)
        .with_context(|| format!("Archived {label} was truncated"))?;
    let encoding = match std::str::from_utf8(&bytes) {
        Ok(_) => "utf-8",
        Err(error)
            if error.error_len().is_none()
                && error.valid_up_to() > 0
                && offset + (bytes.len() as u64) < len =>
        {
            bytes.truncate(error.valid_up_to());
            "utf-8"
        }
        Err(_) => "base64",
    };
    let next = offset + bytes.len() as u64;
    let body = if encoding == "utf-8" {
        String::from_utf8(bytes)?
    } else {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    };
    let more = if next < len {
        format!("; call history_ref with offset={next} for more")
    } else {
        String::new()
    };
    Ok(format!(
        "[{label} bytes {offset}..{next}/{len}; encoding={encoding}{more}]\n{body}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_references_are_session_and_kind_bound_and_deleted_with_bash_archives() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let another_session = dir.path().join("another.jsonl");
        let (id, saved) = save_edit(&session, "界").unwrap();
        let suffix = id.strip_prefix(EDIT_PREFIX).unwrap();
        assert_eq!(saved, 3);
        assert!(read_page(&another_session, &id, 0).is_err());
        assert!(read_page(&session, &format!("{PREFIX}{suffix}"), 0).is_err());
        assert!(read_page(&session, &format!("{EDIT_PREFIX}32:{}", Uuid::new_v4()), 0).is_err());
        delete_archives(&session).unwrap();
        assert!(read_page(&session, &id, 0).is_err());
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn edit_recall_does_not_follow_slot_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let (id, _) = save_edit(&session, "界").unwrap();
        let path = slot_path(&session, 0);
        let other = dir.path().join("other");
        fs::rename(&path, &other).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(read_page(&session, &id, 0).is_err());
    }

    #[tokio::test]
    async fn archive_keeps_only_the_prefix_at_its_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let (archive, mut writer) = Archive::create(&session).unwrap();
        let block = [b'x'; PAGE];
        let mut saved = 0;
        writer.set_len(HEADER + LIMIT - PAGE as u64).await.unwrap();
        tokio::io::AsyncSeekExt::seek(&mut writer, SeekFrom::End(0))
            .await
            .unwrap();
        saved += LIMIT - PAGE as u64;
        saved += Archive::append(&mut writer, &block[..PAGE - 1], saved)
            .await
            .unwrap() as u64;
        assert_eq!(
            Archive::append(&mut writer, b"!lost", saved).await.unwrap(),
            1
        );
        drop(writer);
        let reference = archive.publish(&session, LIMIT).unwrap();
        assert!(
            read_page(&session, &reference, LIMIT - 1)
                .unwrap()
                .ends_with("\n!")
        );
        assert!(read_page(&session, &reference, LIMIT + 1).is_err());
    }

    #[tokio::test]
    async fn pages_preserve_utf8_boundaries_and_binary_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("first.jsonl");
        let (archive, mut writer) = Archive::create(&session).unwrap();
        let mut bytes = vec![b'x'; PAGE - 1];
        bytes.extend_from_slice("界".as_bytes());
        bytes.resize(2 * PAGE - 1, b'y');
        bytes.extend([0xff, 0x00]);
        let saved = Archive::append(&mut writer, &bytes, 0).await.unwrap();
        drop(writer);
        let id = archive.publish(&session, saved as u64).unwrap();
        let first = read_page(&session, &id, 0).unwrap();
        assert!(first.contains(&format!("offset={}", PAGE - 1)));
        assert_eq!(first.split_once('\n').unwrap().1, "x".repeat(PAGE - 1));
        assert!(
            read_page(&session, &id, (PAGE - 1) as u64)
                .unwrap()
                .contains("\n界")
        );
        assert!(
            read_page(&session, &id, (2 * PAGE - 1) as u64)
                .unwrap()
                .ends_with("\n/wA=")
        );
        assert!(read_page(&dir.path().join("second.jsonl"), &id, 0).is_err());
        assert!(read_page(&session, &format!("{PREFIX}0:{}", Uuid::new_v4()), 0).is_err());
    }

    #[test]
    fn save_bash_and_search_archive_handle_regex_literal_pagination_and_long_lines() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let content = [
            "line one",
            "line two",
            "FAILED tests/foo.py::test_alpha",
            "detail alpha",
            "spacer",
            "FAILED tests/bar.py::test_beta",
            "tail line",
        ]
        .join("\n");
        let (id, saved) = save_bash(&session, &content).unwrap();
        assert!(id.starts_with(PREFIX));
        assert_eq!(saved, content.len());
        assert!(
            read_page(&session, &id, 0)
                .unwrap()
                .contains("FAILED tests/foo.py")
        );

        let hit = search_archive(&session, &id, r"FAILED.*test_\w+", 0, 1).unwrap();
        assert!(hit.contains("2 matching line(s)"), "{hit}");
        assert!(
            hit.contains("test_alpha") && hit.contains("test_beta"),
            "{hit}"
        );
        assert!(hit.contains("detail alpha"), "{hit}");

        let miss = search_archive(&session, &id, "NO_SUCH_NEEDLE", 0, 2).unwrap();
        assert!(miss.contains("0 matches"), "{miss}");

        let (lit_id, _) = save_bash(&session, "prefix\n[unclosed bracket match\nsuffix\n").unwrap();
        let lit = search_archive(&session, &lit_id, "[unclosed", 0, 0).unwrap();
        assert!(lit.contains("1 matching line(s)"), "{lit}");
        assert!(lit.contains("[unclosed bracket match"), "{lit}");

        let mut big = String::new();
        for i in 0..40 {
            big.push_str(&format!("MATCH_{i:02} {}\n", "x".repeat(600)));
        }
        let (big_id, _) = save_bash(&session, &big).unwrap();
        let p1 = search_archive(&session, &big_id, "MATCH_", 0, 0).unwrap();
        assert!(
            p1.contains("showing ") && p1.contains(" of 40 matching line(s)"),
            "{p1}"
        );
        let next_off: u64 = p1
            .split("offset=")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(next_off > 0);
        let p2 = search_archive(&session, &big_id, "MATCH_", next_off, 0).unwrap();
        assert!(!p2.contains("MATCH_00"), "{p2}");
        assert!(p2.contains("MATCH_39") || p2.contains("offset="), "{p2}");

        let long_line = format!("{}NEEDLE{}", "a".repeat(2000), "b".repeat(2000));
        let (long_id, _) = save_bash(&session, &long_line).unwrap();
        let long_hit = search_archive(&session, &long_id, "NEEDLE", 0, 0).unwrap();
        assert!(
            long_hit.contains("NEEDLE") && long_hit.contains("..."),
            "{long_hit}"
        );
        assert!(long_hit.len() < 2000, "{}", long_hit.len());
    }
}
