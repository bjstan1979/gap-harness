//! Parser for the PCRE constructs that `regex-syntax` rejects.
//!
//! Only patterns that `regex-syntax` refuses get here, so this parser follows
//! PCRE where the two dialects disagree, e.g. `{` without a valid count is a
//! literal and `[` inside a class needs no escape. Escapes and classes are
//! handed back to `regex-syntax`, which keeps one set of Unicode tables.
use crate::{CompileError, ErrorKind};
use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, Hir, HirKind, Look};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_DEPTH: usize = 120;

#[derive(Debug, PartialEq)]
pub(crate) struct CharSet {
    ascii: u128,
    /// Sorted ranges that reach beyond ASCII.
    wide: Vec<(char, char)>,
}

impl CharSet {
    fn new(class: &ClassUnicode) -> Self {
        let mut ascii = 0u128;
        let mut wide = Vec::new();
        for r in class.ranges() {
            for c in r.start() as u32..=(r.end() as u32).min(127) {
                ascii |= 1 << c;
            }
            if !r.end().is_ascii() {
                wide.push((r.start(), r.end()));
            }
        }
        Self { ascii, wide }
    }

    pub fn contains(&self, c: char) -> bool {
        if c.is_ascii() {
            return self.ascii >> (c as u32) & 1 == 1;
        }
        let i = self.wide.partition_point(|&(_, end)| end < c);
        self.wide.get(i).is_some_and(|&(start, _)| start <= c)
    }

    fn to_class(&self) -> ClassUnicode {
        let ascii = (0..128u8)
            .filter(|b| self.ascii >> b & 1 == 1)
            .map(|b| ClassUnicodeRange::new(b as char, b as char));
        let wide = self.wide.iter().map(|&(a, b)| ClassUnicodeRange::new(a, b));
        ClassUnicode::new(ascii.chain(wide))
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Node {
    Empty,
    Char(char),
    Set(Arc<CharSet>),
    Assert(Look),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greedy: bool,
    },
    Capture(usize, Box<Node>),
    Look {
        ahead: bool,
        negative: bool,
        node: Box<Node>,
    },
    Atomic(Box<Node>),
    Backref {
        group: usize,
        ignore_case: bool,
    },
}

#[derive(Debug)]
pub(crate) struct Parsed {
    pub node: Node,
    /// The pattern asks for a line break, so it can only match across lines.
    pub crosses_lines: bool,
}

#[derive(Clone, Copy)]
struct Flags {
    ignore_case: bool,
    multi_line: bool,
    dot_all: bool,
    verbose: bool,
    swap_greed: bool,
}

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    flags: Flags,
    groups: usize,
    names: HashMap<String, usize>,
    /// Checked once the number of groups is known.
    refs: Vec<usize>,
    named_refs: Vec<(String, usize)>,
    depth: usize,
    crosses_lines: bool,
    source: &'a str,
}

fn syntax<T>(message: impl Into<String>) -> Result<T, CompileError> {
    Err(CompileError::new(ErrorKind::Syntax, message))
}

fn unsupported<T>(what: &str) -> Result<T, CompileError> {
    Err(CompileError::new(
        ErrorKind::Unsupported,
        format!("{what} is not supported"),
    ))
}

pub(crate) fn parse(source: &str, ignore_case: bool) -> Result<Parsed, CompileError> {
    let mut p = Parser {
        chars: source.chars().collect(),
        pos: 0,
        flags: Flags {
            ignore_case,
            multi_line: true,
            dot_all: false,
            verbose: false,
            swap_greed: false,
        },
        groups: 0,
        names: HashMap::new(),
        refs: Vec::new(),
        named_refs: Vec::new(),
        depth: 0,
        crosses_lines: false,
        source,
    };
    let mut node = p.alternation()?;
    if p.pos < p.chars.len() {
        return syntax("unopened group: unexpected ')'");
    }
    if let Some(n) = p.refs.iter().find(|&&n| n == 0 || n > p.groups) {
        return syntax(format!("backreference to missing group {n}"));
    }
    let mut targets = HashMap::new();
    for (name, placeholder) in &p.named_refs {
        match p.names.get(name) {
            Some(&group) => targets.insert(*placeholder, group),
            None => return syntax(format!("backreference to unknown group '{name}'")),
        };
    }
    resolve_names(&mut node, &targets);
    Ok(Parsed {
        node,
        crosses_lines: p.crosses_lines,
    })
}

