//! Phase 0: observe actual planner copies, never resolve a real tool call.
//! All coordinates below are zero-based, half-open, and local to one document.
use super::*;
use serde_json::{Value, json};
use std::ops::Range;

#[derive(Default, Debug)]
pub(super) struct KeepMap(Vec<(Range<usize>, usize)>);

impl KeepMap {
    pub(super) fn keep(&mut self, src: Range<usize>, dst: usize) {
        if !src.is_empty() {
            self.0.push((src, dst));
        }
    }

    // A copied logical line may have acquired/lost an EOL at EOF. Never
    // infer identity from equal text; check the already recorded provenance.
    pub(super) fn checked(self, before: &[u8], after: &str, planned: usize) -> Option<Self> {
        fn lines(s: &str) -> Vec<&str> {
            s.strip_prefix('\u{feff}')
                .unwrap_or(s)
                .split_inclusive('\n')
                .collect()
        }
        let old = lines(std::str::from_utf8(before).ok()?);
        let new = lines(after);
        if new.len() != planned {
            return None;
        }
        for (src, dst) in &self.0 {
            if old.get(src.clone())? != new.get(*dst..dst.checked_add(src.len())?)? {
                return None;
            }
        }
        Some(self)
    }

    fn map(&self, target: Range<usize>) -> Option<Range<usize>> {
        if target.is_empty() {
            return None;
        }
        let i = self.0.partition_point(|(r, _)| r.end <= target.start);
        let (src, dst) = self.0.get(i)?;
        if target.start < src.start || target.end > src.end {
            return None;
        }
        let start = dst.checked_add(target.start - src.start)?;
        Some(start..start.checked_add(target.len())?)
    }

    // A cross-version insertion needs the same *gap*, not just the same
    // anchor. Both neighbors must survive together. BOF/EOF stay same-version only.
    fn gap(&self, at: usize) -> Option<usize> {
        self.map(at.checked_sub(1)?..at.checked_add(1)?)
            .map(|r| r.end - 1)
    }
}

fn plan(text: &str, ops: Value, preview: bool) -> EditPlan {
    let path = Path::new("shadow.txt");
    let mut tracker = FileViewTracker::default();
    tracker.record(path, text.as_bytes());
    let ops: Vec<EditOp> = serde_json::from_value(ops).unwrap();
    plan_edits_from_bytes(
        path,
        text.as_bytes(),
        &sha256_hex(text.as_bytes()),
        &ops,
        preview,
        tracker.snapshot(path).as_ref(),
        None,
    )
    .unwrap()
}

fn changed(text: &str, ops: Value) -> PreparedEdit {
    let EditPlan::Changed(edit) = plan(text, ops, false) else {
        panic!("expected a change")
    };
    edit
}

#[test]
fn original_third_line_survives_shift_but_not_replacement() {
    let input = "alpha\nbeta\ntarget\ndelta\n";
    let first = changed(input, json!([{"beforeLine":2,"newText":"inserted"}]));
    let map = first.shadow.unwrap();
    assert_eq!(map.map(2..3), Some(3..4));
    assert_eq!(map.map(0..3), None); // new material in the middle
    assert_eq!(map.gap(1), None);
    assert_eq!(map.gap(2), Some(3));
    let second = changed(&first.content, json!([{"startLine":4,"newText":"NEW"}]));
    assert_eq!(second.content, "alpha\ninserted\nbeta\nNEW\ndelta\n");
    let next = second.shadow.unwrap();
    assert_eq!(next.map(3..4), None);
    assert_eq!(next.gap(3), None);
    assert_eq!(next.gap(4), None);
    assert_eq!(next.map(4..5), Some(4..5));
}

