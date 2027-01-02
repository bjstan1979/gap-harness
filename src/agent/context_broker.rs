//! Worktree-safe Context Broker and shared task contract injection.
//!
//! Records workspace files read by the parent agent so spawned subagents
//! automatically inherit high-value shared context (e.g. specs, configs,
//! schemas, scaffolds) without wasting 2-3 cold turns re-discovering them.
//!
//! Critical invariant: before injecting any parent-read file into a child's
//! prompt, the broker verifies the on-disk content hash inside the child's
//! `run_cwd` matches what the parent read. If an isolated git worktree has a
//! different revision than uncommitted parent edits, the stale parent copy is
//! skipped (or read fresh from `run_cwd` when explicitly requested), preventing
//! cross-worktree hallucinations.

mod observations;
use crate::agent::shell::truncate_middle;
use crate::agent::tools::resolve_path;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_CACHED_FILES: usize = 32;
const MAX_CACHED_FILE_BYTES: usize = 36_000;
const MAX_AUTO_INHERIT_FILES: usize = 8;
const MAX_PROMPT_REF_BYTES: usize = 16_000;
const MAX_CONTEXT_FILE_CHARS: usize = 12_000;
const MAX_CONTEXT_TOTAL_CHARS: usize = 30_000;
const MAX_AUTO_CONTEXT_CHARS: usize = 20_000;
const MAX_UPSTREAM_CHARS: usize = 10_000;

#[derive(Debug, Clone)]
struct CachedFile {
    rel_path: String,
    hash: u64,
    content: String,
    seq: u64,
}

