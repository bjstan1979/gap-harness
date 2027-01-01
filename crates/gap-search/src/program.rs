//! Compiles a syntax tree to instructions over `char`s.
use crate::syntax::{CharSet, Node};
use crate::{CompileError, ErrorKind};
use regex_syntax::hir::Look;
use std::sync::Arc;

const MAX_INSTRUCTIONS: usize = 20_000;

#[derive(Debug, Clone)]
pub(crate) enum Inst {
    Char(char),
    Set(Arc<CharSet>),
    Assert(Look),
    /// The position is (not) in a precomputed lookaround table.
    Table {
        table: usize,
        negative: bool,
    },
    Jump(usize),
    /// Try the first target, then the second.
    Split(usize, usize),
    Save(usize),
    Backref {
        group: usize,
        ignore_case: bool,
    },
    /// Run `body` on its own and continue at `next` without revisiting it.
    Sub {
        kind: SubKind,
        body: usize,
        next: usize,
    },
    /// Remember where a loop iteration began. An empty iteration ends the loop.
    Mark(usize),
    Loop {
        mark: usize,
        body: usize,
        exit: usize,
    },
    Accept,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SubKind {
    Atomic,
    Ahead { negative: bool },
    Behind { negative: bool },
}

#[derive(Debug, Default)]
pub(crate) struct Program {
    pub insts: Vec<Inst>,
    pub marks: usize,
    /// Runs in the simulation, which visits a state once per position and so
    /// needs no loop marks.
    simulated: bool,
}

/// A lookaround body without backreferences or atomic groups. Whether it holds
/// depends on the position alone, so one pass answers it for the whole text.
#[derive(Debug)]
pub(crate) struct Table {
    /// Lookahead bodies are compiled reversed and scanned from the end.
    pub ahead: bool,
    pub program: Program,
}

pub(crate) struct Compiled {
    pub main: Program,
    /// Inner lookarounds precede the ones that contain them.
    pub tables: Vec<Table>,
    /// Needs the backtracker: has a backreference or an atomic group.
    pub backtracks: bool,
    pub has_backrefs: bool,
}

pub(crate) fn compile(node: &Node) -> Result<Compiled, CompileError> {
    let mut referenced = Vec::new();
    backrefs(node, &mut referenced);
    let mut c = Compiler {
        tables: Vec::new(),
        has_backrefs: !referenced.is_empty(),
        backtracks: false,
        referenced,
        total: 0,
    };
    let mut main = Program::default();
    c.node(node, &mut main, false)?;
    c.push(&mut main, Inst::Accept)?;
    Ok(Compiled {
        main,
        tables: c.tables,
        backtracks: c.backtracks,
        has_backrefs: c.has_backrefs,
    })
}

fn backrefs(node: &Node, out: &mut Vec<usize>) {
    match node {
        Node::Backref { group, .. } => out.push(*group),
        Node::Concat(nodes) | Node::Alt(nodes) => nodes.iter().for_each(|n| backrefs(n, out)),
        Node::Repeat { node, .. }
        | Node::Capture(_, node)
        | Node::Look { node, .. }
        | Node::Atomic(node) => backrefs(node, out),
        _ => {}
    }
}

struct Compiler {
    tables: Vec<Table>,
    referenced: Vec<usize>,
    has_backrefs: bool,
    backtracks: bool,
    total: usize,
}

impl Compiler {
    fn push(&mut self, p: &mut Program, inst: Inst) -> Result<usize, CompileError> {
        self.total += 1;
        if self.total > MAX_INSTRUCTIONS {
            return Err(CompileError::new(
                ErrorKind::TooLarge,
                "pattern is too large after expanding repetitions",
            ));
        }
        p.insts.push(inst);
        Ok(p.insts.len() - 1)
    }

    /// The body cannot be answered by position alone.
    fn is_stateful(&self, node: &Node) -> bool {
        match node {
            Node::Backref { .. } | Node::Atomic(_) => true,
            Node::Capture(i, node) => self.referenced.contains(i) || self.is_stateful(node),
            Node::Concat(nodes) | Node::Alt(nodes) => nodes.iter().any(|n| self.is_stateful(n)),
            Node::Repeat { node, .. } | Node::Look { node, .. } => self.is_stateful(node),
            _ => false,
        }
    }