/// Named references are parsed with an id past any real group number.
const NAME_BASE: usize = 1 << 32;

fn resolve_names(node: &mut Node, targets: &HashMap<usize, usize>) {
    match node {
        Node::Backref { group, .. } => {
            if let Some(&target) = targets.get(group) {
                *group = target;
            }
        }
        Node::Concat(nodes) | Node::Alt(nodes) => {
            nodes.iter_mut().for_each(|n| resolve_names(n, targets))
        }
        Node::Repeat { node, .. }
        | Node::Capture(_, node)
        | Node::Look { node, .. }
        | Node::Atomic(node) => resolve_names(node, targets),
        Node::Empty | Node::Char(_) | Node::Set(_) | Node::Assert(_) => {}
    }
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn eat(&mut self, text: &str) -> bool {
        let n = text.chars().count();
        let found = self
            .chars
            .get(self.pos..self.pos + n)
            .is_some_and(|s| s.iter().copied().eq(text.chars()));
        if found {
            self.pos += n;
        }
        found
    }

    fn until(&mut self, end: char, what: &str) -> Result<String, CompileError> {
        let rest = &self.chars[self.pos..];
        let Some(n) = rest.iter().position(|&c| c == end) else {
            return syntax(format!("unclosed {what}"));
        };
        let text = rest[..n].iter().collect();
        self.pos += n + 1;
        Ok(text)
    }

    fn alternation(&mut self) -> Result<Node, CompileError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(CompileError::new(
                ErrorKind::TooLarge,
                "groups are nested too deeply",
            ));
        }
        let mut branches = Vec::new();
        loop {
            branches.push(self.concat()?);
            if !self.eat("|") {
                break;
            }
        }
        self.depth -= 1;
        Ok(if branches.len() == 1 {
            branches.remove(0)
        } else {
            Node::Alt(branches)
        })
    }

    fn concat(&mut self) -> Result<Node, CompileError> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if matches!(c, '|' | ')') {
                break;
            }
            if self.flags.verbose {
                if c.is_whitespace() {
                    self.pos += 1;
                    continue;
                }
                if c == '#' {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                    continue;
                }
            }
            if self.eat("\\Q") {
                while self.pos < self.chars.len() && !self.eat("\\E") {
                    let c = self.chars[self.pos];
                    self.pos += 1;
                    items.push(self.literal(c)?);
                }
                continue;
            }
            if self.eat("\\E") {
                continue;
            }
            let atom = self.atom()?;
            items.push(self.quantified(atom)?);
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.remove(0),
            _ => Node::Concat(items),
        })
    }

    fn quantified(&mut self, atom: Option<Node>) -> Result<Node, CompileError> {
        let start = self.pos;
        let Some((min, max)) = self.quantifier() else {
            return Ok(atom.unwrap_or(Node::Empty));
        };
        let Some(atom) = atom else {
            self.pos = start;
            return syntax("quantifier has nothing to repeat");
        };
        if max.is_some_and(|max| max < min) {
            return syntax("quantifier range is out of order");
        }
        let lazy = self.eat("?");
        let possessive = !lazy && self.eat("+");
        let node = Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy: possessive || lazy == self.flags.swap_greed,
        };
        if self.quantifier().is_some() {
            return syntax("quantifier has nothing to repeat");
        }
        Ok(if possessive {
            Node::Atomic(Box::new(node))
        } else {
            node
        })
    }

    /// A brace that does not hold a count is an ordinary character, as in PCRE.
    fn quantifier(&mut self) -> Option<(u32, Option<u32>)> {
        let found = match self.peek()? {
            '*' => (0, None),
            '+' => (1, None),
            '?' => (0, Some(1)),
            '{' => {
                let end = self.chars[self.pos..].iter().position(|&c| c == '}')?;
                let body: String = self.chars[self.pos + 1..self.pos + end].iter().collect();
                let count = |s: &str| {
                    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        .then(|| s.parse::<u32>().ok())
                        .flatten()
                };
                let range = match body.split_once(',') {
                    None => count(&body).map(|n| (n, Some(n)))?,
                    Some((min, "")) => (count(min)?, None),
                    Some(("", max)) => (0, Some(count(max)?)),
                    Some((min, max)) => (count(min)?, Some(count(max)?)),
                };
                self.pos += end;
                range
            }
            _ => return None,
        };
        self.pos += 1;
        Some(found)
    }

    /// None is a directive, such as `(?i)` or a comment, that cannot be repeated.
    fn atom(&mut self) -> Result<Option<Node>, CompileError> {
        let c = self.chars[self.pos];
        let start = self.pos;
        self.pos += 1;
        Ok(Some(match c {
            '(' => return self.group(),
            '[' => self.class()?,
            '.' => {
                self.crosses_lines |= self.flags.dot_all;
                self.leaf(if self.flags.dot_all {
                    "(?s:.)"
                } else {
                    "[^\\n]"
                })?
            }
            '^' if self.flags.multi_line => Node::Assert(Look::StartLF),
            '^' => Node::Assert(Look::Start),
            '$' if self.flags.multi_line => Node::Assert(Look::EndLF),
            '$' => Node::Alt(vec![
                Node::Assert(Look::End),
                Node::Look {
                    ahead: true,
                    negative: false,
                    node: Box::new(Node::Concat(vec![
                        Node::Char('\n'),
                        Node::Assert(Look::End),
                    ])),
                },
            ]),
            '*' | '+' | '?' => {
                self.pos = start;
                return Ok(None);
            }
            '\\' => return self.escape().map(Some),
            c => self.literal(c)?,
        }))
    }

    fn literal(&mut self, c: char) -> Result<Node, CompileError> {
        self.crosses_lines |= c == '\n';
        if self.flags.ignore_case && !c.is_ascii_digit() && c.is_alphabetic() {
            return self.leaf(&c.to_string());
        }
        Ok(Node::Char(c))
    }

    fn group(&mut self) -> Result<Option<Node>, CompileError> {
        let flags = self.flags;
        let wrap: Box<dyn FnOnce(Node) -> Node> = if !self.eat("?") {
            if self.peek() == Some('*') {
                return unsupported("a backtracking verb such as (*SKIP)");
            }
            self.capture()
        } else if self.eat("#") {
            self.until(')', "comment")?;
            return Ok(None);
        } else if self.eat(":") {
            Box::new(|n| n)
        } else if self.eat("=") {
            look(true, false)
        } else if self.eat("!") {
            look(true, true)
        } else if self.eat("<=") {
            look(false, false)
        } else if self.eat("<!") {
            look(false, true)
        } else if self.eat(">") {
            Box::new(|n| Node::Atomic(Box::new(n)))
        } else if self.eat("P=") {
            let name = self.until(')', "group")?;
            return Ok(Some(self.named_ref(name)));
        } else if self.eat("P<") || self.eat("<") {
            self.named('>')?
        } else if self.eat("'") {
            self.named('\'')?
        } else if self.eat("|") {
            return unsupported("a branch reset group (?|...)");
        } else if self.eat("(") {
            return unsupported("a conditional group (?(...)...)");
        } else if self.eat("R")
            || self.eat("&")
            || self.eat("P>")
            || self.peek().is_some_and(|c| c.is_ascii_digit())
        {
            return unsupported("recursion");
        } else if self.inline_flags()? {
            // `(?i)` lasts until the enclosing group ends.
            return Ok(None);
        } else {
            Box::new(|n| n)
        };
        let node = self.alternation()?;
        if !self.eat(")") {
            return syntax("unclosed group");
        }
        self.flags = flags;
        Ok(Some(wrap(node)))
    }

    fn capture(&mut self) -> Box<dyn FnOnce(Node) -> Node> {
        self.groups += 1;
        let index = self.groups;
        Box::new(move |n| Node::Capture(index, Box::new(n)))
    }

    fn named(&mut self, end: char) -> Result<Box<dyn FnOnce(Node) -> Node>, CompileError> {
        let name = self.until(end, "group name")?;
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return syntax("invalid group name");
        }
        if self.names.insert(name, self.groups + 1).is_some() {
            return syntax("duplicate group name");
        }
        Ok(self.capture())
    }

    /// True for `(?flags)`, false for `(?flags:`.
    fn inline_flags(&mut self) -> Result<bool, CompileError> {
        let mut on = true;
        while let Some(c) = self.peek() {
            self.pos += 1;
            match c {
                '-' => on = false,
                'i' => self.flags.ignore_case = on,
                'm' => self.flags.multi_line = on,
                's' => self.flags.dot_all = on,
                'x' => self.flags.verbose = on,
                'U' => self.flags.swap_greed = on,
                // Unicode is always on, CRLF is handled by the line scanner.
                'u' | 'R' if on => {}
                ')' => return Ok(true),
                ':' => return Ok(false),
                _ => return syntax(format!("unrecognized group or flag '(?{c}'")),
            }
        }
        syntax("unclosed group")
    }

    fn named_ref(&mut self, name: String) -> Node {
        let group = NAME_BASE + self.named_refs.len();
        self.named_refs.push((name, group));
        Node::Backref {
            group,
            ignore_case: self.flags.ignore_case,
        }
    }

    fn numbered_ref(&mut self, group: usize) -> Node {
        self.refs.push(group);
        Node::Backref {
            group,
            ignore_case: self.flags.ignore_case,
        }
    }

    fn escape(&mut self) -> Result<Node, CompileError> {
        let Some(c) = self.peek() else {
            return syntax("pattern ends with a lone backslash");
        };
        self.pos += 1;
        Ok(match c {
            '1'..='9' => {
                let mut n = c as usize - '0' as usize;
                while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
                    if n > 99 {
                        break;
                    }
                    n = n * 10 + d as usize;
                    self.pos += 1;
                }
                self.numbered_ref(n)
            }
            'k' => {
                let end = match self.peek() {
                    Some('<') => '>',
                    Some('{') => '}',
                    Some('\'') => '\'',
                    _ => return syntax("\\k needs a group name"),
                };
                self.pos += 1;
                let name = self.until(end, "group reference")?;
                self.named_ref(name)
            }
            'g' => {
                let body = if self.eat("{") {
                    self.until('}', "group reference")?
                } else if matches!(self.peek(), Some('<' | '\'')) {
                    return unsupported("recursion");
                } else {
                    let start = self.pos;
                    self.eat("-");
                    while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                        self.pos += 1;
                    }
                    self.chars[start..self.pos].iter().collect()
                };
                match body.parse::<i64>() {
                    Ok(n) if n < 0 => match (self.groups as i64 + 1).checked_add(n) {
                        Some(n) if n > 0 => self.numbered_ref(n as usize),
                        _ => return syntax("relative reference to a missing group"),
                    },
                    Ok(n) => self.numbered_ref(n as usize),
                    Err(_) if body.is_empty() => return syntax("\\g needs a group"),
                    Err(_) => self.named_ref(body),
                }
            }
            'A' => Node::Assert(Look::Start),
            'z' => Node::Assert(Look::End),
            'Z' => Node::Alt(vec![
                Node::Assert(Look::End),
                Node::Look {
                    ahead: true,
                    negative: false,
                    node: Box::new(Node::Concat(vec![
                        Node::Char('\n'),
                        Node::Assert(Look::End),
                    ])),
                },
            ]),
            '<' => Node::Assert(Look::WordStartUnicode),
            '>' => Node::Assert(Look::WordEndUnicode),
            'b' => {
                for (name, look) in [
                    ("{start}", Look::WordStartUnicode),
                    ("{end}", Look::WordEndUnicode),
                    ("{start-half}", Look::WordStartHalfUnicode),
                    ("{end-half}", Look::WordEndHalfUnicode),
                ] {
                    if self.eat(name) {
                        return Ok(Node::Assert(look));
                    }
                }
                Node::Assert(Look::WordUnicode)
            }
            'B' => Node::Assert(Look::WordUnicodeNegate),
            // The result is about lines, so the start reported by \K is unused.
            'K' => Node::Empty,
            'h' => self.leaf("[\\t\\p{Zs}]")?,
            'H' => self.leaf("[^\\t\\p{Zs}]")?,
            'N' => self.leaf("[^\\n]")?,
            'e' => Node::Char('\u{1b}'),
            'R' => {
                self.crosses_lines = true;
                Node::Atomic(Box::new(Node::Alt(vec![
                    Node::Concat(vec![Node::Char('\r'), Node::Char('\n')]),
                    self.leaf("[\\n\\x0b\\x0c\\r\\x{85}\\x{2028}\\x{2029}]")?,
                ])))
            }
            'n' => {
                self.crosses_lines = true;
                Node::Char('\n')
            }
            'G' => return unsupported("\\G"),
            'X' => return unsupported("\\X"),
            'C' => return unsupported("\\C"),
            'd' | 'D' | 's' | 'S' | 'w' | 'W' | 't' | 'r' | 'f' | 'v' | 'a' => {
                self.leaf(&format!("\\{c}"))?
            }
            'p' | 'P' | 'x' | 'u' | 'U' => {
                let start = self.pos - 2;
                if self.eat("{") {
                    self.until('}', "escape")?;
                } else {
                    let n = match c {
                        'p' | 'P' => 1,
                        'x' => 2,
                        'u' => 4,
                        _ => 8,
                    };
                    self.pos = (self.pos + n).min(self.chars.len());
                }
                let text: String = self.chars[start..self.pos].iter().collect();
                let node = self.leaf(&text)?;
                self.crosses_lines |= matches!(node, Node::Char('\n'));
                node
            }
            c if c.is_alphanumeric() => return syntax(format!("unrecognized escape '\\{c}'")),
            c => self.literal(c)?,
        })
    }

    fn class(&mut self) -> Result<Node, CompileError> {
        let open = self.pos - 1;
        let rest: String = self.chars[open..].iter().collect();
        // Nested classes are a Rust extension. Honor them only for set operations,
        // where the brackets cannot be PCRE literals.
        if ["&&[", "--[", "~~["].iter().any(|op| rest.contains(op)) {
            let mut depth = 0usize;
            let mut i = open;
            while i < self.chars.len() {
                match self.chars[i] {
                    '\\' => i += 1,
                    '[' => depth += 1,
                    ']' => depth -= 1,
                    _ => {}
                }
                i += 1;
                if depth == 0 {
                    let text: String = self.chars[open..i].iter().collect();
                    if let Ok(node) = self.leaf(&text) {
                        self.pos = i;
                        return Ok(node);
                    }
                    break;
                }
            }
        }
        let mut text = String::from("[");
        if self.eat("^") {
            text.push('^');
        }
        let first = self.pos;
        loop {
            let Some(c) = self.peek() else {
                return syntax("unclosed character class");
            };
            self.pos += 1;
            match c {
                ']' if self.pos - 1 > first => break,
                ']' => text.push_str("\\]"),
                '[' if self.peek() == Some(':') => {
                    let tail: String = self.chars[self.pos..].iter().collect();
                    match tail.find(":]").filter(|&n| {
                        tail[1..n]
                            .trim_start_matches('^')
                            .bytes()
                            .all(|b| b.is_ascii_lowercase())
                    }) {
                        Some(n) => {
                            text.push('[');
                            text.push_str(&tail[..n + 2]);
                            self.pos += n + 2;
                        }
                        None => text.push_str("\\["),
                    }
                }
                '[' | '&' | '~' => {
                    text.push('\\');
                    text.push(c);
                }
                '\\' => {
                    let Some(c) = self.peek() else {
                        return syntax("unclosed character class");
                    };
                    self.pos += 1;
                    match c {
                        'b' => text.push_str("\\x08"),
                        'e' => text.push_str("\\x1b"),
                        'h' => text.push_str("\\t\\p{Zs}"),
                        '<' | '>' => text.push(c),
                        'n' => {
                            self.crosses_lines |= !text.starts_with("[^");
                            text.push_str("\\n");
                        }
                        c if c.is_alphabetic() => {
                            text.push('\\');
                            text.push(c);
                        }
                        c if c.is_ascii() && !c.is_ascii_digit() => {
                            text.push('\\');
                            text.push(c);
                        }
                        c if c.is_ascii_digit() => {
                            return syntax("octal escapes are not supported in a class");
                        }
                        c => text.push(c),
                    }
                }
                '\n' if !text.starts_with("[^") => {
                    self.crosses_lines = true;
                    text.push('\n');
                }
                c if self.flags.verbose && (c.is_whitespace() || c == '#') => {
                    // PCRE keeps whitespace inside a class.
                    text.push_str(&format!("\\x{{{:x}}}", c as u32));
                }
                c => text.push(c),
            }
        }
        text.push(']');
        let node = self.leaf(&text)?;
        // `[\s\S]` is how patterns spell "any character, line breaks included".
        if let Node::Set(set) = &node {
            self.crosses_lines |= is_any_char(&set.to_class())
                || !text.starts_with("[^")
                    && set.contains('\n')
                    && crate::names_character(&text, '\n');
        } else if matches!(node, Node::Char('\n')) && !text.starts_with("[^") {
            self.crosses_lines = true;
        }
        Ok(node)
    }

    /// Parse one character, class or escape with the shared Unicode tables.
    fn leaf(&self, text: &str) -> Result<Node, CompileError> {
        let hir = regex_syntax::ParserBuilder::new()
            .case_insensitive(self.flags.ignore_case)
            .build()
            .parse(text)
            .map_err(|_| {
                CompileError::new(
                    ErrorKind::Syntax,
                    format!("invalid '{text}' in '{}'", self.source),
                )
            })?;
        from_hir(&hir)
    }
}