#[test]
fn no_resurrection_when_identical_bytes_return() {
    let input = "}\n}\n}\n";
    let a = changed(input, json!([{"startLine":2,"newText":""}]));
    let b = changed(&a.content, json!([{"beforeLine":2,"newText":"}"}]));
    assert_eq!(b.content, input);
    let chain = [a.shadow.unwrap(), b.shadow.unwrap()];
    let project = |r| chain.iter().try_fold(r, |r, m| m.map(r));
    assert_eq!(project(0..1), Some(0..1));
    assert_eq!(project(1..2), None);
    assert_eq!(project(2..3), Some(2..3));
    assert_eq!(project(0..3), None);
}

#[test]
fn conservative_breaks_and_encoding_boundaries() {
    let src = "\u{feff}甲\r\n\n乙\r\n末";
    let edit = changed(src, json!([{"startLine":3,"newText":"新"}]));
    let m = edit.shadow.unwrap();
    assert_eq!(m.map(0..2), Some(0..2));
    assert_eq!(m.map(3..4), Some(3..4));
    assert_eq!(m.map(1..1), None);
    assert_eq!(m.map(4..5), None);
    assert_eq!(m.gap(0), None);
    assert_eq!(m.gap(4), None);
    assert_eq!(m.gap(usize::MAX), None);
    assert!(
        changed(src, json!([{"afterLine":4,"newText":"added"}]))
            .shadow
            .is_none()
    );
    assert!(
        changed("a\nb\n", json!([{"oldText":"b","newText":"c"}]))
            .shadow
            .is_none()
    );
    let EditPlan::Changed(preview) = plan(src, json!([{"startLine":1,"newText":"X"}]), true) else {
        panic!()
    };
    assert!(preview.shadow.is_none());
    assert!(matches!(
        plan(src, json!([{"startLine":1,"newText":"甲"}]), false),
        EditPlan::Unchanged { .. }
    ));
}

#[test]
fn empty_documents_and_restored_gaps() {
    let empty = changed("only\n", json!([{"startLine":1,"newText":""}]));
    assert_eq!(empty.content, "");
    assert_eq!(empty.shadow.unwrap().map(0..1), None);
    let created = changed("", json!([{"afterLine":0,"newText":"one\ntwo\n"}]));
    assert_eq!(created.shadow.unwrap().gap(0), None);
    let inserted = changed(&created.content, json!([{"afterLine":1,"newText":"x"}]));
    let deleted = changed(&inserted.content, json!([{"startLine":2,"newText":""}]));
    assert_eq!(created.content, deleted.content);
    let chain = [inserted.shadow.unwrap(), deleted.shadow.unwrap()];
    assert_eq!(chain.iter().try_fold(1, |i, m| m.gap(i)), None);
    assert_eq!(chain.iter().try_fold(0..2, |r, m| m.map(r)), None);
    assert_eq!(chain.iter().try_fold(1..2, |r, m| m.map(r)), Some(1..2));
}

#[test]
fn actual_batch_copies_not_requested_deltas() {
    let e = changed(
        "a\nb\nc\nd\n",
        json!([
            {"startLine":4,"newText":"d"},
            {"startLine":2,"newText":"B"},
            {"startLine":2,"newText":"B"},
            {"beforeLine":2,"newText":"p"},
            {"afterLine":1,"newText":"q"}
        ]),
    );
    assert_eq!(e.content, "a\np\nq\nB\nc\nd\n");
    let m = e.shadow.unwrap();
    assert_eq!(m.map(0..1), Some(0..1));
    assert_eq!(m.map(1..2), None);
    assert_eq!(m.map(2..4), Some(4..6));
    assert_eq!(m.gap(1), None);
}

// Reference model: every generation of a line gets a fresh identity, even
// when another line has exactly the same text. Never use planner coordinates
// or KeepMap data to locate identities in the reference document.
fn render(ids: &[usize]) -> String {
    ids.iter()
        .map(|id| ["}\n", "\n", "重复\n", "}\n"][id % 4])
        .collect()
}

struct Rng(u64);
impl Rng {
    fn pick(&mut self, count: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % count as u64) as usize
    }
}

