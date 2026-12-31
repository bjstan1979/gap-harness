//! Coalesces synthetic keystroke bursts from Windows terminals (where crossterm
//! does not emit `Event::Paste`) into a single paste event so pasted newlines
//! insert `\n` instead of submitting the input.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::{Duration, Instant};

/// Maximum gap between consecutive keystrokes to confirm a paste burst.
/// Human typing and Windows key-repeat (~33ms) stay well above this, while
/// ConPTY/ConHost paste delivery is typically <1–4ms per character.
const CHAR_INTERVAL: Duration = Duration::from_millis(10);

/// Idle window after the last burst character before flushing as a paste.
const FLUSH_IDLE: Duration = Duration::from_millis(20);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Flushed {
    Key(KeyEvent),
    Keys([KeyEvent; 2]),
    Paste(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PasteAction {
    Consumed,
    PassThrough(KeyEvent),
    FlushAndPassThrough { flushed: Flushed, next: KeyEvent },
}

#[derive(Debug)]
enum Pending {
    One(KeyEvent, Instant),
    /// A single non-Enter key followed quickly by Enter; only promoted to a
    /// paste if another pasteable key follows within `CHAR_INTERVAL`, so fast
    /// human `y` + `Enter` still submits normally.
    CharThenEnter {
        first: KeyEvent,
        enter: KeyEvent,
        at: Instant,
    },
}

#[derive(Debug, Default)]
pub(super) struct PasteBurst {
    pending: Option<Pending>,
    buffer: String,
    last_at: Option<Instant>,
}

fn is_plain_enter(key: KeyEvent) -> bool {
    key.code == KeyCode::Enter && key.modifiers.is_empty()
}

fn pasteable_char(key: KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        KeyCode::Tab if key.modifiers.is_empty() => Some('\t'),
        KeyCode::Enter if key.modifiers.is_empty() => Some('\n'),
        _ => None,
    }
}

impl PasteBurst {
    pub(super) fn is_buffering(&self) -> bool {
        self.pending.is_some() || self.last_at.is_some()
    }

    #[cfg(windows)]
    pub(super) fn deadline(&self) -> Option<Instant> {
        if let Some(last) = self.last_at {
            Some(last + FLUSH_IDLE)
        } else {
            self.pending.as_ref().map(|p| match *p {
                Pending::One(_, at) | Pending::CharThenEnter { at, .. } => at + CHAR_INTERVAL,
            })
        }
    }

    pub(super) fn flush_due(&mut self, now: Instant) -> Option<Flushed> {
        if let Some(last) = self.last_at
            && now.saturating_duration_since(last) >= FLUSH_IDLE
        {
            self.last_at = None;
            return Some(Flushed::Paste(std::mem::take(&mut self.buffer)));
        }
        if let Some(pending) = &self.pending {
            let at = match *pending {
                Pending::One(_, at) | Pending::CharThenEnter { at, .. } => at,
            };
            if now.saturating_duration_since(at) >= CHAR_INTERVAL {
                return Some(match self.pending.take()? {
                    Pending::One(key, _) => Flushed::Key(key),
                    Pending::CharThenEnter { first, enter, .. } => Flushed::Keys([first, enter]),
                });
            }
        }
        None
    }

    pub(super) fn flush_now(&mut self) -> Option<Flushed> {
        if self.last_at.take().is_some() {
            return Some(Flushed::Paste(std::mem::take(&mut self.buffer)));
        }
        self.pending.take().map(|p| match p {
            Pending::One(key, _) => Flushed::Key(key),
            Pending::CharThenEnter { first, enter, .. } => Flushed::Keys([first, enter]),
        })
    }

    pub(super) fn on_key(
        &mut self,
        key: KeyEvent,
        now: Instant,
        allow_buffer: bool,
    ) -> PasteAction {
        // Windows emits Press + Release for every key; Release must not break
        // an in-progress paste burst.
        if key.kind == KeyEventKind::Release {
            return PasteAction::Consumed;
        }
        if !allow_buffer {
            return match self.flush_now() {
                Some(flushed) => PasteAction::FlushAndPassThrough { flushed, next: key },
                None => PasteAction::PassThrough(key),
            };
        }
        if let Some(last) = self.last_at {
            if now.saturating_duration_since(last) <= FLUSH_IDLE
                && let Some(ch) = pasteable_char(key)
            {
                self.buffer.push(ch);
                self.last_at = Some(now);
                return PasteAction::Consumed;
            }
            self.last_at = None;
            let flushed = Flushed::Paste(std::mem::take(&mut self.buffer));
            return PasteAction::FlushAndPassThrough { flushed, next: key };
        }
        if let Some(pending) = self.pending.take() {
            match pending {
                Pending::One(prev, prev_at) => {
                    if now.saturating_duration_since(prev_at) <= CHAR_INTERVAL
                        && let Some(ch) = pasteable_char(key)
                        && let Some(prev_ch) = pasteable_char(prev)
                    {
                        if !is_plain_enter(prev) && is_plain_enter(key) {
                            self.pending = Some(Pending::CharThenEnter {
                                first: prev,
                                enter: key,
                                at: now,
                            });
                            return PasteAction::Consumed;
                        }
                        self.buffer.clear();
                        self.buffer.push(prev_ch);
                        self.buffer.push(ch);
                        self.last_at = Some(now);
                        return PasteAction::Consumed;
                    }
                    return PasteAction::FlushAndPassThrough {
                        flushed: Flushed::Key(prev),
                        next: key,
                    };
                }
                Pending::CharThenEnter { first, enter, at } => {
                    if now.saturating_duration_since(at) <= CHAR_INTERVAL
                        && let Some(ch) = pasteable_char(key)
                        && let Some(first_ch) = pasteable_char(first)
                    {
                        self.buffer.clear();
                        self.buffer.push(first_ch);
                        self.buffer.push('\n');
                        self.buffer.push(ch);
                        self.last_at = Some(now);
                        return PasteAction::Consumed;
                    }
                    return PasteAction::FlushAndPassThrough {
                        flushed: Flushed::Keys([first, enter]),
                        next: key,
                    };
                }
            }
        }
        if pasteable_char(key).is_some() {
            self.pending = Some(Pending::One(key, now));
            PasteAction::Consumed
        } else {
            PasteAction::PassThrough(key)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release)
    }

    #[test]
    fn multiline_paste_burst_coalesces_enter_without_submitting() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        let keys = [
            press(KeyCode::Char('a')),
            release(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            release(KeyCode::Char('b')),
            press(KeyCode::Enter),
            release(KeyCode::Enter),
            press(KeyCode::Char('c')),
            release(KeyCode::Char('c')),
        ];
        for (i, k) in keys.into_iter().enumerate() {
            let at = t0 + Duration::from_millis(i as u64);
            assert_eq!(burst.on_key(k, at, true), PasteAction::Consumed);
        }
        assert_eq!(
            burst.flush_due(t0 + Duration::from_millis(30)),
            Some(Flushed::Paste("ab\nc".into()))
        );
        assert!(!burst.is_buffering());
    }

    #[test]
    fn paste_with_trailing_newline_does_not_submit() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        for (i, code) in [KeyCode::Char('h'), KeyCode::Char('i'), KeyCode::Enter]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                burst.on_key(press(code), t0 + Duration::from_millis(i as u64 * 2), true),
                PasteAction::Consumed
            );
        }
        assert_eq!(
            burst.flush_due(t0 + Duration::from_millis(30)),
            Some(Flushed::Paste("hi\n".into()))
        );
    }

    #[test]
    fn paste_starting_with_newline_does_not_submit() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Enter), t0, true),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.on_key(
                press(KeyCode::Char('x')),
                t0 + Duration::from_millis(2),
                true
            ),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.flush_due(t0 + Duration::from_millis(30)),
            Some(Flushed::Paste("\nx".into()))
        );
    }

    #[test]
    fn normal_typing_and_manual_enter_flush_as_keys() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Char('y')), t0, true),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.flush_due(t0 + Duration::from_millis(12)),
            Some(Flushed::Key(press(KeyCode::Char('y'))))
        );
        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(
            burst.on_key(press(KeyCode::Enter), t1, true),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.flush_due(t1 + Duration::from_millis(12)),
            Some(Flushed::Key(press(KeyCode::Enter)))
        );
    }

    #[test]
    fn fast_single_char_then_enter_still_submits() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Char('y')), t0, true),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.on_key(press(KeyCode::Enter), t0 + Duration::from_millis(5), true),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.flush_due(t0 + Duration::from_millis(20)),
            Some(Flushed::Keys([
                press(KeyCode::Char('y')),
                press(KeyCode::Enter)
            ]))
        );
    }

    #[test]
    fn single_char_newline_then_char_paste_coalesces() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Char('a')), t0, true),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.on_key(press(KeyCode::Enter), t0 + Duration::from_millis(1), true),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.on_key(
                press(KeyCode::Char('b')),
                t0 + Duration::from_millis(2),
                true
            ),
            PasteAction::Consumed
        );
        assert_eq!(
            burst.flush_due(t0 + Duration::from_millis(30)),
            Some(Flushed::Paste("a\nb".into()))
        );
    }

    #[test]
    fn control_keys_pass_through_immediately() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        let ctrl_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(
            burst.on_key(ctrl_v, t0, true),
            PasteAction::PassThrough(ctrl_v)
        );
    }
}