fn look(ahead: bool, negative: bool) -> Box<dyn FnOnce(Node) -> Node> {
    Box::new(move |n| Node::Look {
        ahead,
        negative,
        node: Box::new(n),
    })
}

pub(crate) fn is_any_char(class: &ClassUnicode) -> bool {
    class.ranges().first().is_some_and(|r| r.start() == '\0')
        && class.ranges().last().is_some_and(|r| r.end() == char::MAX)
        && class.ranges().windows(2).all(|w| {
            // Only the surrogate gap may separate two ranges.
            w[0].end() == '\u{d7ff}' && w[1].start() == '\u{e000}'
        })
}

fn from_hir(hir: &Hir) -> Result<Node, CompileError> {
    Ok(match hir.kind() {
        HirKind::Empty => Node::Empty,
        HirKind::Literal(lit) => match std::str::from_utf8(&lit.0) {
            Ok(s) if s.chars().count() == 1 => Node::Char(s.chars().next().unwrap_or_default()),
            Ok(s) => Node::Concat(s.chars().map(Node::Char).collect()),
            Err(_) => return syntax("pattern can match invalid UTF-8"),
        },
        HirKind::Class(Class::Unicode(class)) => Node::Set(Arc::new(CharSet::new(class))),
        HirKind::Class(Class::Bytes(class)) => match class.to_unicode_class() {
            Some(class) => Node::Set(Arc::new(CharSet::new(&class))),
            None => return syntax("pattern can match invalid UTF-8"),
        },
        _ => return syntax("unexpected expression inside a class or escape"),
    })
}

