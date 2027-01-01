//! The `grep` tool: search files, then spend the output on what an agent needs next.
//!
//! The first pass counts every match, so the result can say how much it leaves
//! out. The second pass renders, sharing the limit between files instead of
//! letting the first one use it up. A miss is checked for the usual causes, and
//! the cause is reported next to the miss, never in place of it.
use super::{
    build_walker, compile_glob, display_rel, read_limited, repomap, should_include_hidden,
    trim_line, walk_files,
};
use crate::agent::tools::resolve_path;
use anyhow::{Context, Result, bail, ensure};
use gap_search::{Budget, ErrorKind, Forked, Hit, Options, Pattern, Variant, variants};
use globset::GlobMatcher;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 300;
/// Characters kept before a match in a line that is too long to show.
const LEAD_CHARS: usize = 80;
/// Lines shown of one match across lines.
const MAX_SPAN_LINES: usize = 20;
/// Extra trailing context lines in one result.
const MAX_AFTER_LINES: usize = 120;
/// Definition headers are for small results. They would bloat a broad one.
const MAX_HITS_WITH_HEADERS: usize = 20;
const MAX_SYMBOL_BYTES: usize = 32 * 1024 * 1024;
/// Once the limit is reached, keep counting this much more text.
const COUNT_BYTES: usize = 64 * 1024 * 1024;
const PROBE_BYTES: usize = 64 * 1024 * 1024;
const FILE_STEPS: u64 = 50_000_000;
const TIME_LIMIT: Duration = Duration::from_secs(20);
const PROBE_TIME_LIMIT: Duration = Duration::from_secs(5);
const BATCH: usize = 512;
const MAX_THREADS: usize = 8;

pub fn exec_grep(args: &Value, cwd: &Path) -> Result<String> {
    exec_grep_with_walk_cap(args, cwd, super::MAX_WALK_FILES)
}

/// Comma-separated globs. `!` excludes files, or a directory by its name.
struct Globs {
    include: Vec<(GlobMatcher, bool)>,
    exclude: Vec<GlobMatcher>,
    hidden: bool,
}

impl Globs {
    fn new(raw: &str) -> Result<Self> {
        let mut globs = Self {
            include: Vec::new(),
            exclude: Vec::new(),
            hidden: false,
        };
        let mut depth = 0usize;
        for part in raw.split(|c| {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            c == ',' && depth == 0
        }) {
            let part = part.trim();
            if let Some(part) = part.strip_prefix('!') {
                globs.exclude.push(compile_glob(part)?);
                let dir = format!("{}/**", part.trim_end_matches('/'));
                let dir = if part.trim_end_matches('/').contains('/') {
                    dir
                } else {
                    format!("**/{dir}")
                };
                globs.exclude.push(compile_glob(&dir)?);
            } else if !part.is_empty() {
                globs
                    .include
                    .push((compile_glob(part)?, part.contains(['/', '\\'])));
                globs.hidden |= should_include_hidden(part);
            }
        }
        Ok(globs)
    }

    /// `below` is relative to the searched directory. A glob with a directory
    /// may also be written relative to the working directory.
    fn accepts(&self, below: &str, from_cwd: &str) -> bool {
        let included = self.include.is_empty()
            || self
                .include
                .iter()
                .any(|(glob, rooted)| glob.is_match(below) || *rooted && glob.is_match(from_cwd));
        included
            && !self
                .exclude
                .iter()
                .any(|glob| glob.is_match(below) || glob.is_match(from_cwd))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Matches,
    Files,
    Count,
    Symbols,
}

/// Why files were left out, in the order they are reported.
#[derive(Default)]
struct Skips {
    unsupported: usize,
    large_symbols: usize,
    large: usize,
    binary: usize,
    encoding: usize,
    access: usize,
}

impl Skips {
    fn note(&self) -> Option<String> {
        let parts: Vec<String> = [
            (self.unsupported, "unsupported language or parser error"),
            (self.large_symbols, "over 512 KiB symbol limit"),
            (self.large, "over 8 MiB"),
            (self.binary, "binary (NUL)"),
            (self.encoding, "invalid UTF-8"),
            (self.access, "access errors"),
        ]
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, reason)| format!("{count} {reason}"))
        .collect();
        (!parts.is_empty()).then(|| format!("files not searched: {}", parts.join(", ")))
    }

    fn add(&mut self, skip: Skip) {
        *match skip {
            Skip::Large => &mut self.large,
            Skip::Binary => &mut self.binary,
            Skip::Encoding => &mut self.encoding,
            Skip::Access => &mut self.access,
        } += 1;
    }
}

enum Skip {
    Large,
    Binary,
    Encoding,
    Access,
}

fn read_text(path: &Path) -> Result<String, Skip> {
    let bytes = match read_limited(path, MAX_FILE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Err(Skip::Large),
        Err(_) => return Err(Skip::Access),
    };
    if memchr::memchr(0, &bytes).is_some() {
        return Err(Skip::Binary);
    }
    String::from_utf8(bytes).map_err(|_| Skip::Encoding)
}

/// The files in scope and how to name them.
struct Scope {
    files: Vec<PathBuf>,
    /// Files seen before the glob was applied.
    seen: usize,
    root: PathBuf,
    capped: bool,
    errors: usize,
}

impl Scope {
    fn name(&self, file: usize) -> String {
        display_rel(&self.files[file], &self.root)
    }
}

