//! Exact matching for patterns that `regex-automata` cannot express.
//!
//! Lookarounds are answered by one linear pass each. The main program then runs
//! as an NFA simulation in O(pattern * text). Only backreferences and atomic
//! groups use the backtracker, which stops at a step limit instead of hanging.
use crate::Exhausted;
use crate::program::{Compiled, Inst, Program, SubKind};
use regex_syntax::hir::Look;
use std::collections::HashSet;

/// Steps left for one search. Shared by all lines of a file.
#[derive(Debug, Clone)]
pub struct Budget {
    left: u64,
}

impl Budget {
    pub fn new(steps: u64) -> Self {
        Self { left: steps }
    }

    fn spend(&mut self, steps: usize) -> Result<(), Exhausted> {
        match self.left.checked_sub(steps as u64) {
            Some(left) => {
                self.left = left;
                Ok(())
            }
            None => {
                self.left = 0;
                Err(Exhausted)
            }
        }
    }

    pub(crate) fn take(&mut self, steps: u64) -> Self {
        let part = self.left.min(steps);
        self.left -= part;
        Self { left: part }
    }

    pub(crate) fn give_back(&mut self, rest: Self) {
        self.left += rest.left;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.left == 0
    }
}

fn next_char(text: &str, at: usize) -> Option<char> {
    let b = *text.as_bytes().get(at)?;
    if b.is_ascii() {
        Some(b as char)
    } else {
        text[at..].chars().next()
    }
}

fn prev_char(text: &str, at: usize) -> Option<char> {
    let b = *text.as_bytes().get(at.checked_sub(1)?)?;
    if b.is_ascii() {
        Some(b as char)
    } else {
        text[..at].chars().next_back()
    }
}

fn is_word(c: Option<char>) -> bool {
    c.is_some_and(regex_syntax::is_word_character)
}

fn holds(look: Look, text: &str, at: usize) -> bool {
    let prev = || prev_char(text, at);
    let next = || next_char(text, at);
    match look {
        Look::Start => at == 0,
        Look::End => at == text.len(),
        Look::StartLF => at == 0 || prev() == Some('\n'),
        Look::EndLF => at == text.len() || next() == Some('\n'),
        Look::StartCRLF => match prev() {
            None | Some('\n') => true,
            Some('\r') => next() != Some('\n'),
            _ => false,
        },
        Look::EndCRLF => match next() {
            None | Some('\r') => true,
            Some('\n') => prev() != Some('\r'),
            _ => false,
        },
        Look::WordAscii | Look::WordUnicode => is_word(prev()) != is_word(next()),
        Look::WordAsciiNegate | Look::WordUnicodeNegate => is_word(prev()) == is_word(next()),
        Look::WordStartAscii | Look::WordStartUnicode => !is_word(prev()) && is_word(next()),
        Look::WordEndAscii | Look::WordEndUnicode => is_word(prev()) && !is_word(next()),
        Look::WordStartHalfAscii | Look::WordStartHalfUnicode => !is_word(prev()),
        Look::WordEndHalfAscii | Look::WordEndHalfUnicode => !is_word(next()),
    }
}

#[derive(Debug)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(len: usize) -> Self {
        Self(vec![0; len / 64 + 1])
    }

    fn get(&self, i: usize) -> bool {
        self.0[i / 64] >> (i % 64) & 1 == 1
    }

    /// True if the bit was clear.
    fn set(&mut self, i: usize) -> bool {
        let fresh = !self.get(i);
        self.0[i / 64] |= 1 << (i % 64);
        fresh
    }
}

/// Set of threads in priority order, each with the start of its match.
struct Threads {
    order: Vec<(usize, usize)>,
    seen: Vec<usize>,
    epoch: usize,
}

impl Threads {
    fn new(size: usize) -> Self {
        Self {
            order: Vec::new(),
            seen: vec![0; size],
            epoch: 1,
        }
    }

    fn clear(&mut self) {
        self.order.clear();
        self.epoch += 1;
    }
}

/// One text with the lookaround tables computed for it.
pub(crate) struct Session<'a> {
    compiled: &'a Compiled,
    text: &'a str,
    tables: Vec<Bits>,
}