    fn node(&mut self, node: &Node, p: &mut Program, reverse: bool) -> Result<(), CompileError> {
        match node {
            Node::Empty => {}
            Node::Char(c) => {
                self.push(p, Inst::Char(*c))?;
            }
            Node::Set(set) => {
                self.push(p, Inst::Set(set.clone()))?;
            }
            Node::Assert(look) => {
                self.push(p, Inst::Assert(*look))?;
            }
            Node::Concat(nodes) => {
                if reverse {
                    for n in nodes.iter().rev() {
                        self.node(n, p, reverse)?;
                    }
                } else {
                    for n in nodes {
                        self.node(n, p, reverse)?;
                    }
                }
            }
            Node::Alt(nodes) => {
                let mut jumps = Vec::new();
                for (i, n) in nodes.iter().enumerate() {
                    if i + 1 == nodes.len() {
                        self.node(n, p, reverse)?;
                        break;
                    }
                    let split = self.push(p, Inst::Accept)?;
                    self.node(n, p, reverse)?;
                    jumps.push(self.push(p, Inst::Accept)?);
                    p.insts[split] = Inst::Split(split + 1, p.insts.len());
                }
                for j in jumps {
                    p.insts[j] = Inst::Jump(p.insts.len());
                }
            }
            Node::Repeat {
                node,
                min,
                max,
                greedy,
            } => self.repeat(node, *min, *max, *greedy, p, reverse)?,
            Node::Capture(i, node) => {
                if self.referenced.contains(i) {
                    self.push(p, Inst::Save(2 * i))?;
                    self.node(node, p, reverse)?;
                    self.push(p, Inst::Save(2 * i + 1))?;
                } else {
                    self.node(node, p, reverse)?;
                }
            }
            Node::Look {
                ahead,
                negative,
                node,
            } => {
                let negative = *negative;
                if self.is_stateful(node) {
                    let kind = if *ahead {
                        SubKind::Ahead { negative }
                    } else {
                        SubKind::Behind { negative }
                    };
                    self.sub(kind, node, p)?;
                } else {
                    let mut program = Program {
                        simulated: true,
                        ..Program::default()
                    };
                    self.node(node, &mut program, *ahead)?;
                    self.push(&mut program, Inst::Accept)?;
                    self.tables.push(Table {
                        ahead: *ahead,
                        program,
                    });
                    let table = self.tables.len() - 1;
                    self.push(p, Inst::Table { table, negative })?;
                }
            }
            Node::Atomic(node) => self.sub(SubKind::Atomic, node, p)?,
            Node::Backref { group, ignore_case } => {
                self.backtracks = true;
                self.push(
                    p,
                    Inst::Backref {
                        group: *group,
                        ignore_case: *ignore_case,
                    },
                )?;
            }
        }
        Ok(())
    }

    fn sub(&mut self, kind: SubKind, node: &Node, p: &mut Program) -> Result<(), CompileError> {
        self.backtracks = true;
        let at = self.push(p, Inst::Accept)?;
        self.node(node, p, false)?;
        self.push(p, Inst::Accept)?;
        p.insts[at] = Inst::Sub {
            kind,
            body: at + 1,
            next: p.insts.len(),
        };
        Ok(())
    }

    fn repeat(
        &mut self,
        node: &Node,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        p: &mut Program,
        reverse: bool,
    ) -> Result<(), CompileError> {
        for _ in 0..min {
            let before = p.insts.len();
            self.node(node, p, reverse)?;
            if p.insts.len() == before {
                break; // An empty body: repeating it changes nothing.
            }
        }
        let split = |a, b| {
            if greedy {
                Inst::Split(a, b)
            } else {
                Inst::Split(b, a)
            }
        };
        if let Some(max) = max {
            let mut splits = Vec::new();
            for _ in min..max {
                let at = self.push(p, Inst::Accept)?;
                splits.push(at);
                self.node(node, p, reverse)?;
                if p.insts.len() == at + 1 {
                    break;
                }
            }
            for at in splits {
                p.insts[at] = split(at + 1, p.insts.len());
            }
            return Ok(());
        }
        let at = self.push(p, Inst::Accept)?;
        if self.has_backrefs && !p.simulated {
            let mark = p.marks;
            p.marks += 1;
            self.push(p, Inst::Mark(mark))?;
            self.node(node, p, reverse)?;
            self.push(
                p,
                Inst::Loop {
                    mark,
                    body: at,
                    exit: 0,
                },
            )?;
            let exit = p.insts.len();
            p.insts[exit - 1] = Inst::Loop {
                mark,
                body: at,
                exit,
            };
        } else {
            // Without captures a state never needs a second visit, and that
            // alone ends loops with an empty body. The test at the end is a
            // state of its own, so that an empty iteration goes on to the exit
            // before the body tries something else.
            self.node(node, p, reverse)?;
            let end = self.push(p, Inst::Accept)?;
            p.insts[end] = split(at + 1, end + 1);
        }
        p.insts[at] = split(at + 1, p.insts.len());
        Ok(())
    }
}