/// Results in input order. None: the deadline passed before the item started.
fn in_parallel<T: Send, S>(
    files: &[PathBuf],
    deadline: Instant,
    setup: impl Fn() -> S + Sync,
    work: impl Fn(&S, &Path) -> T + Sync,
) -> Vec<Option<T>> {
    let next = AtomicUsize::new(0);
    let run = || {
        let state = setup();
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= files.len() || Instant::now() >= deadline {
                return done;
            }
            done.push((i, work(&state, &files[i])));
        }
    };
    // Starting threads costs more than searching a handful of files.
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_THREADS)
        .min(files.len() / 16 + 1);
    let mut out: Vec<Option<T>> = (0..files.len()).map(|_| None).collect();
    let parts = std::thread::scope(|scope| {
        let workers: Vec<_> = (1..threads).map(|_| scope.spawn(run)).collect();
        let mut parts = vec![run()];
        for worker in workers {
            match worker.join() {
                Ok(part) => parts.push(part),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        parts
    });
    for (i, value) in parts.into_iter().flatten() {
        out[i] = Some(value);
    }
    out
}

struct Counted {
    bytes: usize,
    hits: usize,
    undecided: usize,
    incomplete: bool,
}

#[derive(Default)]
struct Tally {
    /// Matching files in path order, with their number of hits.
    matched: Vec<(usize, usize)>,
    hits: usize,
    searched: usize,
    unsearched: usize,
    timed_out: bool,
    undecided: usize,
    incomplete: usize,
    skips: Skips,
}

fn count_matches(pattern: &Pattern, scope: &Scope, mode: Mode, limit: usize) -> Tally {
    let deadline = Instant::now() + TIME_LIMIT;
    let mut tally = Tally::default();
    let mut extra = COUNT_BYTES;
    let mut done = 0;
    for batch in scope.files.chunks(BATCH) {
        let results = in_parallel(
            batch,
            deadline,
            || pattern.fork(),
            |pattern: &Forked<'_>, path| {
                let text = read_text(path)?;
                let mut hits = 0;
                let outcome = pattern.search(&text, &mut Budget::new(FILE_STEPS), |_| {
                    hits += 1;
                    mode != Mode::Files
                });
                Ok(Counted {
                    bytes: text.len(),
                    hits,
                    undecided: outcome.undecided,
                    incomplete: outcome.incomplete,
                })
            },
        );
        for (i, result) in results.into_iter().enumerate() {
            let full = match mode {
                Mode::Files | Mode::Count => tally.matched.len() >= limit,
                _ => tally.hits >= limit,
            };
            let counted = match result {
                None => {
                    tally.timed_out = true;
                    tally.unsearched += 1;
                    continue;
                }
                Some(Err(skip)) => {
                    tally.skips.add(skip);
                    continue;
                }
                Some(Ok(counted)) => counted,
            };
            if full {
                extra = extra.saturating_sub(counted.bytes);
            }
            tally.searched += 1;
            tally.undecided += counted.undecided;
            tally.incomplete += usize::from(counted.incomplete);
            if counted.hits > 0 {
                tally.hits += counted.hits;
                tally.matched.push((done + i, counted.hits));
            }
        }
        done += batch.len();
        if extra == 0 || tally.timed_out {
            tally.unsearched += scope.files.len() - done;
            break;
        }
    }
    tally
}

/// Share `limit` between files: one hit each in path order, then another round.
fn share(counts: &[(usize, usize)], limit: usize) -> Vec<usize> {
    let mut shares = vec![0; counts.len()];
    let mut left = limit;
    loop {
        let before = left;
        for (share, (_, count)) in shares.iter_mut().zip(counts) {
            if left == 0 {
                return shares;
            }
            if *share < *count {
                *share += 1;
                left -= 1;
            }
        }
        if left == before {
            return shares;
        }
    }
}

struct View {
    context: usize,
    after: usize,
    /// Trailing context lines left for the whole result.
    extra: usize,
    extra_capped: bool,
    headers: bool,
}

/// Append up to `quota` hits of one file with context. Returns the hits shown.
fn render(
    out: &mut Vec<String>,
    name: &str,
    text: &str,
    pattern: &Pattern,
    quota: usize,
    view: &mut View,
) -> usize {
    let reach = view.context.max(view.after);
    let mut hits: Vec<Hit> = Vec::new();
    // A few hits past the quota are needed to end context before them.
    pattern.search(text, &mut Budget::new(FILE_STEPS), |hit| {
        hits.push(hit);
        hits.len() <= quota || hit.line <= hits[quota - 1].line + reach
    });
    let lines: Vec<&str> = text.lines().collect();
    let definitions = if view.headers {
        definitions(name, text)
    } else {
        Vec::new()
    };
    let mut header = None;
    // One past the last line that was printed.
    let mut printed: Option<usize> = None;
    let shown = hits.len().min(quota);
    for (i, hit) in hits[..shown].iter().enumerate() {
        let end = (hit.line + hit.lines).min(lines.len());
        let start = hit
            .line
            .saturating_sub(view.context)
            .max(printed.unwrap_or(0));
        // Context stops where the next hit takes over, or before one over quota.
        let stop = hits.get(i + 1).map_or(lines.len(), |next| next.line);
        if let Some(prev) = printed
            && start > prev
            && reach > 0
        {
            out.push("--".into());
        }
        if let Some((line, signature)) = enclosing(&definitions, &lines, hit.line)
            && line < start
            && header != Some(line)
            && printed.is_none_or(|p| line >= p)
        {
            out.push(format!(
                "{name}:{}= {}",
                line + 1,
                trim_line(signature, 100)
            ));
            header = Some(line);
        }
        let context =
            |j: usize, line: &str| format!("{name}:{}- {}", j + 1, trim_line(line, MAX_LINE_CHARS));
        for (j, line) in lines.iter().enumerate().take(hit.line).skip(start) {
            out.push(context(j, line));
        }
        for (j, line) in lines.iter().enumerate().take(end).skip(hit.line) {
            if j - hit.line == MAX_SPAN_LINES {
                out.push(format!("… (match continues to line {end})"));
                break;
            }
            let shown = if hit.lines == 1 {
                trim_around(line, pattern)
            } else {
                trim_line(line, MAX_LINE_CHARS)
            };
            out.push(format!("{name}:{}: {shown}", j + 1));
        }
        let near = (end + view.context).min(stop).min(lines.len());
        let far = (end + reach).min(stop).min(lines.len());
        let mut last = end;
        for (j, line) in lines.iter().enumerate().take(far).skip(end) {
            if j >= near {
                if view.extra == 0 {
                    view.extra_capped = true;
                    break;
                }
                view.extra -= 1;
            }
            out.push(context(j, line));
            last = j + 1;
        }
        printed = Some(last);
    }
    shown
}

