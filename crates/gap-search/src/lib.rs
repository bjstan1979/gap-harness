//! Code search for agents: which lines of a file match a pattern.
//!
//! Plain regular expressions run on `regex-automata` over the whole buffer.
//! Lookarounds, backreferences and atomic groups are supported in two stages.
//! A regular over-approximation finds candidate lines at full speed, and an
//! exact engine decides only those lines. Every stage is bounded: lookarounds
//! take linear time and backtracking stops at a step limit that is reported.
//!
//! Choosing an engine from the features of a pattern, scanning for literals
//! first and reporting an exhausted step limit follow ideas from `regexr`
//! (<https://github.com/ml-rust/regexr>). No code is shared.
mod engine;
mod program;
mod syntax;

pub use engine::Budget;
use engine::Session;
use program::Compiled;
use regex_automata::{Input, meta};
use regex_syntax::hir::{
    Capture, Class, ClassBytes, ClassBytesRange, ClassUnicode, ClassUnicodeRange, Hir, HirKind,
    Look, Repetition,
};
use std::fmt;
use std::ops::Range;
use std::sync::OnceLock;

/// Steps one line may use before it is reported as undecided.
fn line_steps(len: usize) -> u64 {
    8_000_000 + 32 * len as u64
}
const SIZE_LIMIT: usize = 10 << 20;

/// The step limit ran out before the search was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Exhausted;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Not a regular expression in any supported dialect.
    Syntax,
    /// Valid in PCRE, but not implemented.
    Unsupported,
    TooLarge,
}

#[derive(Debug, Clone)]
pub struct CompileError {
    pub kind: ErrorKind,
    message: String,
}

impl CompileError {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CompileError {}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub ignore_case: bool,
    /// Take the pattern as plain text.
    pub literal: bool,
    /// Let a match span lines even if the pattern does not name a line break.
    pub across_lines: bool,
}

/// A match, in zero-based lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub line: usize,
    /// Lines covered, at least 1.
    pub lines: usize,
}

/// What a search could not decide.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Lines given up on at the step limit.
    pub undecided: usize,
    /// The budget ran out, so the rest of the text was not searched.
    pub incomplete: bool,
}

enum Exact {
    Regular {
        hir: Hir,
        regex: OnceLock<meta::Regex>,
    },
    Extended(Compiled),
}

pub struct Pattern {
    exact: Exact,
    /// Finds candidates. None: every line, or the whole text, is a candidate.
    driver: Option<meta::Regex>,
    across_lines: bool,
    /// Preserve CRLF when the pattern explicitly refers to a carriage return.
    names_cr: bool,
}

impl Pattern {
    pub fn new(source: &str, options: Options) -> Result<Self, CompileError> {
        let text;
        let source = if options.literal {
            text = regex_syntax::escape(source);
            &text
        } else {
            source
        };
        let names_cr = names_character(source, '\r');
        let mixed;
        let source = if names_cr && !options.literal {
            mixed = expand_implicit_lf(source);
            mixed.as_ref()
        } else {
            source
        };
        let parse = |multi_line| {
            regex_syntax::ParserBuilder::new()
                .case_insensitive(options.ignore_case)
                .multi_line(multi_line)
                .build()
                .parse(source)
                .ok()
        };
        let mut extended = None;
        if let Some(hir) = parse(false) {
            // `regex-syntax` reads the possessive `a++` as `(a+)+`.
            if ["++", "*+", "?+", "}+"].iter().any(|q| source.contains(q)) {
                extended = syntax::parse(source, options.ignore_case)
                    .ok()
                    .filter(|p| !syntax::is_regular(&p.node));
            }
            if extended.is_none() {
                // HIR folds alternations and classes together, losing whether a
                // newline was explicitly written (as opposed to part of \s).
                if options.across_lines
                    || names_line_break(&hir)
                    || (names_character(source, '\n')
                        && syntax::parse(source, options.ignore_case)
                            .is_ok_and(|parsed| parsed.crosses_lines))
                {
                    let hir = parse(true).unwrap_or(hir);
                    return Self::regular(hir, true, names_cr);
                }
                return Self::regular(hir, false, names_cr);
            }
        }
        let parsed = match extended {
            Some(parsed) => parsed,
            None => syntax::parse(source, options.ignore_case)?,
        };
        let across_lines = options.across_lines || parsed.crosses_lines;
        if syntax::is_regular(&parsed.node) {
            return Self::regular(
                syntax::over_approximate(&parsed.node),
                across_lines,
                names_cr,
            );
        }
        let compiled = program::compile(&parsed.node)?;
        let wide = syntax::over_approximate(&parsed.node);
        let driver = if across_lines {
            build(&wide).ok()
        } else {
            // The longest mandatory match rejects the most lines.
            let mut best = syntax::required(&parsed.node);
            best.insert(0, wide);
            best.iter()
                .map(line_bound)
                .filter(|hir| hir.properties().minimum_len().is_none_or(|n| n > 0))
                .max_by_key(|hir| hir.properties().minimum_len())
                .and_then(|hir| build(&hir).ok())
        };
        Ok(Self {
            exact: Exact::Extended(compiled),
            driver,
            across_lines,
            names_cr,
        })
    }