impl<'a> Session<'a> {
    pub fn new(
        compiled: &'a Compiled,
        text: &'a str,
        budget: &mut Budget,
    ) -> Result<Self, Exhausted> {
        let mut session = Self {
            compiled,
            text,
            tables: Vec::with_capacity(compiled.tables.len()),
        };
        for table in &compiled.tables {
            let bits = session.scan(&table.program, table.ahead, budget)?;
            session.tables.push(bits);
        }
        Ok(session)
    }

    /// Leftmost match starting at or after `from`.
    pub fn find(
        &self,
        from: usize,
        budget: &mut Budget,
    ) -> Result<Option<(usize, usize)>, Exhausted> {
        if self.compiled.backtracks {
            Backtracker::new(self, budget).find(from)
        } else {
            self.simulate(from, budget)
        }
    }

    /// Positions where a match of `program` ends. `backward` reads the text from
    /// the end, which turns "a match ends here" into "a match starts here".
    fn scan(
        &self,
        program: &Program,
        backward: bool,
        budget: &mut Budget,
    ) -> Result<Bits, Exhausted> {
        let mut found = Bits::new(self.text.len());
        let mut now = Threads::new(program.insts.len());
        let mut next = Threads::new(program.insts.len());
        let mut stack = Vec::new();
        let mut at = if backward { self.text.len() } else { 0 };
        loop {
            self.follow(program, &mut now, &mut stack, 0, at, 0);
            budget.spend(now.order.len() + 1)?;
            let c = if backward {
                prev_char(self.text, at)
            } else {
                next_char(self.text, at)
            };
            let to = match c {
                Some(c) if backward => at - c.len_utf8(),
                Some(c) => at + c.len_utf8(),
                None => at,
            };
            for &(pc, _) in &now.order {
                match &program.insts[pc] {
                    Inst::Accept => {
                        found.set(at);
                    }
                    inst => {
                        if c.is_some_and(|c| consumes(inst, c)) {
                            self.follow(program, &mut next, &mut stack, pc + 1, to, 0);
                        }
                    }
                }
            }
            if c.is_none() {
                return Ok(found);
            }
            at = to;
            std::mem::swap(&mut now, &mut next);
            next.clear();
        }
    }

    fn simulate(
        &self,
        from: usize,
        budget: &mut Budget,
    ) -> Result<Option<(usize, usize)>, Exhausted> {
        let program = &self.compiled.main;
        let mut now = Threads::new(program.insts.len());
        let mut next = Threads::new(program.insts.len());
        let mut stack = Vec::new();
        let mut best = None;
        let mut at = from;
        loop {
            if best.is_none() {
                self.follow(program, &mut now, &mut stack, 0, at, at);
            } else if now.order.is_empty() {
                return Ok(best);
            }
            budget.spend(now.order.len() + 1)?;
            let c = next_char(self.text, at);
            let to = at + c.map_or(0, char::len_utf8);
            for &(pc, start) in &now.order {
                match &program.insts[pc] {
                    Inst::Accept => {
                        // Threads after this one have lower priority.
                        best = Some((start, at));
                        break;
                    }
                    inst => {
                        if c.is_some_and(|c| consumes(inst, c)) {
                            self.follow(program, &mut next, &mut stack, pc + 1, to, start);
                        }
                    }
                }
            }
            if c.is_none() {
                return Ok(best);
            }
            at = to;
            std::mem::swap(&mut now, &mut next);
            next.clear();
        }
    }

    /// Add `pc` and everything reachable without consuming a character.
    fn follow(
        &self,
        program: &Program,
        threads: &mut Threads,
        stack: &mut Vec<usize>,
        pc: usize,
        at: usize,
        start: usize,
    ) {
        stack.push(pc);
        while let Some(pc) = stack.pop() {
            if std::mem::replace(&mut threads.seen[pc], threads.epoch) == threads.epoch {
                continue;
            }
            match &program.insts[pc] {
                Inst::Jump(to) => stack.push(*to),
                Inst::Split(a, b) => stack.extend([*b, *a]),
                Inst::Assert(look) => {
                    if holds(*look, self.text, at) {
                        stack.push(pc + 1);
                    }
                }
                Inst::Table { table, negative } => {
                    if self.tables[*table].get(at) != *negative {
                        stack.push(pc + 1);
                    }
                }
                _ => threads.order.push((pc, start)),
            }
        }
    }
}