// Propose one or two disjoint edits. Splice right-to-left in the oracle,
// but give the real planner both input orders, always in original coordinates.
fn step(rng: &mut Rng, old: &[usize], next_id: &mut usize) -> (Vec<usize>, KeepMap) {
    let mut new = old.to_vec();
    let mut ops = Vec::new();
    let mut limit = old.len();
    for _ in 0..=rng.pick(2) {
        let start = if old.len() > 16 {
            rng.pick(limit)
        } else {
            rng.pick(limit + 1)
        };
        let remove = if old.len() > 16 {
            (limit - start).min(3)
        } else {
            rng.pick((limit - start).min(3) + 1)
        };
        let count = if old.len() > 16 {
            0
        } else if remove == 0 {
            1 + rng.pick(3)
        } else {
            rng.pick(4)
        };
        let range = start..start + remove;
        let mut fresh: Vec<_> = (*next_id..*next_id + count).collect();
        *next_id += count;
        // The engine skips byte-identical requests. Generate actual changes.
        let removed = render(&old[range.clone()]);
        while render(&fresh) == removed {
            fresh[0] = *next_id;
            *next_id += 1;
        }
        let text = render(&fresh);
        ops.push(if remove > 0 {
            json!({"startLine":start+1,"endLine":range.end,"newText":text})
        } else if start < old.len() && rng.pick(2) == 0 {
            json!({"beforeLine":start+1,"newText":text})
        } else {
            json!({"afterLine":start,"newText":text})
        });
        new.splice(range, fresh);
        if start < 2 {
            break;
        }
        limit = start - 1;
    }
    if rng.pick(2) == 0 {
        ops.reverse();
    }
    let before = render(old);
    let after = render(&new);
    match plan(&before, Value::Array(ops), false) {
        EditPlan::Unchanged { .. } => {
            // A cancelling batch is not committed: preserve all identities.
            assert_eq!(before, after);
            let mut identity = KeepMap::default();
            identity.keep(0..old.len(), 0);
            (old.to_vec(), identity)
        }
        EditPlan::Changed(edit) => {
            assert_eq!(edit.content, after);
            (
                new,
                edit.shadow.expect("ordinary LF batch must be mappable"),
            )
        }
    }
}

#[test]
fn historical_ranges_and_gaps_against_line_identities() {
    let mut accepted = 0;
    let mut rejected = 0;
    let mut gaps = 0;
    for seed in 1..=64 {
        let mut rng = Rng(seed);
        let mut next_id = 10;
        let mut docs = vec![(0..next_id).collect::<Vec<_>>()];
        let mut maps = Vec::new();
        for _ in 0..24 {
            let (next, map) = step(&mut rng, docs.last().unwrap(), &mut next_id);
            docs.push(next);
            maps.push(map);
        }
        for (rev, original) in docs[..maps.len()].iter().enumerate() {
            for start in 0..original.len() {
                for end in start + 1..=original.len() {
                    let ids = &original[start..end];
                    let mut projected = Some(start..end);
                    let mut gap = Some(start + 1);
                    let mut intact = true;
                    for hop in rev..maps.len() {
                        let found = docs[hop + 1].windows(ids.len()).position(|w| w == ids);
                        // If an intervening insertion later disappears, the
                        // already conflicted range must not silently revive.
                        intact &= found.is_some();
                        let expected = found.filter(|_| intact).map(|i| i..i + ids.len());
                        projected = projected.and_then(|r| maps[hop].map(r));
                        assert_eq!(
                            projected, expected,
                            "seed={seed} rev={rev} hop={hop} ids={ids:?}"
                        );
                        if projected.is_some() {
                            accepted += 1;
                        } else {
                            rejected += 1;
                        }
                        if ids.len() == 2 {
                            gap = gap.and_then(|i| maps[hop].gap(i));
                            assert_eq!(
                                gap,
                                expected.map(|r| r.start + 1),
                                "seed={seed} rev={rev} hop={hop}"
                            );
                            gaps += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(accepted > 0 && rejected > 0 && gaps > 0);
    println!(
        "64 seeds x 24 batches: {accepted} mapped, {rejected} rejected, {gaps} interior gap checks"
    );
}