/// A regular expression that matches at least everywhere `node` does.
///
/// Dropping an assertion or an atomic group only ever adds matches. A
/// backreference repeats text its group matched, so the group body without its
/// assertions covers it.
pub(crate) fn over_approximate(node: &Node) -> Hir {
    let mut groups = HashMap::new();
    collect_groups(node, &mut groups);
    widen(node, &groups, true, 0)
}

fn collect_groups<'n>(node: &'n Node, out: &mut HashMap<usize, &'n Node>) {
    match node {
        Node::Capture(i, body) => {
            out.insert(*i, body);
            collect_groups(body, out);
        }
        Node::Concat(nodes) | Node::Alt(nodes) => {
            nodes.iter().for_each(|n| collect_groups(n, out));
        }
        Node::Repeat { node, .. } | Node::Look { node, .. } | Node::Atomic(node) => {
            collect_groups(node, out);
        }
        _ => {}
    }
}

fn anything() -> Hir {
    Hir::repetition(regex_syntax::hir::Repetition {
        min: 0,
        max: None,
        greedy: true,
        sub: Box::new(Hir::dot(regex_syntax::hir::Dot::AnyChar)),
    })
}

fn widen(node: &Node, groups: &HashMap<usize, &Node>, asserts: bool, refs: usize) -> Hir {
    match node {
        Node::Empty | Node::Look { .. } => Hir::empty(),
        Node::Char(c) => Hir::literal(c.to_string().into_bytes()),
        Node::Set(set) => Hir::class(Class::Unicode(set.to_class())),
        Node::Assert(look) if asserts => Hir::look(*look),
        Node::Assert(_) => Hir::empty(),
        Node::Concat(nodes) => Hir::concat(
            nodes
                .iter()
                .map(|n| widen(n, groups, asserts, refs))
                .collect(),
        ),
        Node::Alt(nodes) => Hir::alternation(
            nodes
                .iter()
                .map(|n| widen(n, groups, asserts, refs))
                .collect(),
        ),
        Node::Repeat {
            node,
            min,
            max,
            greedy,
        } => Hir::repetition(regex_syntax::hir::Repetition {
            min: *min,
            max: *max,
            greedy: *greedy,
            sub: Box::new(widen(node, groups, asserts, refs)),
        }),
        Node::Capture(_, node) | Node::Atomic(node) => widen(node, groups, asserts, refs),
        // A case-insensitive reference can match letters its group does not.
        Node::Backref {
            group,
            ignore_case: false,
        } if refs < 2 => match groups.get(group) {
            Some(body) => widen(body, groups, false, refs + 1),
            None => anything(),
        },
        Node::Backref { .. } => anything(),
    }
}