fn consumes(inst: &Inst, c: char) -> bool {
    match inst {
        Inst::Char(want) => *want == c,
        Inst::Set(set) => set.contains(c),
        _ => false,
    }
}

enum Frame {
    Branch { pc: usize, at: usize },
    Restore { slot: usize, old: Option<usize> },
    Unmark { mark: usize, old: usize },
}

/// States that were tried and did not lead to a match.
enum Failed {
    /// With backreferences the outcome also depends on the captures.
    Untracked,
    Dense {
        bits: Bits,
        width: usize,
    },
    Sparse(HashSet<(usize, usize)>),
}

impl Failed {
    fn is_new(&mut self, pc: usize, at: usize) -> bool {
        match self {
            Self::Untracked => true,
            Self::Dense { bits, width } => bits.set(pc * *width + at),
            Self::Sparse(set) => set.insert((pc, at)),
        }
    }
}

struct Backtracker<'a, 'b> {
    session: &'a Session<'a>,
    budget: &'b mut Budget,
    slots: Vec<Option<usize>>,
    marks: Vec<usize>,
    stack: Vec<Frame>,
}

const MAX_DENSE_BITS: usize = 1 << 26;

impl<'a, 'b> Backtracker<'a, 'b> {
    fn new(session: &'a Session<'a>, budget: &'b mut Budget) -> Self {
        let main = &session.compiled.main;
        let slots = main.insts.iter().map(|i| match i {
            Inst::Save(slot) => slot + 1,
            Inst::Backref { group, .. } => 2 * group + 2,
            _ => 0,
        });
        Self {
            slots: vec![None; slots.max().unwrap_or(0)],
            marks: vec![usize::MAX; main.marks],
            stack: Vec::new(),
            session,
            budget,
        }
    }

    fn failed(&self, nested: bool) -> Failed {
        let width = self.session.text.len() + 1;
        let size = self.session.compiled.main.insts.len().saturating_mul(width);
        if self.session.compiled.has_backrefs {
            Failed::Untracked
        } else if nested || size > MAX_DENSE_BITS {
            Failed::Sparse(HashSet::new())
        } else {
            Failed::Dense {
                bits: Bits::new(size),
                width,
            }
        }
    }

    fn find(mut self, from: usize) -> Result<Option<(usize, usize)>, Exhausted> {
        let text = self.session.text;
        // Kept across start positions: a state that failed once always fails.
        let mut failed = self.failed(false);
        let mut at = from;
        loop {
            if let Some(end) = self.run(0, at, None, &mut failed)? {
                return Ok(Some((at, end)));
            }
            let Some(c) = next_char(text, at) else {
                return Ok(None);
            };
            at += c.len_utf8();
        }
    }