    fn regular(hir: Hir, across_lines: bool, names_cr: bool) -> Result<Self, CompileError> {
        let driver = if across_lines {
            build(&hir)?
        } else {
            build(&line_bound(&hir))?
        };
        Ok(Self {
            exact: Exact::Regular {
                hir,
                regex: OnceLock::new(),
            },
            driver: Some(driver),
            across_lines,
            names_cr,
        })
    }

    /// Matches may span lines.
    pub fn is_across_lines(&self) -> bool {
        self.across_lines
    }

    pub fn engine(&self) -> &'static str {
        match &self.exact {
            Exact::Regular { .. } => "automaton",
            Exact::Extended(c) if c.backtracks => "bounded backtracking",
            Exact::Extended(_) => "linear lookaround",
        }
    }

    /// A copy for another thread. Regex scratch space is not shared with it.
    pub fn fork(&self) -> Forked<'_> {
        Forked {
            pattern: self,
            driver: self.driver.clone(),
        }
    }

    /// Report hits in order until `visit` returns false.
    pub fn search(
        &self,
        text: &str,
        budget: &mut Budget,
        visit: impl FnMut(Hit) -> bool,
    ) -> Outcome {
        self.search_with(self.driver.as_ref(), text, budget, visit)
    }

    /// Whether `text`, taken as a single line, matches.
    pub fn is_match(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    /// Byte range of the first match in a single line.
    pub fn find(&self, line: &str) -> Option<Range<usize>> {
        self.find_exact(line, &mut Budget::new(line_steps(line.len())))
            .ok()
            .flatten()
    }

    fn find_exact(
        &self,
        line: &str,
        budget: &mut Budget,
    ) -> Result<Option<Range<usize>>, Exhausted> {
        match &self.exact {
            Exact::Regular { hir, regex } => {
                // The driver accepted a superset of this expression before.
                let regex = match regex.get() {
                    Some(regex) => regex,
                    None => match build(hir) {
                        Ok(built) => regex.get_or_init(|| built),
                        Err(_) => return Err(Exhausted),
                    },
                };
                Ok(regex.find(line).map(|m| m.range()))
            }
            Exact::Extended(compiled) => Ok(Session::new(compiled, line, budget)?
                .find(0, budget)?
                .map(|(start, end)| start..end)),
        }
    }

    fn search_with(
        &self,
        driver: Option<&meta::Regex>,
        text: &str,
        budget: &mut Budget,
        visit: impl FnMut(Hit) -> bool,
    ) -> Outcome {
        if !self.across_lines {
            return self.search_lines(driver, text, budget, visit);
        }
        // `\n` in a pattern should also find CRLF line breaks.
        if !self.names_cr && text.contains("\r\n") {
            return self.search_text(driver, &text.replace("\r\n", "\n"), budget, visit);
        }
        self.search_text(driver, text, budget, visit)
    }

    fn search_lines(
        &self,
        driver: Option<&meta::Regex>,
        text: &str,
        budget: &mut Budget,
        mut visit: impl FnMut(Hit) -> bool,
    ) -> Outcome {
        let bytes = text.as_bytes();
        let mut outcome = Outcome::default();
        // Without `\r` the driver of a regular pattern is exact line by line.
        let check =
            matches!(self.exact, Exact::Extended(_)) || memchr::memchr(b'\r', bytes).is_some();
        let mut at = 0;
        let mut line = 0;
        // `at` is always the start of a line. A final `\n` starts no new one.
        while at < bytes.len() {
            let mut start = at;
            if let Some(driver) = driver {
                let input = Input::new(text).range(at..).earliest(true);
                let Some(found) = driver.search_half(&input) else {
                    break;
                };
                // The match has no line break, so its end is on the same line.
                let end = found.offset();
                start = memchr::memrchr(b'\n', &bytes[at..end]).map_or(at, |i| at + i + 1);
                if start == bytes.len() {
                    break;
                }
                line += memchr::memchr_iter(b'\n', &bytes[at..start]).count();
            }
            let end = memchr::memchr(b'\n', &bytes[start..]).map(|i| start + i);
            let content = match end {
                Some(end) if end > start && bytes[end - 1] == b'\r' => start..end - 1,
                Some(end) => start..end,
                None => start..bytes.len(),
            };
            let hit = if check {
                let mut part = budget.take(line_steps(content.len()));
                let found = self.find_exact(&text[content], &mut part);
                budget.give_back(part);
                match found {
                    Ok(found) => found.is_some(),
                    Err(Exhausted) => {
                        outcome.undecided += 1;
                        if budget.is_empty() {
                            outcome.incomplete = true;
                            break;
                        }
                        false
                    }
                }
            } else {
                true
            };
            if hit && !visit(Hit { line, lines: 1 }) {
                break;
            }
            let Some(end) = end else { break };
            at = end + 1;
            line += 1;
        }
        outcome
    }

    fn search_text(
        &self,
        driver: Option<&meta::Regex>,
        text: &str,
        budget: &mut Budget,
        mut visit: impl FnMut(Hit) -> bool,
    ) -> Outcome {
        let exhausted = Outcome {
            undecided: 0,
            incomplete: true,
        };
        let bytes = text.as_bytes();
        let mut session = None;
        let (mut at, mut counted, mut line) = (0, 0, 0);
        loop {
            let candidate = match driver {
                Some(driver) => match driver.find(Input::new(text).range(at..)) {
                    Some(m) => m.range(),
                    None => break,
                },
                None => at..at,
            };
            let found = match &self.exact {
                Exact::Regular { .. } => candidate,
                Exact::Extended(compiled) => {
                    if session.is_none() {
                        match Session::new(compiled, text, budget) {
                            Ok(new) => session = Some(new),
                            Err(Exhausted) => return exhausted,
                        }
                    }
                    let Some(session) = &session else { break };
                    // No exact match starts before the first candidate.
                    match session.find(candidate.start, budget) {
                        Ok(Some((start, end))) => start..end,
                        Ok(None) => break,
                        Err(Exhausted) => return exhausted,
                    }
                }
            };
            if found.start == bytes.len() && (bytes.is_empty() || bytes.ends_with(b"\n")) {
                break;
            }
            line += memchr::memchr_iter(b'\n', &bytes[counted..found.start]).count();
            counted = found.start;
            // A match that ends with `\n` does not cover the following line.
            let last = found.end.max(found.start + 1) - 1;
            let inner = bytes.get(found.start..last).unwrap_or_default();
            let lines = 1 + memchr::memchr_iter(b'\n', inner).count();
            if !visit(Hit { line, lines }) {
                break;
            }
            // Continue on the next line, as one line is reported once.
            let Some(end) = memchr::memchr(b'\n', &bytes[last.min(bytes.len())..]) else {
                break;
            };
            at = last + end + 1;
            if at >= bytes.len() {
                break;
            }
        }
        Outcome::default()
    }
}