/// Cut a long line to the part around its match.
fn trim_around(line: &str, pattern: &Pattern) -> String {
    if line.len() <= MAX_LINE_CHARS || line.chars().count() <= MAX_LINE_CHARS {
        return line.to_owned();
    }
    let found = pattern.find(line).map_or(0, |m| m.start);
    let before = line[..found].chars().count();
    if before + LEAD_CHARS < MAX_LINE_CHARS {
        return trim_line(line, MAX_LINE_CHARS);
    }
    let skip = before - LEAD_CHARS;
    let tail: String = line.chars().skip(skip).collect();
    format!("…{}", trim_line(&tail, MAX_LINE_CHARS))
}

/// Zero-based lines and signatures of the declarations in a supported file.
fn definitions(name: &str, text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    if text.len() <= repomap::MAX_FILE_BYTES {
        repomap::visit_declarations(name, text.as_bytes(), |decl| {
            found.push((decl.line.saturating_sub(1), decl.signature));
            true
        });
    }
    found.sort_by_key(|(line, _)| *line);
    found
}

fn indent(line: &str) -> Option<usize> {
    let width = line.len() - line.trim_start().len();
    (width < line.len()).then_some(width)
}

/// The innermost declaration around a line, judged by indentation. Anything at
/// the level of a declaration ends it, so unusual formatting yields no answer
/// rather than a wrong one.
fn enclosing<'d>(
    definitions: &'d [(usize, String)],
    lines: &[&str],
    line: usize,
) -> Option<(usize, &'d str)> {
    let mut level = indent(lines.get(line)?)?;
    let end = definitions.partition_point(|(l, _)| *l < line);
    let mut at = line;
    for (start, signature) in definitions[..end].iter().rev() {
        let own = indent(lines.get(*start)?)?;
        // Lowest level between the declaration and the line. The end of a
        // signature or an opening brace may return to the level of its start.
        for text in lines[*start + 1..at].iter() {
            let body = text.trim_start();
            if !body.is_empty() && !body.starts_with([')', '{', '#']) && !body.starts_with("where")
            {
                level = level.min(text.len() - body.len());
            }
        }
        at = *start;
        if own < level {
            return Some((*start, signature));
        }
        level = level.min(own);
    }
    None
}

/// Where a plain identifier is defined, for a result too broad to show it.
fn find_definitions(name: &str, ignore_case: bool, scope: &Scope, tally: &Tally) -> Vec<String> {
    let name = name.trim_start_matches("\\b").trim_end_matches("\\b");
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Vec::new();
    }
    let mut left = MAX_SYMBOL_BYTES;
    let mut found = Vec::new();
    for &(file, _) in &tally.matched {
        let path = scope.name(file);
        if !repomap::supports_symbols(&path) {
            continue;
        }
        let Ok(Some(bytes)) = read_limited(&scope.files[file], repomap::MAX_FILE_BYTES as u64)
        else {
            continue;
        };
        if bytes.len() > left {
            break;
        }
        left -= bytes.len();
        repomap::visit_declarations(&path, &bytes, |decl| {
            if decl.name == name || ignore_case && decl.name.eq_ignore_ascii_case(name) {
                found.push(format!(
                    "{path}:{}: {}",
                    decl.line,
                    trim_line(&decl.signature, 160)
                ));
            }
            found.len() < 5
        });
        if found.len() >= 5 {
            break;
        }
    }
    found
}

/// One match on one line, as `12: text`, or `12-14: first ⏎ last` across lines.
/// Both ends are kept, because the match may only make sense with them.
fn excerpt(text: &str, hit: Hit, pattern: &Pattern) -> String {
    let lines: Vec<&str> = text
        .lines()
        .skip(hit.line)
        .take(hit.lines)
        .map(str::trim)
        .collect();
    let first = hit.line + 1;
    if let [line] = lines[..] {
        return format!("{first}: {}", trim_line(&trim_around(line, pattern), 160));
    }
    let mut parts: Vec<String> = lines
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| trim_line(line, 60))
        .collect();
    if parts.len() > 4 {
        parts.splice(2..parts.len() - 1, ["…".to_owned()]);
    }
    format!("{first}-{}: {}", hit.line + hit.lines, parts.join(" ⏎ "))
}

/// Search again with other readings of the pattern and describe what they find.
fn probe(variants: &[Variant], scope: &Scope) -> Vec<String> {
    struct Found {
        bytes: usize,
        /// Hits and the first matching line for each variant.
        hits: Vec<(usize, Option<String>)>,
    }
    let deadline = Instant::now() + PROBE_TIME_LIMIT;
    let mut left = PROBE_BYTES;
    let mut totals: Vec<(usize, usize, Option<String>)> = vec![(0, 0, None); variants.len()];
    let mut partial = false;
    let mut done = 0;
    for batch in scope.files.chunks(BATCH) {
        let results = in_parallel(
            batch,
            deadline,
            || {
                variants
                    .iter()
                    .map(|v| v.pattern.fork())
                    .collect::<Vec<_>>()
            },
            |forks, path| {
                let text = read_text(path).ok()?;
                let hits = forks.iter().zip(variants).map(|(fork, variant)| {
                    let (mut count, mut first) = (0, None);
                    fork.search(&text, &mut Budget::new(FILE_STEPS / 10), |hit| {
                        first.get_or_insert(hit);
                        count += 1;
                        true
                    });
                    let sample = first.map(|hit| excerpt(&text, hit, &variant.pattern));
                    (count, sample)
                });
                Some(Found {
                    bytes: text.len(),
                    hits: hits.collect(),
                })
            },
        );
        for (i, result) in results.into_iter().enumerate() {
            let Some(result) = result else {
                partial = true;
                continue;
            };
            let Some(found) = result else { continue };
            left = left.saturating_sub(found.bytes);
            for (total, (count, sample)) in totals.iter_mut().zip(found.hits) {
                total.0 += count;
                total.1 += usize::from(count > 0);
                if total.2.is_none() {
                    total.2 = sample.map(|s| format!("{}:{s}", scope.name(done + i)));
                }
            }
        }
        done += batch.len();
        if partial || left == 0 {
            partial |= done < scope.files.len();
            break;
        }
    }
    let more = if partial { "at least " } else { "" };
    variants
        .iter()
        .zip(totals)
        .filter_map(|(variant, (hits, files, sample))| {
            let using = match &variant.source {
                Some(source) => format!("{} ({source})", variant.label),
                None => variant.label.to_owned(),
            };
            Some(format!(
                "hint: {using} there are {more}{hits} match(es) in {files} file(s), e.g. {}",
                sample?
            ))
        })
        .collect()
}