    /// First match in priority order from `pc`, ending at `goal` if given.
    fn run(
        &mut self,
        mut pc: usize,
        mut at: usize,
        goal: Option<usize>,
        failed: &mut Failed,
    ) -> Result<Option<usize>, Exhausted> {
        let text = self.session.text;
        let insts = &self.session.compiled.main.insts;
        let base = self.stack.len();
        loop {
            self.budget.spend(1)?;
            let alive = match &insts[pc] {
                Inst::Accept => {
                    if goal.is_none_or(|goal| goal == at) {
                        // Give up the alternatives, but let an outer failure
                        // still undo the captures made here.
                        let mut kept = base;
                        for i in base..self.stack.len() {
                            if !matches!(self.stack[i], Frame::Branch { .. }) {
                                self.stack.swap(kept, i);
                                kept += 1;
                            }
                        }
                        self.stack.truncate(kept);
                        return Ok(Some(at));
                    }
                    false
                }
                inst @ (Inst::Char(_) | Inst::Set(_)) => match next_char(text, at) {
                    Some(c) if consumes(inst, c) => {
                        pc += 1;
                        at += c.len_utf8();
                        true
                    }
                    _ => false,
                },
                Inst::Assert(look) => {
                    pc += 1;
                    holds(*look, text, at)
                }
                Inst::Table { table, negative } => {
                    pc += 1;
                    self.session.tables[*table].get(at) != *negative
                }
                Inst::Jump(to) => {
                    pc = *to;
                    true
                }
                Inst::Split(a, b) => {
                    if failed.is_new(pc, at) {
                        self.stack.push(Frame::Branch { pc: *b, at });
                        pc = *a;
                        true
                    } else {
                        false
                    }
                }
                Inst::Save(slot) => {
                    let old = self.slots[*slot].replace(at);
                    self.stack.push(Frame::Restore { slot: *slot, old });
                    pc += 1;
                    true
                }
                Inst::Mark(mark) => {
                    let old = std::mem::replace(&mut self.marks[*mark], at);
                    self.stack.push(Frame::Unmark { mark: *mark, old });
                    pc += 1;
                    true
                }
                Inst::Loop { mark, body, exit } => {
                    pc = if self.marks[*mark] == at {
                        *exit
                    } else {
                        *body
                    };
                    true
                }
                Inst::Backref { group, ignore_case } => {
                    pc += 1;
                    match (self.slots[2 * group], self.slots[2 * group + 1]) {
                        (Some(start), Some(end)) if start <= end => {
                            self.budget.spend(end - start)?;
                            match same_text(&text[start..end], &text[at..], *ignore_case) {
                                Some(len) => {
                                    at += len;
                                    true
                                }
                                None => false,
                            }
                        }
                        _ => false,
                    }
                }
                Inst::Sub { kind, body, next } => {
                    if failed.is_new(pc, at) {
                        match self.sub(*kind, *body, at)? {
                            Some(end) => {
                                pc = *next;
                                at = end;
                                true
                            }
                            None => false,
                        }
                    } else {
                        false
                    }
                }
            };
            if alive {
                continue;
            }
            loop {
                if self.stack.len() == base {
                    return Ok(None);
                }
                match self.stack.pop() {
                    Some(Frame::Branch { pc: p, at: a }) => {
                        pc = p;
                        at = a;
                        break;
                    }
                    Some(Frame::Restore { slot, old }) => self.slots[slot] = old,
                    Some(Frame::Unmark { mark, old }) => self.marks[mark] = old,
                    None => return Ok(None),
                }
            }
        }
    }

    /// Where the main program continues, or None if the group fails.
    fn sub(&mut self, kind: SubKind, body: usize, at: usize) -> Result<Option<usize>, Exhausted> {
        let base = self.stack.len();
        let (end, negative) = match kind {
            SubKind::Atomic => {
                let mut failed = self.failed(true);
                return self.run(body, at, None, &mut failed);
            }
            SubKind::Ahead { negative } => {
                let mut failed = self.failed(true);
                (self.run(body, at, None, &mut failed)?, negative)
            }
            SubKind::Behind { negative } => {
                let mut failed = self.failed(true);
                let mut start = at;
                let found = loop {
                    if let Some(end) = self.run(body, start, Some(at), &mut failed)? {
                        break Some(end);
                    }
                    match prev_char(self.session.text, start) {
                        Some(c) => start -= c.len_utf8(),
                        None => break None,
                    }
                };
                (found, negative)
            }
        };
        if negative {
            // Captures from inside a negative lookaround are never visible.
            while self.stack.len() > base {
                match self.stack.pop() {
                    Some(Frame::Restore { slot, old }) => self.slots[slot] = old,
                    Some(Frame::Unmark { mark, old }) => self.marks[mark] = old,
                    _ => {}
                }
            }
        }
        Ok((end.is_some() != negative).then_some(at))
    }
}

/// Length of the prefix of `rest` that repeats `text`.
fn same_text(text: &str, rest: &str, ignore_case: bool) -> Option<usize> {
    if !ignore_case {
        return rest.starts_with(text).then_some(text.len());
    }
    let mut there = rest.chars();
    for a in text.chars() {
        let b = there.next()?;
        if a != b && !a.to_lowercase().eq(b.to_lowercase()) {
            return None;
        }
    }
    Some(rest.len() - there.as_str().len())
}