/// A [`Pattern`] with scratch space of its own.
pub struct Forked<'a> {
    pattern: &'a Pattern,
    driver: Option<meta::Regex>,
}

impl Forked<'_> {
    pub fn search(
        &self,
        text: &str,
        budget: &mut Budget,
        visit: impl FnMut(Hit) -> bool,
    ) -> Outcome {
        self.pattern
            .search_with(self.driver.as_ref(), text, budget, visit)
    }
}

/// Another reading of a pattern that found nothing.
pub struct Variant {
    pub label: &'static str,
    /// The pattern to send for this reading, if it differs from the original.
    pub source: Option<String>,
    pub pattern: Pattern,
}

/// Readings worth trying after a miss, most specific first.
pub fn variants(source: &str, options: Options) -> Vec<Variant> {
    let mut out = Vec::new();
    let mut add = |label, text: Option<String>, options| {
        if let Ok(pattern) = Pattern::new(text.as_deref().unwrap_or(source), options) {
            out.push(Variant {
                label,
                source: text,
                pattern,
            });
        }
    };
    let escaped = regex_syntax::escape(source);
    let has_syntax = escaped != source;
    if !options.literal && source.contains("\\|") {
        add("with | as alternation", Some(from_basic(source)), options);
    }
    if !options.literal && has_syntax {
        let literal = Options {
            literal: true,
            ..options
        };
        add("with literal:true", None, literal);
    }
    if options.literal && has_syntax {
        let regex = Options {
            literal: false,
            ..options
        };
        add("with literal:false", None, regex);
    }
    if !options.ignore_case && source.chars().any(char::is_alphabetic) {
        let ignore_case = Options {
            ignore_case: true,
            ..options
        };
        add("with case_insensitive:true", None, ignore_case);
    }
    let flexible = if options.literal {
        any_layout(source)
    } else if !source.contains('[') {
        source.split_whitespace().collect::<Vec<_>>().join("\\s+")
    } else {
        source.to_owned()
    };
    if flexible != source && flexible != escaped {
        let options = Options {
            literal: false,
            across_lines: true,
            ..options
        };
        add(
            "with any whitespace, also across lines",
            Some(flexible),
            options,
        );
    }
    out
}