#[derive(Debug, Clone)]
pub struct UpstreamArtifact {
    pub unit_name: String,
    pub status: String,
    pub changed_files: Vec<String>,
    pub outlines: Option<Value>,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct PreloadedCapsule {
    pub prompt: String,
    pub inherited_files: Vec<String>,
    /// Verified untruncated files pre-loaded from `run_cwd` so the child's
    /// `FileViewTracker` starts pre-warmed (no false "unread overwrite" notes
    /// and immediate line-range `edit` support without wasting a re-read turn).
    pub full_disk_views: Vec<(PathBuf, Vec<u8>)>,
}

#[derive(Debug, Default)]
struct ContextBrokerInner {
    seq: u64,
    files: HashMap<String, CachedFile>,
}

/// Shared handle to the parent session's read-context cache.
#[derive(Clone, Default, Debug)]
pub struct ContextBroker {
    inner: Arc<Mutex<ContextBrokerInner>>,
    observations: Arc<[observations::Fact]>,
    origin: PathBuf,
}

impl ContextBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn for_delegation(
        &self,
        entries: &[super::session::SessionEntry],
        cwd: &Path,
    ) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            origin: cwd.to_owned(),
            observations: observations::collect(entries).into(),
        }
    }

    /// Record a UTF-8 file read by the parent agent inside `workspace_root`.
    /// Silently ignores files outside the workspace, binary content, or files
    /// larger than `MAX_CACHED_FILE_BYTES`.
    pub fn record_read(&self, workspace_root: &Path, abs_path: &Path, bytes: &[u8]) {
        if bytes.is_empty() || bytes.len() > MAX_CACHED_FILE_BYTES || bytes.contains(&0) {
            return;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            return;
        };
        let Some(rel_path) = normalize_workspace_rel(workspace_root, abs_path) else {
            return;
        };
        let hash = fnv1a64(bytes);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.seq = g.seq.saturating_add(1);
        let seq = g.seq;
        g.files.insert(
            rel_path.clone(),
            CachedFile {
                rel_path,
                hash,
                content: text.strip_prefix('\u{feff}').unwrap_or(text).to_owned(),
                seq,
            },
        );
        if g.files.len() > MAX_CACHED_FILES {
            if let Some(oldest_key) = g
                .files
                .values()
                .min_by_key(|f| f.seq)
                .map(|f| f.rel_path.clone())
            {
                g.files.remove(&oldest_key);
            }
        }
    }

    /// Build a complete, worktree-consistent prompt envelope combining:
    /// 1. Optional `<shared_contract>` (versioned cross-unit conventions/requirements)
    /// 2. `<context_files>` (explicit `context_files` + auto-inherited parent-read files
    ///    verified byte-for-byte against `run_cwd`)
    /// 3. Optional `<upstream_artifacts>` (completed upstream DAG units' outputs & outlines)
    #[allow(clippy::too_many_arguments)]
    pub fn compose_subagent_prompt(
        &self,
        raw_prompt: &str,
        parent_request: &str,
        explicit_context_files: &[String],
        auto_context: bool,
        contract: Option<&Value>,
        upstream: &[UpstreamArtifact],
        run_cwd: &Path,
        fallback_parent_cwd: &Path,
        is_worktree: bool,
    ) -> PreloadedCapsule {
        let mut blocks = vec![format!(
            "<workspace>\nRelative paths start at cwd: {:?}\nTop level: {}\n</workspace>",
            run_cwd,
            super::fs_tools::top_level(run_cwd)
        )];

        if let Some(contract_val) = contract {
            let formatted = format_contract(contract_val);
            if !formatted.trim().is_empty() {
                blocks.push(format!(
                    "<shared_contract>\nShared task contract (all sibling units follow this verbatim):\n{formatted}\n</shared_contract>"
                ));
            }
        }

        let mut sections: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut inherited_names: Vec<String> = Vec::new();
        let mut full_disk_views: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        let mut total_chars = 0usize;

        // 1. Explicit context_files are loaded first, fresh from `run_cwd`
        // (or fallback_parent_cwd for non-worktree explore) so worktree truth is respected.
        for raw in explicit_context_files {
            let norm = raw.trim().replace('\\', "/");
            if norm.is_empty() || !seen.insert(norm.clone()) {
                continue;
            }
            let mut candidate = resolve_path(run_cwd, raw);
            if !candidate.exists() && !is_worktree {
                candidate = resolve_path(fallback_parent_cwd, raw);
            }
            if let Some(rel) = normalize_workspace_rel(run_cwd, &candidate)
                && rel != norm
                && !seen.insert(rel)
            {
                continue;
            }
            if total_chars >= MAX_CONTEXT_TOTAL_CHARS {
                sections.push(format!(
                    "--- {norm} (not loaded: context budget exhausted) ---"
                ));
                continue;
            }
            let disk_bytes = match std::fs::read(&candidate) {
                Ok(bytes) => bytes,
                Err(err) => {
                    let reason = if err.kind() == std::io::ErrorKind::NotFound {
                        "missing"
                    } else {
                        "unreadable"
                    };
                    sections.push(format!("--- {norm} (not loaded: {reason}) ---"));
                    continue;
                }
            };
            let Some(raw_text) = std::str::from_utf8(&disk_bytes)
                .ok()
                .filter(|text| !text.contains('\0'))
            else {
                sections.push(format!(
                    "--- {norm} (not loaded: not a UTF-8 text file) ---"
                ));
                continue;
            };
            let clean = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);
            let budget = (MAX_CONTEXT_TOTAL_CHARS - total_chars).min(MAX_CONTEXT_FILE_CHARS);
            let snippet = truncate_middle(clean, budget);
            if snippet == clean {
                full_disk_views.push((candidate, disk_bytes));
            }
            total_chars += snippet.chars().count();
            sections.push(format!("--- {norm} ---\n{snippet}"));
        }

        // 2. Auto-inherit parent-read files verified against `run_cwd` bytes.
        let candidates = if auto_context {
            self.ranked_candidates(raw_prompt, parent_request)
        } else {
            Vec::new()
        };
        let mut auto_chars = 0usize;
        let mut auto_count = 0usize;
        for cached in candidates {
            if auto_count >= MAX_AUTO_INHERIT_FILES
                || auto_chars >= MAX_AUTO_CONTEXT_CHARS
                || total_chars >= MAX_CONTEXT_TOTAL_CHARS
            {
                break;
            }
            if seen.contains(&cached.rel_path) {
                continue;
            }
            let target = run_cwd.join(&cached.rel_path);
            let Ok(disk_bytes) = std::fs::read(&target) else {
                continue;
            };
            // Consistency check: only inject cached parent read if the child's
            // filesystem has the exact same bytes (no uncommitted parent drift).
            if fnv1a64(&disk_bytes) != cached.hash {
                continue;
            }
            let budget = (MAX_CONTEXT_TOTAL_CHARS - total_chars)
                .min(MAX_AUTO_CONTEXT_CHARS - auto_chars)
                .min(MAX_CONTEXT_FILE_CHARS);
            if budget < 200 {
                break;
            }
            let snippet = truncate_middle(&cached.content, budget);
            if snippet == cached.content {
                full_disk_views.push((target, disk_bytes));
            }
            let used = snippet.chars().count();
            total_chars += used;
            auto_chars += used;
            auto_count += 1;
            seen.insert(cached.rel_path.clone());
            inherited_names.push(cached.rel_path.clone());
            sections.push(format!(
                "--- {} (inherited) ---\n{snippet}",
                cached.rel_path
            ));
        }

        // 3. Auto-preload small existing workspace files explicitly referenced in the
        // worker prompt directly from `run_cwd` (100% worktree-consistent, zero extra
        // discovery turns even when parent inspected files via shell or skipped context_files).
        let referenced = if auto_context {
            extract_prompt_referenced_files(raw_prompt, run_cwd)
        } else {
            Vec::new()
        };
        for rel in referenced {
            if auto_count >= MAX_AUTO_INHERIT_FILES
                || auto_chars >= MAX_AUTO_CONTEXT_CHARS
                || total_chars >= MAX_CONTEXT_TOTAL_CHARS
            {
                break;
            }
            if !seen.insert(rel.clone()) {
                continue;
            }
            let target = run_cwd.join(&rel);
            let Ok(meta) = std::fs::metadata(&target) else {
                continue;
            };
            if !meta.is_file() || meta.len() == 0 || meta.len() as usize > MAX_PROMPT_REF_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&target) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let budget = (MAX_CONTEXT_TOTAL_CHARS - total_chars)
                .min(MAX_AUTO_CONTEXT_CHARS - auto_chars)
                .min(MAX_CONTEXT_FILE_CHARS);
            if budget < 200 {
                break;
            }
            let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
            let snippet = truncate_middle(clean, budget);
            if snippet == clean {
                full_disk_views.push((target, bytes));
            }
            let used = snippet.chars().count();
            total_chars += used;
            auto_chars += used;
            auto_count += 1;
            inherited_names.push(rel.clone());
            sections.push(format!("--- {rel} (referenced) ---\n{snippet}"));
        }

        if !sections.is_empty() {
            blocks.push(format!(
                "<context_files>\nPre-loaded context files and any explicit requests that could not be loaded:\n\n{}\n</context_files>",
                sections.join("\n\n")
            ));
        }

        if auto_context
            && !is_worktree
            && run_cwd == self.origin
            && let Some(block) = observations::select(
                &self.observations,
                raw_prompt,
                MAX_CONTEXT_TOTAL_CHARS
                    .saturating_sub(total_chars)
                    .min(MAX_AUTO_CONTEXT_CHARS.saturating_sub(auto_chars)),
            )
        {
            blocks.push(block);
        }

        if !upstream.is_empty() {
            let mut up_parts = Vec::new();
            let mut up_chars = 0usize;
            let mut skipped_units: Vec<&str> = Vec::new();
            for art in upstream {
                if up_chars >= MAX_UPSTREAM_CHARS {
                    skipped_units.push(art.unit_name.as_str());
                    continue;
                }
                let mut part = format!(
                    "### Upstream unit '{}' (status: {})",
                    art.unit_name, art.status
                );
                if !art.changed_files.is_empty() {
                    part.push_str(&format!("\nMerged files: {}", art.changed_files.join(", ")));
                }
                if !art.summary.trim().is_empty() {
                    let s = truncate_middle(art.summary.trim(), 1_200);
                    part.push_str(&format!("\nSummary: {s}"));
                }
                if let Some(Value::Object(map)) = &art.outlines {
                    for (file, outline_v) in map {
                        if let Some(outline) = outline_v.as_str() {
                            let clipped = truncate_middle(outline, 900);
                            part.push_str(&format!("\nOutline of {file}:\n{clipped}"));
                        }
                    }
                }
                let clipped_part = truncate_middle(&part, MAX_UPSTREAM_CHARS - up_chars);
                up_chars += clipped_part.chars().count();
                up_parts.push(clipped_part);
            }
            if !skipped_units.is_empty() {
                up_parts.push(format!(
                    "[upstream_artifacts truncated: skipped {} additional unit(s): {}; inspect merged files directly if needed]",
                    skipped_units.len(),
                    skipped_units.join(", ")
                ));
            }
            if !up_parts.is_empty() {
                blocks.push(format!(
                    "<upstream_artifacts>\nCompleted upstream units already merged into your working directory:\n\n{}\n</upstream_artifacts>",
                    up_parts.join("\n\n")
                ));
            }
        }

        let prompt = format!("{}\n\n{raw_prompt}", blocks.join("\n\n"));
        PreloadedCapsule {
            prompt,
            inherited_files: inherited_names,
            full_disk_views,
        }
    }

    fn ranked_candidates(&self, prompt: &str, parent_request: &str) -> Vec<CachedFile> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<CachedFile> = g.files.values().cloned().collect();
        drop(g);
        let prompt_lower = prompt.to_ascii_lowercase();
        // Rank only parent-read files. Never open paths from the parent request.
        // A common first section also keeps sibling prompt prefixes reusable.
        let shared = parent_request.to_ascii_lowercase();
        items.sort_by(|a, b| {
            let score = |f: &CachedFile| -> (u8, u64) {
                let rel_l = f.rel_path.to_ascii_lowercase();
                let base_l = Path::new(&rel_l)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&rel_l);
                let mentioned = prompt_lower.contains(&rel_l) || prompt_lower.contains(base_l);
                let is_spec_like = matches!(
                    base_l,
                    "spec.md"
                        | "readme.md"
                        | "architecture.md"
                        | "design.md"
                        | "package.json"
                        | "cargo.toml"
                        | "pyproject.toml"
                        | "tsconfig.json"
                ) || base_l.ends_with(".md");
                let tier = if shared.contains(&rel_l) {
                    4
                } else if mentioned {
                    3
                } else if is_spec_like {
                    2
                } else {
                    1
                };
                (tier, f.seq)
            };
            score(b).cmp(&score(a))
        });
        items
    }
}