/// Without these constructs `over_approximate` is exact.
pub(crate) fn is_regular(node: &Node) -> bool {
    match node {
        Node::Look { .. } | Node::Atomic(_) | Node::Backref { .. } => false,
        Node::Concat(nodes) | Node::Alt(nodes) => nodes.iter().all(is_regular),
        Node::Repeat { node, .. } | Node::Capture(_, node) => is_regular(node),
        _ => true,
    }
}

/// Bodies of lookarounds that every match must satisfy, widened. They let
/// `(?=.*foo)(?=.*bar)` scan for `foo` although the pattern consumes nothing.
pub(crate) fn required(node: &Node) -> Vec<Hir> {
    let mut groups = HashMap::new();
    collect_groups(node, &mut groups);
    let mut out = Vec::new();
    collect_required(node, &groups, &mut out);
    out
}

fn collect_required(node: &Node, groups: &HashMap<usize, &Node>, out: &mut Vec<Hir>) {
    match node {
        Node::Look {
            negative: false,
            node,
            ..
        } => {
            out.push(widen(node, groups, true, 0));
            collect_required(node, groups, out);
        }
        Node::Concat(nodes) => nodes.iter().for_each(|n| collect_required(n, groups, out)),
        Node::Capture(_, node) | Node::Atomic(node) => collect_required(node, groups, out),
        Node::Repeat { node, min, .. } if *min > 0 => collect_required(node, groups, out),
        _ => {}
    }
}