/// Plain code as a pattern that survives a formatter: any whitespace, and line
/// breaks or a trailing comma inside brackets.
fn any_layout(source: &str) -> String {
    let mut out = String::new();
    let mut chars = source.trim().chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            out.push_str("\\s+");
            continue;
        }
        if matches!(c, ')' | ']') && !out.is_empty() {
            out.push_str(",?\\s*");
        }
        out.push_str(&regex_syntax::escape(c.encode_utf8(&mut [0; 4])));
        if matches!(c, '(' | '[') && chars.peek().is_some_and(|c| !c.is_whitespace()) {
            out.push_str("\\s*");
        }
    }
    out
}

/// Swap the operators that basic regular expressions, the default of GNU grep,
/// write with a backslash.
fn from_basic(source: &str) -> String {
    let basic_groups = source.contains("\\(");
    let mut out = String::new();
    let mut chars = source.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('|') => out.push('|'),
                Some(c @ ('(' | ')')) if basic_groups => out.push(c),
                Some(c) => out.extend(['\\', c]),
                None => out.push('\\'),
            },
            '(' | ')' if basic_groups => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out
}

fn build(hir: &Hir) -> Result<meta::Regex, CompileError> {
    let config = meta::Config::new()
        .nfa_size_limit(Some(SIZE_LIMIT))
        .hybrid_cache_capacity(2 << 20);
    meta::Builder::new()
        .configure(config)
        .build_from_hir(hir)
        .map_err(|e| CompileError::new(ErrorKind::TooLarge, e.to_string()))
}

/// Visit explicit CR/LF atoms, skipping escaped backslashes and negated classes.
fn line_atoms(source: &str, mut visit: impl FnMut(char, Range<usize>, bool) -> bool) -> bool {
    let mut chars = source.chars();
    let mut depth = 0usize;
    let mut excluded = None;
    while let Some(c) = chars.next() {
        let start = source.len() - chars.as_str().len() - c.len_utf8();
        let ch = match c {
            '[' => {
                depth += 1;
                if excluded.is_none() && chars.as_str().starts_with('^') {
                    excluded = Some(depth);
                }
                continue;
            }
            ']' => {
                if excluded == Some(depth) {
                    excluded = None;
                }
                depth = depth.saturating_sub(1);
                continue;
            }
            '\r' | '\n' => c,
            '\\' => match chars.next() {
                Some('r') => '\r',
                Some('n') => '\n',
                Some(kind @ ('x' | 'u' | 'U')) => {
                    let rest = chars.as_str();
                    let (digits, width) = if let Some(body) = rest.strip_prefix('{') {
                        let Some((digits, _)) = body.split_once('}') else {
                            continue;
                        };
                        (digits, digits.len() + 2)
                    } else {
                        let n = match kind {
                            'x' => 2,
                            'u' => 4,
                            _ => 8,
                        };
                        (rest.get(..n).unwrap_or(""), n)
                    };
                    let ch = match u32::from_str_radix(digits, 16) {
                        Ok(10) => '\n',
                        Ok(13) => '\r',
                        _ => continue,
                    };
                    chars = rest[width..].chars();
                    ch
                }
                _ => continue,
            },
            _ => continue,
        };
        if excluded.is_none() && visit(ch, start..source.len() - chars.as_str().len(), depth != 0) {
            return true;
        }
    }
    false
}