pub(super) fn exec_grep_with_walk_cap(
    args: &Value,
    cwd: &Path,
    max_walk_files: usize,
) -> Result<String> {
    let source = args["pattern"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("grep requires a non-empty 'pattern'")?;
    let target = match args["path"].as_str() {
        Some(raw) if !raw.trim().is_empty() => resolve_path(cwd, raw),
        _ => cwd.to_path_buf(),
    };
    let target_meta = fs::metadata(&target)
        .with_context(|| format!("Cannot access grep path: {}", target.display()))?;
    ensure!(
        target_meta.is_file() || target_meta.is_dir(),
        "Grep path is not a regular file or directory: {}",
        target.display()
    );
    let mode = match args["mode"].as_str().unwrap_or("matches") {
        "matches" => Mode::Matches,
        "files" => Mode::Files,
        "count" => Mode::Count,
        "symbols" => Mode::Symbols,
        _ => bail!("grep 'mode' must be 'matches', 'files', 'count', or 'symbols'"),
    };
    let options = Options {
        ignore_case: args
            .get("case_insensitive")
            .or_else(|| args.get("caseInsensitive"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        literal: args["literal"].as_bool().unwrap_or(false),
        across_lines: false,
    };
    let limit = args["limit"]
        .as_u64()
        .filter(|&n| n > 0)
        .map_or(DEFAULT_LIMIT, |n| (n as usize).min(MAX_LIMIT));
    let raw_glob = args["glob"].as_str().filter(|s| !s.trim().is_empty());
    let globs = raw_glob.map(Globs::new).transpose()?;

    let mut notes = Vec::new();
    let mut options_used = options;
    let pattern = match Pattern::new(source, options) {
        Ok(pattern) => pattern,
        // Text that is no regular expression at all has only one other reading.
        Err(e) if e.kind == ErrorKind::Syntax => {
            notes.push(format!(
                "not a valid regex ({e}), so it was searched as literal text"
            ));
            options_used.literal = true;
            Pattern::new(source, options_used)
                .with_context(|| format!("Invalid grep pattern: {source}"))?
        }
        Err(e) => return Err(e).with_context(|| format!("Invalid grep regex: {source}")),
    };

    let single_file = target_meta.is_file();
    let scope = if single_file {
        let from_cwd = display_rel(&target, cwd);
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let included = globs.as_ref().is_none_or(|g| g.accepts(&name, &from_cwd));
        Scope {
            files: included.then(|| target.clone()).into_iter().collect(),
            seen: 1,
            root: cwd.to_path_buf(),
            capped: false,
            errors: 0,
        }
    } else {
        let hidden = globs.as_ref().is_some_and(|g| g.hidden);
        let mut files = Vec::new();
        let mut seen = 0;
        let (capped, errors) = walk_files(build_walker(&target, hidden), max_walk_files, |path| {
            seen += 1;
            if globs
                .as_ref()
                .is_none_or(|g| g.accepts(&display_rel(&path, &target), &display_rel(&path, cwd)))
            {
                files.push(path);
            }
        });
        files.sort();
        Scope {
            files,
            seen,
            root: target.clone(),
            capped,
            errors,
        }
    };

    let mut out = Vec::new();
    let searched;
    if mode == Mode::Symbols {
        searched = search_symbols(&pattern, &scope, limit, &mut out, &mut notes);
    } else {
        let tally = count_matches(&pattern, &scope, mode, limit);
        searched = tally.searched;
        notes.extend(tally.skips.note());
        match mode {
            Mode::Files | Mode::Count => {
                for &(file, hits) in tally.matched.iter().take(limit) {
                    out.push(match mode {
                        Mode::Files => scope.name(file),
                        _ => format!("{}: {hits}", scope.name(file)),
                    });
                }
                if tally.matched.len() > limit || tally.unsearched > 0 && !tally.timed_out {
                    notes.push(format!(
                        "limit {limit} reached: showing {} of {}{} matching files",
                        out.len(),
                        if tally.unsearched > 0 {
                            "at least "
                        } else {
                            ""
                        },
                        tally.matched.len()
                    ));
                }
            }
            _ => {
                let mut view = View {
                    context: args["context"].as_u64().unwrap_or(0).min(5) as usize,
                    after: args["after"].as_u64().unwrap_or(0).min(40) as usize,
                    extra: MAX_AFTER_LINES,
                    extra_capped: false,
                    headers: tally.hits.min(limit) <= MAX_HITS_WITH_HEADERS,
                };
                let shares = share(&tally.matched, limit);
                let mut partly = Vec::new();
                let mut shown = 0;
                for (&(file, hits), &quota) in tally.matched.iter().zip(&shares) {
                    let name = scope.name(file);
                    if quota > 0 {
                        // The file can have changed since it was counted.
                        if let Ok(text) = read_text(&scope.files[file]) {
                            shown += render(&mut out, &name, &text, &pattern, quota, &mut view);
                        }
                    }
                    if quota < hits {
                        partly.push((hits - quota, format!("{name} {quota}/{hits}")));
                    }
                }
                if !partly.is_empty() || tally.unsearched > 0 && !tally.timed_out {
                    notes.push(format!(
                        "limit {limit} reached: showing {shown} of {}{} matches in {} file(s)",
                        if tally.unsearched > 0 {
                            "at least "
                        } else {
                            ""
                        },
                        tally.hits,
                        tally.matched.len()
                    ));
                }
                if !partly.is_empty() {
                    partly.sort_by_key(|(hidden, _)| std::cmp::Reverse(*hidden));
                    let files: Vec<&str> = partly
                        .iter()
                        .take(8)
                        .map(|(_, text)| text.as_str())
                        .collect();
                    let rest = match partly.len() - files.len() {
                        0 => String::new(),
                        n => format!(", and {n} more file(s)"),
                    };
                    notes.push(format!("partly shown: {}{rest}", files.join(", ")));
                    let found = find_definitions(source, options_used.ignore_case, &scope, &tally);
                    let hidden: Vec<String> = found
                        .into_iter()
                        .filter(|d| {
                            let place = d.splitn(3, ':').take(2).collect::<Vec<_>>().join(":");
                            !out.iter().any(|l| l.starts_with(&format!("{place}:")))
                        })
                        .collect();
                    if !hidden.is_empty() {
                        notes.push(format!("defined at {}", hidden.join(" and ")));
                    }
                }
                if view.extra_capped {
                    notes.push(format!(
                        "extra trailing context capped at {MAX_AFTER_LINES} lines"
                    ));
                }
            }
        }
        if tally.unsearched > 0 {
            let why = if tally.timed_out {
                format!(" within {} s", TIME_LIMIT.as_secs())
            } else {
                String::new()
            };
            notes.push(format!(
                "{} candidate file(s) not searched{why}",
                tally.unsearched
            ));
        }
        if tally.undecided > 0 {
            notes.push(format!(
                "{} line(s) undecided at the regex step limit, simplify the pattern to check them",
                tally.undecided
            ));
        }
        if tally.incomplete > 0 {
            notes.push(format!(
                "{} file(s) only partly searched at the regex step limit",
                tally.incomplete
            ));
        }
    }
    if scope.errors > 0 {
        notes.push(format!(
            "{} traversal error(s); scope may be incomplete",
            scope.errors
        ));
    }
    if scope.capped {
        notes.push(format!(
            "walk capped at {max_walk_files} entries; remaining entries not searched"
        ));
    }

    let mut hints = Vec::new();
    let mut result = if !out.is_empty() {
        out.join("\n")
    } else if searched > 0 {
        if mode != Mode::Symbols {
            hints = probe(&variants(source, options_used), &scope);
        }
        format!("No matches for '{source}' in {searched} searched file(s).")
    } else if single_file && scope.files.is_empty() {
        format!(
            "No files searched for '{source}': '{}' excluded by glob.",
            target.display()
        )
    } else {
        if let Some(raw) = raw_glob
            && scope.files.is_empty()
            && scope.seen > 0
        {
            notes.push(format!("glob '{raw}' accepts none of {} files", scope.seen));
        }
        format!(
            "No files searched for '{source}' under '{}'.",
            target.display()
        )
    };
    if out.is_empty() && !single_file {
        let hidden = if globs.as_ref().is_some_and(|g| g.hidden) {
            ""
        } else {
            "hidden entries, "
        };
        let glob = if globs.is_some() {
            " and entries outside glob"
        } else {
            ""
        };
        notes.push(format!(
            "directory scope excludes {hidden}ignored entries, pruned directories and non-regular files{glob}"
        ));
    }
    for hint in hints {
        result.push_str(&format!("\n{hint}"));
    }
    if !notes.is_empty() {
        result.push_str(&format!("\n… ({})", notes.join("; ")));
    }
    Ok(result)
}

/// Match declaration names. Returns the number of files searched.
fn search_symbols(
    pattern: &Pattern,
    scope: &Scope,
    limit: usize,
    out: &mut Vec<String>,
    notes: &mut Vec<String>,
) -> usize {
    let mut skips = Skips::default();
    let mut left = MAX_SYMBOL_BYTES;
    let (mut searched, mut matched) = (0, 0);
    for (file, path) in scope.files.iter().enumerate() {
        let rest = scope.files.len() - file - 1;
        let name = scope.name(file);
        if !repomap::supports_symbols(&name) {
            skips.unsupported += 1;
            continue;
        }
        let bytes = match read_limited(path, repomap::MAX_FILE_BYTES as u64) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                skips.large_symbols += 1;
                continue;
            }
            Err(_) => {
                skips.access += 1;
                continue;
            }
        };
        if bytes.contains(&0) {
            skips.binary += 1;
            continue;
        }
        if std::str::from_utf8(&bytes).is_err() {
            skips.encoding += 1;
            continue;
        }
        if bytes.len() > left {
            notes.push(format!(
                "32 MiB symbol scan budget reached; {} files not searched",
                rest + 1
            ));
            break;
        }
        left -= bytes.len();
        let before = out.len();
        let parsed = repomap::visit_declarations(&name, &bytes, |decl| {
            if pattern.is_match(&decl.name) {
                out.push(format!(
                    "{name}:{}: {}",
                    decl.line,
                    trim_line(&decl.signature, 240)
                ));
            }
            out.len() < limit
        });
        match parsed {
            Some(()) => searched += 1,
            None => skips.unsupported += 1,
        }
        matched += usize::from(out.len() > before);
        if out.len() >= limit {
            notes.push(format!(
                "limit {limit} reached across {matched} file(s); {} candidate file(s) not searched, stopped counting matches in last file",
                rest
            ));
            break;
        }
    }
    notes.splice(0..0, skips.note());
    searched
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn symbols_match_declarations_beyond_map_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = "fn other() { run(); } // run\n".repeat(110);
        source.push_str("impl Demo { pub fn run(&self) {} }");
        fs::write(dir.path().join("lib.rs"), source).unwrap();
        let result = exec_grep(
            &json!({"pattern":"^RUN$", "case_insensitive":true, "mode":"symbols"}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(result, "lib.rs:111: fn run(&self)");
    }

    #[test]
    fn grep_limit_does_not_emit_future_hits_as_context() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "hit\n".repeat(6)).unwrap();
        for key in ["after", "context"] {
            for limit in [1, 3] {
                let mut args = json!({"pattern": "hit", "limit": limit});
                args[key] = json!(2);
                let result = exec_grep(&args, dir.path()).unwrap();
                let expected: String = (1..=limit).map(|n| format!("a:{n}: hit\n")).collect();
                assert!(result.starts_with(&expected), "{result}");
                assert_eq!(result.matches(": hit").count(), limit, "{result}");
                assert!(!result.contains("- hit"), "{result}");
            }
        }
    }

    #[test]
    fn grep_after_merges_overlaps_and_preserves_later_hits_at_cap() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "skip\nhit\nbody\nhit\nend\nlast").unwrap();
        let args = json!({"pattern":"hit", "after":2});
        assert_eq!(
            exec_grep(&args, dir.path()).unwrap(),
            "a:2: hit\na:3- body\na:4: hit\na:5- end\na:6- last"
        );
        let body = format!("hit\n{}", "body\n".repeat(50));
        fs::write(dir.path().join("a"), body.repeat(5)).unwrap();
        let result = exec_grep(&json!({"pattern":"hit", "after":99}), dir.path()).unwrap();
        assert_eq!(result.matches("- body").count(), 120);
        assert_eq!(result.matches(": hit").count(), 5);
        assert!(!result.contains("a:42-"));
        assert!(result.contains("capped at 120"));
    }

    #[test]
    fn grep_matches_per_line_in_every_mode_and_marks_adjacent_hits() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "header\r\nfoo\r\nfoo\r\n").unwrap();
        for (mode, expected) in [
            ("files", "a"),
            ("count", "a: 2"),
            ("matches", "a:1- header\na:2: foo\na:3: foo"),
        ] {
            let result = exec_grep(
                &json!({"pattern":"^foo$", "mode":mode, "context":1}),
                dir.path(),
            )
            .unwrap();
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn grep_limits_skip_nonmatching_files_and_count_the_right_units() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "miss\n").unwrap();
        fs::write(
            dir.path().join("b"),
            "before\nhit\nafter\ngap\nlast\nhit\nhit\n",
        )
        .unwrap();
        fs::write(dir.path().join("c"), "hit\n").unwrap();

        for (mode, expected, limit) in [
            ("files", "b\nc", 2),
            ("count", "b: 3\nc: 1", 2),
            ("matches", "b:1- before\nb:2: hit\nb:3- after\nc:1: hit", 2),
        ] {
            let result = exec_grep(
                &json!({"pattern":"^hit$", "mode":mode, "context":1, "limit":limit}),
                dir.path(),
            )
            .unwrap();
            if mode == "matches" {
                assert!(result.starts_with(&format!("{expected}\n")), "{result}");
                assert!(result.contains("limit 2 reached"), "{result}");
                assert!(result.contains("2 of 4 matches in 2 file(s)"), "{result}");
                assert!(result.contains("partly shown: b 1/3"), "{result}");
            } else {
                assert_eq!(result, expected);
            }
        }
    }

    #[test]
    fn grep_limit_takes_the_first_match_in_path_order() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("z.txt"), "hit\n").unwrap();
        fs::write(dir.path().join("a.txt"), "miss\nhit\nhit\n").unwrap();
        for (mode, first) in [
            ("files", "a.txt"),
            ("count", "a.txt: 2"),
            ("matches", "a.txt:2: hit"),
        ] {
            let output = exec_grep(
                &json!({"pattern":"^hit$", "mode":mode, "limit":1}),
                dir.path(),
            )
            .unwrap();
            assert_eq!(output.lines().next(), Some(first));
        }
    }

    #[test]
    fn grep_supports_matches_files_count_and_skips_binary() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn alpha_two() {}\n").unwrap();
        fs::write(dir.path().join("bin.dat"), b"\0\0alpha\0").unwrap();

        let matches = exec_grep(&json!({"pattern": "alpha"}), dir.path()).unwrap();
        assert!(matches.contains("a.rs:1: fn alpha() {}"));
        assert!(matches.contains("b.rs:1: fn alpha_two() {}"));
        assert!(!matches.contains("bin.dat"));

        let files = exec_grep(&json!({"pattern": "alpha", "mode": "files"}), dir.path()).unwrap();
        assert_eq!(files, "a.rs\nb.rs\n… (files not searched: 1 binary (NUL))");

        let count = exec_grep(&json!({"pattern": "fn ", "mode": "count"}), dir.path()).unwrap();
        assert!(count.contains("a.rs: 2"));
        assert!(count.contains("b.rs: 1"));
    }

    #[test]
    fn after_budget_excludes_matching_lines() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "hit\n".repeat(121) + "tail\n").unwrap();
        let out = exec_grep(&json!({"pattern":"hit","after":5,"limit":200}), dir.path()).unwrap();
        assert!(
            out.contains("122- tail") && !out.contains("capped at 120"),
            "{out}"
        );
    }

    #[test]
    fn grep_single_file_respects_glob_filter() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("example.txt"), "needle\n").unwrap();
        fs::write(dir.path().join("example.rs"), "needle\n").unwrap();

        let filtered_out = exec_grep(
            &json!({"pattern": "needle", "path": "example.txt", "glob": "*.rs"}),
            dir.path(),
        )
        .unwrap();
        assert!(filtered_out.starts_with("No files searched for 'needle'"));
        assert!(filtered_out.contains("excluded by glob"));

        let matched = exec_grep(
            &json!({"pattern": "needle", "path": "example.rs", "glob": "*.rs"}),
            dir.path(),
        )
        .unwrap();
        assert!(matched.contains("example.rs:1: needle"), "{matched}");
    }

    #[test]
    fn grep_distinguishes_unsearched_files_from_observed_misses() {
        let dir = tempfile::tempdir().unwrap();
        let mut binary = vec![b'a'; 8192];
        binary.extend_from_slice(b"\0needle");
        fs::write(dir.path().join("binary"), binary).unwrap();
        fs::write(dir.path().join("encoding"), b"\xffneedle").unwrap();
        fs::File::create(dir.path().join("large"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let args = json!({"pattern": "needle"});
        let skipped = exec_grep(&args, dir.path()).unwrap();
        assert!(skipped.starts_with("No files searched"), "{skipped}");
        assert!(
            skipped.contains("1 over 8 MiB, 1 binary (NUL), 1 invalid UTF-8"),
            "{skipped}"
        );
        fs::write(dir.path().join("empty"), "").unwrap();
        let partial = exec_grep(&args, dir.path()).unwrap();
        assert!(
            partial.starts_with("No matches for 'needle' in 1 searched file(s)."),
            "{partial}"
        );
        assert!(partial.contains("files not searched"), "{partial}");
        assert!(
            partial.contains("directory scope excludes hidden entries"),
            "{partial}"
        );
    }

    #[test]
    fn grep_distinguishes_path_access_and_traversal_errors() {
        let dir = tempfile::tempdir().unwrap();
        let error =
            exec_grep(&json!({"pattern": "needle", "path": "missing"}), dir.path()).unwrap_err();
        assert!(error.to_string().contains("Cannot access grep path"));

        fs::write(dir.path().join(".ignore"), "[z-a]\n").unwrap();
        fs::write(dir.path().join("file"), "other\n").unwrap();
        let result = exec_grep(&json!({"pattern": "needle"}), dir.path()).unwrap();
        assert!(result.contains("1 searched file(s)"), "{result}");
        assert!(result.contains("traversal error(s)"), "{result}");
        let glob = super::super::exec_glob(&json!({"pattern":"*"}), dir.path()).unwrap();
        assert!(glob.contains("walk error"), "{glob}");
        let layout = super::super::directory_summary(dir.path(), false).unwrap();
        assert!(layout.contains("walk error"), "{layout}");
    }

    #[test]
    fn grep_reports_walk_cap_when_truncated() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            fs::write(dir.path().join(format!("file_{i}.txt")), "other\n").unwrap();
        }
        let no_match =
            exec_grep_with_walk_cap(&json!({"pattern": "needle"}), dir.path(), 2).unwrap();
        assert!(
            no_match.contains("walk capped at 2 entries"),
            "expected walk cap notice on empty result, got: {no_match}"
        );

        for i in 0..5 {
            fs::write(dir.path().join(format!("file_{i}.txt")), "needle\n").unwrap();
        }
        let partial =
            exec_grep_with_walk_cap(&json!({"pattern": "needle", "limit": 1}), dir.path(), 2)
                .unwrap();
        assert!(partial.contains("limit 1 reached"), "{partial}");
        assert!(partial.contains("showing 1 of 2 matches"), "{partial}");
        assert!(
            partial.contains("walk capped at 2 entries"),
            "expected walk cap notice on partial result, got: {partial}"
        );
    }

    fn grep(dir: &Path, args: Value) -> String {
        exec_grep(&args, dir).unwrap()
    }

    #[test]
    fn grep_shares_a_small_limit_and_reports_what_it_hides() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "use_it();\n".repeat(9)).unwrap();
        fs::write(dir.path().join("b.rs"), "fn f() {\n    use_it();\n}\n").unwrap();
        fs::write(dir.path().join("c.rs"), "\nuse_it();\nfn use_it() {}\n").unwrap();
        let out = grep(dir.path(), json!({"pattern": "use_it", "limit": 4}));
        assert_eq!(
            out,
            "a.rs:1: use_it();\na.rs:2: use_it();\nb.rs:1= fn f()\nb.rs:2:     use_it();\nc.rs:2: use_it();\n\
             … (limit 4 reached: showing 4 of 12 matches in 3 file(s); \
             partly shown: a.rs 2/9, c.rs 1/2; defined at c.rs:3: fn use_it())"
        );
        let out = grep(
            dir.path(),
            json!({"pattern": "use_it", "mode": "files", "limit": 2}),
        );
        assert!(out.starts_with("a.rs\nb.rs\n"), "{out}");
        assert!(out.contains("showing 2 of 3 matching files"), "{out}");
    }

    #[test]
    fn grep_names_the_enclosing_definition_only_when_it_is_certain() {
        let dir = tempfile::tempdir().unwrap();
        let code = "\
impl Engine {
    fn first(
        &self,
    ) -> u8 {
        hit();
        hit()
    }

    hit!();
    fn second(&self) { hit() }
}