fn extract_prompt_referenced_files(prompt: &str, run_cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let root = std::fs::canonicalize(run_cwd).unwrap_or_else(|_| run_cwd.to_path_buf());
    for raw_tok in prompt.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '`' | '\''
                    | '"'
                    | ','
                    | ';'
                    | ':'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | '.'
            )
        });
        if tok.is_empty()
            || tok.len() > 160
            || tok.starts_with("http://")
            || tok.starts_with("https://")
            || tok.starts_with('/')
            || tok.contains("..")
            || (!tok.contains('/') && !tok.contains('.'))
        {
            continue;
        }
        let norm = tok.replace('\\', "/");
        if norm.starts_with(".git/") {
            continue;
        }
        let candidate = run_cwd.join(&norm);
        if candidate.is_file()
            && let Ok(canon) = std::fs::canonicalize(&candidate)
            && canon.starts_with(&root)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
    }
    out
}

fn format_contract(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

fn normalize_workspace_rel(workspace_root: &Path, abs_path: &Path) -> Option<String> {
    let root =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let file = std::fs::canonicalize(abs_path).unwrap_or_else(|_| PathBuf::from(abs_path));
    let rel = file.strip_prefix(&root).ok()?;
    let norm = rel.to_string_lossy().replace('\\', "/");
    if norm.is_empty() || norm.starts_with(".git/") {
        return None;
    }
    Some(norm)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn broker_auto_inherits_matching_files_and_blocks_worktree_drift() {
        let dir = tempfile::tempdir().unwrap();
        let parent_ws = dir.path().join("parent");
        let wt_ws = dir.path().join("worktree");
        std::fs::create_dir_all(&parent_ws).unwrap();
        std::fs::create_dir_all(&wt_ws).unwrap();

        let spec_bytes = b"# SPEC\nUse ISO-8601 dates.\n";
        let drifted_parent = b"UNCOMMITTED_PARENT_EDIT = True\n";
        let drifted_wt = b"OLD_HEAD_VERSION = True\n";

        std::fs::write(parent_ws.join("SPEC.md"), spec_bytes).unwrap();
        std::fs::write(wt_ws.join("SPEC.md"), spec_bytes).unwrap();
        std::fs::write(parent_ws.join("app.py"), drifted_parent).unwrap();
        std::fs::write(wt_ws.join("app.py"), drifted_wt).unwrap();

        let broker = ContextBroker::new();
        broker.record_read(&parent_ws, &parent_ws.join("SPEC.md"), spec_bytes);
        broker.record_read(&parent_ws, &parent_ws.join("app.py"), drifted_parent);

        let contract = json!({
            "conventions": ["strict UTC timestamps"],
            "acceptance": "all tests pass"
        });
        let capsule = broker.compose_subagent_prompt(
            "Implement parser module",
            "",
            &[],
            true,
            Some(&contract),
            &[],
            &wt_ws,
            &parent_ws,
            true,
        );

        assert_eq!(capsule.inherited_files, vec!["SPEC.md"]);
        assert_eq!(capsule.full_disk_views.len(), 1);
        assert!(capsule.prompt.contains("<shared_contract>"));
        assert!(capsule.prompt.contains("strict UTC timestamps"));
        assert!(capsule.prompt.contains("Use ISO-8601 dates."));
        assert!(
            !capsule.prompt.contains("UNCOMMITTED_PARENT_EDIT"),
            "must never leak drifted uncommitted parent edit into worktree"
        );
    }

    #[test]
    fn broker_injects_upstream_artifacts_and_deduplicates_explicit_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("SPEC.md"), "spec body\n").unwrap();

        let broker = ContextBroker::new();
        broker.record_read(&ws, &ws.join("SPEC.md"), b"spec body\n");

        let upstream = vec![UpstreamArtifact {
            unit_name: "core".into(),
            status: "completed".into(),
            changed_files: vec!["core.py".into()],
            outlines: Some(json!({"core.py": "1: class Core:"})),
            summary: "Implemented Core engine".into(),
        }];
        let capsule = broker.compose_subagent_prompt(
            "Write tests for core",
            "",
            &["SPEC.md".into()],
            true,
            None,
            &upstream,
            &ws,
            &ws,
            true,
        );
        assert!(
            capsule.inherited_files.is_empty(),
            "explicit file must not be duplicated"
        );
        assert_eq!(capsule.full_disk_views.len(), 1);
        assert_eq!(capsule.prompt.matches("spec body").count(), 1);
        assert!(capsule.prompt.contains("<upstream_artifacts>"));
        assert!(capsule.prompt.contains("Implemented Core engine"));
        assert!(capsule.prompt.contains("1: class Core:"));
    }

    #[test]
    fn opt_out_skips_automatic_files_but_keeps_explicit_context_and_full_contract() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir(ws.join("pkg")).unwrap();
        std::fs::write(ws.join("pkg/api.py"), "implicit reference").unwrap();
        std::fs::write(ws.join("CACHED.md"), "inherited body").unwrap();
        std::fs::write(ws.join("SPEC.md"), "explicit body").unwrap();
        std::fs::write(ws.join("bin.dat"), [0u8]).unwrap();
        let broker = ContextBroker::new();
        broker.record_read(ws, &ws.join("CACHED.md"), b"inherited body");
        let contract = format!(
            "  {} DO NOT LOSE THIS {}\n",
            "界".repeat(7_000),
            "界".repeat(7_000)
        );
        let capsule = broker.compose_subagent_prompt(
            "Update `pkg/api.py`.",
            "",
            &["SPEC.md".into(), "absent.md".into(), "bin.dat".into()],
            false,
            Some(&json!(contract)),
            &[],
            ws,
            ws,
            false,
        );
        assert!(capsule.prompt.contains(&contract));
        assert!(capsule.prompt.contains("explicit body"));
        assert!(capsule.prompt.contains("absent.md (not loaded: missing)"));
        assert!(
            capsule
                .prompt
                .contains("bin.dat (not loaded: not a UTF-8 text file)")
        );
        assert!(capsule.prompt.contains(&format!("cwd: {ws:?}")));
        assert!(capsule.prompt.contains("Top level: pkg/"));
        assert!(!capsule.prompt.contains("inherited body"));
        assert!(!capsule.prompt.contains("implicit reference"));
        assert!(capsule.inherited_files.is_empty());
        assert_eq!(capsule.full_disk_views.len(), 1);
    }

    #[test]
    fn sibling_prompts_share_verified_parent_references_before_task_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let broker = ContextBroker::new();
        for path in ["HANDBOOK.md", "a.py", "b.py"] {
            std::fs::write(ws.join(path), path).unwrap();
            broker.record_read(ws, &ws.join(path), path.as_bytes());
        }
        std::fs::write(ws.join("other.txt"), "unread").unwrap();
        for task in ["a.py", "b.py"] {
            let capsule = broker.compose_subagent_prompt(
                task,
                "Use HANDBOOK.md and other.txt",
                &[],
                true,
                None,
                &[],
                ws,
                ws,
                false,
            );
            assert_eq!(capsule.inherited_files[..2], ["HANDBOOK.md", task]);
            assert!(!capsule.prompt.contains("unread"));
        }
    }

    #[test]
    fn broker_preloads_small_workspace_files_referenced_in_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("pkg")).unwrap();
        std::fs::write(ws.join("pkg/api.py"), "def hello():\n    return 'ok'\n").unwrap();

        let broker = ContextBroker::new();
        let capsule = broker.compose_subagent_prompt(
            "Update `pkg/api.py` to support greeting names.",
            "",
            &[],
            true,
            None,
            &[],
            &ws,
            &ws,
            true,
        );
        assert_eq!(capsule.inherited_files, vec!["pkg/api.py"]);
        assert_eq!(capsule.full_disk_views.len(), 1);
        assert!(capsule.prompt.contains("def hello():"));
    }
}