fn names_character(source: &str, target: char) -> bool {
    line_atoms(source, |ch, _, _| ch == target)
}

/// Explicit CR requires raw input. Make other LF atoms accept either line
/// ending locally, preserving quantifier scope and capture numbering.
fn expand_implicit_lf(source: &str) -> std::borrow::Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut cr_end = None;
    line_atoms(source, |ch, span, in_class| {
        if in_class {
            return false;
        }
        if ch == '\r' {
            cr_end = Some(span.end);
        } else if !cr_end
            .is_some_and(|end| matches!(&source[end..span.start], "" | "?" | "*" | "+"))
        {
            out.push_str(&source[copied..span.start]);
            out.push_str(r"(?:\r?\n)");
            copied = span.end;
        }
        false
    });
    if copied == 0 {
        return source.into();
    }
    out.push_str(&source[copied..]);
    out.into()
}

/// The pattern can only mean a match across lines: it contains `\n` or a
/// class of any character, such as `[\s\S]` or `.` under `(?s)`.
fn names_line_break(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(lit) => lit.0.contains(&b'\n'),
        HirKind::Class(Class::Unicode(class)) => {
            syntax::is_any_char(class)
                || class.ranges().iter().any(|r| r.start() == '\n')
                    && class
                        .ranges()
                        .iter()
                        .all(|r| matches!((r.start(), r.end()), ('\n', '\n') | ('\r', '\r')))
        }
        HirKind::Repetition(rep) => names_line_break(&rep.sub),
        HirKind::Capture(cap) => names_line_break(&cap.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().any(names_line_break),
        _ => false,
    }
}

/// Rewrite an expression for single lines to scan a whole buffer. It keeps
/// every match inside a line, loses the ones with a line break and anchors at
/// any line. CRLF anchors accept a little too much around a stray `\r`.
fn line_bound(hir: &Hir) -> Hir {
    match hir.kind() {
        HirKind::Empty => Hir::empty(),
        HirKind::Literal(lit) if lit.0.contains(&b'\n') => Hir::fail(),
        HirKind::Literal(lit) => Hir::literal(lit.0.clone()),
        HirKind::Class(Class::Unicode(class)) => {
            let mut class = class.clone();
            class.difference(&ClassUnicode::new([ClassUnicodeRange::new('\n', '\n')]));
            Hir::class(Class::Unicode(class))
        }
        HirKind::Class(Class::Bytes(class)) => {
            let mut class = class.clone();
            class.difference(&ClassBytes::new([ClassBytesRange::new(b'\n', b'\n')]));
            Hir::class(Class::Bytes(class))
        }
        HirKind::Look(Look::Start | Look::StartLF) => Hir::look(Look::StartCRLF),
        HirKind::Look(Look::End | Look::EndLF) => Hir::look(Look::EndCRLF),
        HirKind::Look(look) => Hir::look(*look),
        HirKind::Repetition(rep) => Hir::repetition(Repetition {
            min: rep.min,
            max: rep.max,
            greedy: rep.greedy,
            sub: Box::new(line_bound(&rep.sub)),
        }),
        HirKind::Capture(cap) => Hir::capture(Capture {
            index: cap.index,
            name: cap.name.clone(),
            sub: Box::new(line_bound(&cap.sub)),
        }),
        HirKind::Concat(subs) => Hir::concat(subs.iter().map(line_bound).collect()),
        HirKind::Alternation(subs) => Hir::alternation(subs.iter().map(line_bound).collect()),
    }
}