// hit
const TABLE: &[u8] = &[
    hit,
];
";
        fs::write(dir.path().join("a.rs"), code).unwrap();
        assert_eq!(
            grep(dir.path(), json!({"pattern": "hit"})),
            "a.rs:2= fn first( &self, ) -> u8\na.rs:5:         hit();\na.rs:6:         hit()\n\
             a.rs:9:     hit!();\na.rs:10:     fn second(&self) { hit() }\na.rs:13: // hit\n\
             a.rs:14= const TABLE\na.rs:15:     hit,"
        );
        fs::remove_file(dir.path().join("a.rs")).unwrap();
        fs::write(
            dir.path().join("a.py"),
            "class A:\n    def run(self):\n        if x:\n            hit\n    y = hit\nhit\n",
        )
        .unwrap();
        assert_eq!(
            grep(dir.path(), json!({"pattern": "hit"})),
            "a.py:2= fn run\na.py:4:             hit\na.py:5:     y = hit\na.py:6: hit"
        );
    }

    #[test]
    fn grep_shows_the_match_inside_a_long_line() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("{}needle{}", "界".repeat(5000), "x".repeat(5000));
        fs::write(dir.path().join("min.js"), line).unwrap();
        let out = grep(dir.path(), json!({"pattern": "needle"}));
        assert!(out.starts_with("min.js:1: …界"), "{out}");
        assert!(out.contains("needle") && out.ends_with('…'), "{out}");
        assert!(out.chars().count() < 330, "{out}");
    }

    #[test]
    fn grep_accepts_pcre_and_matches_across_lines() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.txt"),
            "foo bar\r\nfoo baz\r\nx x\r\nend\r\n",
        )
        .unwrap();
        for (pattern, expected) in [
            ("foo (?!bar)", "a.txt:2: foo baz"),
            (r"(\w) \1$", "a.txt:3: x x"),
            (r"baz\nx", "a.txt:2: foo baz\na.txt:3: x x"),
        ] {
            assert_eq!(grep(dir.path(), json!({"pattern": pattern})), expected);
        }
        fs::write(dir.path().join("a.txt"), "{\n".repeat(60) + "}").unwrap();
        let out = grep(dir.path(), json!({"pattern": r"(?s)\{.*\}"}));
        assert_eq!(out.lines().count(), MAX_SPAN_LINES + 1, "{out}");
        assert!(out.ends_with("… (match continues to line 61)"), "{out}");
        let error = exec_grep(&json!({"pattern": "(a)(?1)"}), dir.path()).unwrap_err();
        assert!(format!("{error:#}").contains("recursion is not supported"));
    }

    #[test]
    fn grep_explains_invalid_patterns_and_misses() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.rs"),
            "run(\n    first,\n    second,\n);\nfoo(x\n",
        )
        .unwrap();
        let out = grep(dir.path(), json!({"pattern": "foo(x"}));
        assert_eq!(
            out,
            "a.rs:5: foo(x\n… (not a valid regex (unclosed group), so it was searched as literal text)"
        );
        let out = grep(dir.path(), json!({"pattern": "FOO\\|bar"}));
        assert!(out.starts_with("No matches for"), "{out}");
        assert!(!out.contains("hint"), "no reading matches: {out}");
        let out = grep(dir.path(), json!({"pattern": "foo\\|bar"}));
        assert!(
            out.contains("\nhint: with | as alternation (foo|bar) there are 1 match(es) in 1 file(s), e.g. a.rs:5: foo(x"),
            "{out}"
        );
        let out = grep(
            dir.path(),
            json!({"pattern": "run(first, second)", "literal": true}),
        );
        assert!(out.contains("across lines"), "{out}");
        assert!(
            out.ends_with(
                "e.g. a.rs:1-4: run( ⏎ first, ⏎ second, ⏎ );\n… (directory scope excludes hidden entries, ignored entries, pruned directories and non-regular files)"
            ),
            "{out}"
        );
        fs::write(
            dir.path().join("a.rs"),
            "## Rates\n\nRates by weight\n\nx 1\n2\n3\n4\n5 y\n",
        )
        .unwrap();
        let out = grep(dir.path(), json!({"pattern": r"\b(\w+) \1\b"}));
        assert!(
            out.contains("e.g. a.rs:1-3: ## Rates ⏎ Rates by weight"),
            "{out}"
        );
        let out = grep(dir.path(), json!({"pattern": "x 1 2 3 4 5 y"}));
        assert!(out.contains("e.g. a.rs:5-9: x 1 ⏎ 2 ⏎ … ⏎ 5 y"), "{out}");
    }

    /// Calls that agents sent to the previous engine, which has no lookaround.
    #[test]
    fn grep_finds_lines_that_break_a_format() {
        let dir = tempfile::tempdir().unwrap();
        let good = "# Alder\n\nRegion: north. Service: bulk. Signed on 8 June 2024.\n\n\
            - less than 30 kg: EUR 1.25 per kg\n- over 30 kg: 85 cents per kilogram\n";
        fs::write(dir.path().join("alder_good.md"), good).unwrap();
        let bad = "Region: far north. Service: bulk. Signed on 8 June 2024.\n\
            Region: south. Service: bulk. Signed on 1 January 2021.\n\
            - over 30 kgs: 85 cents per kilogram\n- over 30 kg: 85 cents per kilogram \nFree text\n";
        fs::write(dir.path().join("birch_bad.md"), bad).unwrap();
        let cases = [
            (r"^(?!\s*$|#|Region:|Claims|Orders|\||- ).*", vec![5]),
            (
                r"^-(?! (?:less than \d+ kg|up to and including \d+ kg|from \d+ kg|over \d+ kg): (?:EUR \d+(?:\.\d+)? per (?:100 )?kg|\d+(?:\.\d+)? cents per kilogram)$)",
                vec![3, 4],
            ),
            (
                r"^Region: (?!((?:north|south|coastal|island|inland)\. Service: (?:parcel|pallet|bulk)\. Signed on \d{1,2} (?:January|February|March|April|May|June|July|August|September|October|November|December) \d{4}\.)$)|^Region: .*Signed on 1 January 2021\.$",
                vec![1, 2],
            ),
            (
                r"^[-] (?!(up to and including|less than|over|from) [0-9]+ kg: ((EUR [0-9]+\.[0-9]+ per (100 )?kg)|([0-9]+(\.[0-9]+)? cents per kilogram))$).*",
                vec![3, 4],
            ),
        ];
        for (pattern, expected) in cases {
            let out = grep(
                dir.path(),
                json!({"pattern": pattern, "glob": "{alder,birch}_*.md", "limit": 200}),
            );
            let expected: Vec<String> = expected
                .iter()
                .map(|n| format!("birch_bad.md:{n}: {}", bad.lines().nth(n - 1).unwrap()))
                .collect();
            assert_eq!(out, expected.join("\n"), "{pattern}");
        }
        fs::write(
            dir.path().join("__init__.py"),
            "def f():\n    return 1\nreturn_all = 2\n",
        )
        .unwrap();
        // `\s*` gives a space back, so only the possessive form skips line 2.
        for (pattern, expected) in [(r"^\s*(?!return).*", 2), (r"^\s*+(?!return).*", 1)] {
            let out = grep(
                dir.path(),
                json!({"pattern": pattern, "glob": "__init__.py", "mode": "count"}),
            );
            assert_eq!(out, format!("__init__.py: {expected}"), "{pattern}");
        }
    }

    #[test]
    fn grep_globs_combine_exclude_and_resolve_from_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        for path in ["src/a.rs", "src/gen/b.rs", "src/c.ts", "src/d.tsx"] {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "hit").unwrap();
        }
        for (path, glob, expected) in [
            (".", "*.rs,*.ts", "src/a.rs\nsrc/c.ts\nsrc/gen/b.rs"),
            (".", "*.{ts,tsx}", "src/c.ts\nsrc/d.tsx"),
            (".", "*.rs, !gen", "src/a.rs"),
            (".", "!src/gen/", "src/a.rs\nsrc/c.ts\nsrc/d.tsx"),
            ("src", "src/*.rs", "a.rs"),
            ("src", "gen/*.rs", "gen/b.rs"),
        ] {
            let args = json!({"pattern": "hit", "mode": "files", "path": path, "glob": glob});
            assert_eq!(grep(dir.path(), args), expected, "{glob} in {path}");
        }
        let out = grep(dir.path(), json!({"pattern": "hit", "glob": "*.go"}));
        assert!(out.contains("glob '*.go' accepts none of 4 files"), "{out}");
    }

    #[test]
    fn grep_reports_lines_it_could_not_decide() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), format!("{}bx\n", "a".repeat(60))).unwrap();
        let out = grep(dir.path(), json!({"pattern": r"^((a|aa)+)+\1b(?!x)"}));
        assert!(out.contains("1 line(s) undecided"), "{out}");
    }

    #[test]
    fn grep_results_do_not_depend_on_the_number_of_threads() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..1200 {
            let text = "hit\n".repeat(i % 3);
            fs::write(dir.path().join(format!("{i:04}")), text).unwrap();
        }
        let args = json!({"pattern": "hit", "limit": 5});
        let first = grep(dir.path(), args.clone());
        assert!(first.contains("of 1200 matches in 800 file(s)"), "{first}");
        assert!((0..5).all(|_| grep(dir.path(), args.clone()) == first));
    }
}
