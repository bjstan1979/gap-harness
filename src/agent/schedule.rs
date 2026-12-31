//! Alarms the agent sets for itself. They live in the session log, next to the
//! conversation that asked for them: a restart keeps them, and rolling back the
//! call that set one removes it. That an alarm rang, or that the user cancelled
//! it, is something that happened and survives a rollback.
//!
//! Nothing here runs on its own. A process that has the session open looks at
//! the clock; without one, a due alarm waits and rings when the session is next
//! opened. The tool says so when no such process will be there.
use crate::agent::session::{SessionEntry, SessionPayload, SessionStore};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Days, Duration, Local, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub const NOTICE: &str = "[Alarm ringing]";
const MAX_ACTIVE: usize = 50;
const MAX_MESSAGE_CHARS: usize = 4_000;
/// Every ring is a model call.
const MIN_REPEAT_SECS: i64 = 60;
const MAX_AHEAD_DAYS: i64 = 366;

/// Whether this process stays around to ring alarms.
static WAKES: AtomicBool = AtomicBool::new(false);

pub fn process_will_wake() {
    WAKES.store(true, Ordering::Relaxed);
}

pub fn will_wake() -> bool {
    WAKES.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    Seconds(i64),
    /// Calendar days: 09:00 stays 09:00 when clocks change.
    Days(u64),
}

impl Repeat {
    fn parse(text: &str) -> Result<Self> {
        let repeat = match split_unit(text)? {
            (n, 'd') => Self::Days(n),
            (n, 'w') => Self::Days(n.checked_mul(7).context("Interval too long")?),
            (n, unit) => Self::Seconds(seconds(n, unit)?),
        };
        match repeat {
            Self::Seconds(s) => ensure!(
                s >= MIN_REPEAT_SECS,
                "every must be at least {MIN_REPEAT_SECS}s"
            ),
            Self::Days(d) => ensure!((1..=366).contains(&d), "every must be 1 to 366 days"),
        }
        Ok(repeat)
    }

    fn after(self, at: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            Self::Seconds(s) => at + Duration::seconds(s),
            Self::Days(days) => {
                let local = at.with_timezone(&Local).naive_local();
                local
                    .checked_add_days(Days::new(days))
                    .and_then(from_local)
                    .unwrap_or(at + Duration::days(days as i64))
            }
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Days(1) => "every day".into(),
            Self::Days(d) if d % 7 == 0 => format!("every {}w", d / 7),
            Self::Days(d) => format!("every {d}d"),
            Self::Seconds(s) if s % 3600 == 0 => format!("every {}h", s / 3600),
            Self::Seconds(s) if s % 60 == 0 => format!("every {}m", s / 60),
            Self::Seconds(s) => format!("every {s}s"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AlarmEvent {
    Set {
        id: String,
        message: String,
        due: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        every: Option<Repeat>,
        /// Rings left in total; none means until cancelled.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        times: Option<u64>,
    },
    Rang {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<DateTime<Utc>>,
    },
    Cancelled {
        id: String,
        by_user: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alarm {
    pub id: String,
    pub message: String,
    pub due: DateTime<Utc>,
    pub every: Option<Repeat>,
    pub times: Option<u64>,
    pub rang: u64,
    wall_time: NaiveTime,
}

/// What is still to ring, soonest first.
pub fn active(entries: &[SessionEntry]) -> Vec<Alarm> {
    let mut alarms: BTreeMap<&str, Alarm> = BTreeMap::new();
    for entry in entries {
        let SessionPayload::Alarm { event } = &entry.payload else {
            continue;
        };
        match event {
            AlarmEvent::Set {
                id,
                message,
                due,
                every,
                times,
            } => {
                alarms.insert(
                    id,
                    Alarm {
                        id: id.clone(),
                        message: message.clone(),
                        due: *due,
                        every: *every,
                        times: *times,
                        rang: 0,
                        wall_time: due.with_timezone(&Local).time(),
                    },
                );
            }
            AlarmEvent::Rang { id, next } => match (alarms.get_mut(id.as_str()), next) {
                (Some(alarm), Some(next)) => {
                    alarm.due = *next;
                    alarm.rang += 1;
                }
                _ => {
                    alarms.remove(id.as_str());
                }
            },
            AlarmEvent::Cancelled { id, .. } => {
                alarms.remove(id.as_str());
            }
        }
    }
    let mut out: Vec<Alarm> = alarms.into_values().collect();
    out.sort_by(|a, b| (a.due, &a.id).cmp(&(b.due, &b.id)));
    out
}

/// A wake-up and the records that make it happen only once. They are written
/// together with the message, or not at all.
#[derive(Debug)]
pub struct Wake {
    pub note: String,
    pub receipts: Vec<SessionPayload>,
}

pub fn wake(entries: &[SessionEntry], now: DateTime<Utc>) -> Option<Wake> {
    let mut lines = Vec::new();
    let mut receipts = Vec::new();
    for alarm in active(entries).into_iter().take_while(|a| a.due <= now) {
        // After a sleep or a closed session, once is enough.
        let (next, missed) = match alarm.every {
            Some(Repeat::Seconds(s)) => {
                let missed = (now - alarm.due).num_seconds().max(0) / s;
                let step = missed
                    .checked_add(1)
                    .and_then(|k| k.checked_mul(s))
                    .and_then(Duration::try_seconds)
                    .and_then(|d| alarm.due.checked_add_signed(d))
                    .unwrap_or_else(|| now + Duration::seconds(s));
                (Some(step), missed)
            }
            Some(Repeat::Days(days)) => {
                // A nonexistent spring-forward time shifts just that occurrence.
                let after = |due: DateTime<Utc>| {
                    due.with_timezone(&Local)
                        .date_naive()
                        .checked_add_days(Days::new(days))
                        .and_then(|day| from_local(day.and_time(alarm.wall_time)))
                        .unwrap_or(due + Duration::days(days as i64))
                };
                let mut at = after(alarm.due);
                let mut missed = 0i64;
                while at <= now {
                    at = after(at);
                    missed += 1;
                }
                (Some(at), missed)
            }
            None => (None, 0),
        };
        let last = alarm.times.is_some_and(|times| alarm.rang + 1 >= times);
        let next = next.filter(|_| !last);
        let mut line = format!("- {} due {}", alarm.id, show(alarm.due));
        let late = now - alarm.due;
        if late >= Duration::seconds(60) {
            line.push_str(&format!(", {} late", span(late)));
        }
        if missed > 0 {
            line.push_str(&format!(", {missed} later occurrence(s) skipped"));
        }
        match (next, alarm.every) {
            (Some(at), Some(every)) => {
                line.push_str(&format!(", {}, next {}", every.describe(), show(at)))
            }
            (None, Some(_)) => line.push_str(", last occurrence"),
            _ => {}
        }
        line.push_str(&format!(": {}", alarm.message));
        lines.push(line);
        receipts.push(SessionPayload::Alarm {
            event: AlarmEvent::Rang { id: alarm.id, next },
        });
    }
    (!lines.is_empty()).then(|| Wake {
        note: format!(
            "{NOTICE} It is {}. You set the following earlier; this is not a new user message. The user's latest instructions take precedence.\n{}",
            show(now),
            lines.join("\n")
        ),
        receipts,
    })
}

/// Cancellations by the user, who may ask while a turn owns the session.
#[derive(Debug, Clone, Default)]
pub struct UserCancels {
    pending: Arc<Mutex<Vec<String>>>,
    applying: Arc<Mutex<()>>,
}

impl UserCancels {
    pub fn push(&self, id: &str) {
        self.pending.lock().unwrap().push(id.to_owned());
    }

    pub fn apply(&self, session: &mut SessionStore) -> Result<bool> {
        // Serialize consumers, but let the UI queue more requests during disk I/O.
        let _applying = self.applying.lock().unwrap();
        let ids = self.pending.lock().unwrap().clone();
        if ids.is_empty() {
            return Ok(false);
        }
        let count = ids.len();
        let known = active(&session.entries);
        let events: Vec<SessionPayload> = ids
            .into_iter()
            .filter(|id| known.iter().any(|a| a.id == *id))
            .map(|id| SessionPayload::Alarm {
                event: AlarmEvent::Cancelled { id, by_user: true },
            })
            .collect();
        let any = !events.is_empty();
        session.append_all(events)?;
        // Only acknowledge the prefix that was successfully processed.
        self.pending.lock().unwrap().drain(..count);
        Ok(any)
    }
}

/// The `schedule` tool.
pub fn execute(args: &Value, session: &mut SessionStore) -> Result<String> {
    let now = Utc::now();
    match args["action"]
        .as_str()
        .context("schedule requires 'action' (set | list | cancel)")?
    {
        "set" => {
            let known = active(&session.entries);
            ensure!(
                known.len() < MAX_ACTIVE,
                "{MAX_ACTIVE} alarms are already set; cancel some first"
            );
            let (message, due, every, times) = parse(args, now)?;
            let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
            session.append(SessionPayload::Alarm {
                event: AlarmEvent::Set {
                    id: id.clone(),
                    message,
                    due,
                    every,
                    times,
                },
            })?;
            let alarm = active(&session.entries)
                .into_iter()
                .find(|a| a.id == id)
                .context("Alarm was not recorded")?;
            Ok(with_caveat(record(&alarm, now), now))
        }
        "list" => {
            let alarms: Vec<Value> = active(&session.entries)
                .iter()
                .map(|a| record(a, now))
                .collect();
            Ok(with_caveat(json!({ "alarms": alarms }), now))
        }
        "cancel" => {
            let id = args["id"].as_str().unwrap_or_default().trim();
            let ids = find(&active(&session.entries), id)?;
            let events = ids.iter().map(|id| SessionPayload::Alarm {
                event: AlarmEvent::Cancelled {
                    id: id.clone(),
                    by_user: false,
                },
            });
            session.append_all(events.collect())?;
            Ok(json!({ "cancelled": ids }).to_string())
        }
        other => bail!("Unknown schedule action '{other}'. Use set, list, or cancel."),
    }
}

/// `all`, or an id that may be shortened as long as it stays unique.
pub fn find(alarms: &[Alarm], id: &str) -> Result<Vec<String>> {
    ensure!(!id.is_empty(), "Which alarm? Give its id, or 'all'.");
    let ids: Vec<String> = alarms
        .iter()
        .filter(|a| id == "all" || a.id.starts_with(id))
        .map(|a| a.id.clone())
        .collect();
    ensure!(!ids.is_empty(), "No active alarm '{id}'");
    ensure!(
        id == "all" || ids.len() == 1,
        "'{id}' matches {} alarms",
        ids.len()
    );
    Ok(ids)
}

type Request = (String, DateTime<Utc>, Option<Repeat>, Option<u64>);

fn parse(args: &Value, now: DateTime<Utc>) -> Result<Request> {
    for (key, value) in args.as_object().context("Expected an object")? {
        let empty_id = key == "id" && value.as_str().is_some_and(|s| s.trim().is_empty());
        ensure!(
            value.is_null()
                || empty_id
                || ["action", "message", "in", "at", "every", "times"].contains(&key.as_str()),
            "Unknown parameter '{key}'. Use message, in, at, every, or times."
        );
    }
    let text = |key: &str| -> Result<Option<&str>> {
        match &args[key] {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.trim()).filter(|s| !s.is_empty())),
            _ => bail!("'{key}' must be a string"),
        }
    };
    let message = text("message")?.context("Say in 'message' what to do when the alarm rings")?;
    ensure!(
        message.chars().count() <= MAX_MESSAGE_CHARS,
        "message is longer than {MAX_MESSAGE_CHARS} characters; put the details in a file"
    );
    let every = text("every")?.map(Repeat::parse).transpose()?;
    let due = match (text("in")?, text("at")?, every) {
        (Some(_), Some(_), _) => bail!("Give either 'in' or 'at', not both"),
        (Some(delay), None, _) => {
            let (n, unit) = split_unit(delay)?;
            now + Duration::try_seconds(seconds(n, unit)?).context("Too far ahead")?
        }
        (None, Some(at), _) => parse_time(at, now)?,
        (None, None, Some(every)) => every.after(now),
        (None, None, None) => {
            bail!("When? Give 'in' (e.g. 20m), 'at' (e.g. 15:30), or 'every' (e.g. 1h)")
        }
    };
    ensure!(
        due > now,
        "{} is in the past; it is {}",
        show(due),
        show(now)
    );
    ensure!(
        due - now <= Duration::days(MAX_AHEAD_DAYS),
        "At most {MAX_AHEAD_DAYS} days ahead"
    );
    let times = match &args["times"] {
        Value::Null => None,
        n => {
            let count = n.as_u64().context("times must be a positive integer")?;
            if every.is_none() && count <= 1 {
                // Models that fill every schema field send times=0 or times=1
                // for a one-shot alarm.
                None
            } else {
                ensure!(count > 0, "times must be a positive integer");
                ensure!(every.is_some(), "'times' needs 'every'");
                Some(count)
            }
        }
    };
    Ok((message.to_owned(), due, every, times))
}

fn split_unit(text: &str) -> Result<(u64, char)> {
    let text = text.trim();
    let unit = text.chars().last().filter(char::is_ascii_alphabetic);
    let number = unit.map_or(text, |_| &text[..text.len() - 1]);
    let n = number
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .with_context(|| format!("Cannot read '{text}'; use e.g. 90s, 20m, 2h, 1d"))?;
    Ok((n, unit.unwrap_or('s').to_ascii_lowercase()))
}

fn seconds(n: u64, unit: char) -> Result<i64> {
    let size = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        'w' => 604_800,
        _ => bail!("Unknown unit '{unit}'; use s, m, h, d or w"),
    };
    n.checked_mul(size)
        .and_then(|s| i64::try_from(s).ok())
        .filter(|s| *s <= MAX_AHEAD_DAYS * 86_400)
        .with_context(|| format!("At most {MAX_AHEAD_DAYS} days"))
}

/// Local time unless an offset is given. A bare time means its next occurrence.
fn parse_time(text: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    if let Ok(at) = DateTime::parse_from_rfc3339(text) {
        return Ok(at.to_utc());
    }
    for format in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(at) = NaiveDateTime::parse_from_str(text, format) {
            return local_occurrence(at, now).context("No such local time");
        }
    }
    let time = NaiveTime::parse_from_str(text, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(text, "%H:%M:%S"))
        .ok()
        .with_context(|| {
            format!("Cannot read time '{text}'; use 15:30, 2026-01-31 15:30 or RFC 3339")
        })?;
    let today = now.with_timezone(&Local).date_naive();
    [Some(today), today.succ_opt()]
        .into_iter()
        .flatten()
        .filter_map(|day| local_occurrence(day.and_time(time), now))
        .find(|at| *at > now)
        .context("No such local time")
}

fn local_occurrence(at: NaiveDateTime, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if let chrono::LocalResult::Ambiguous(a, b) = Local.from_local_datetime(&at) {
        // Local backends can return the two offsets in either order.
        let first = a.min(b);
        return Some(if first > now { first } else { a.max(b) }.to_utc());
    }
    from_local(at)
}

/// The earlier of two when clocks go back; an hour on when they skip it.
fn from_local(at: NaiveDateTime) -> Option<DateTime<Utc>> {
    let earliest = |time| match Local.from_local_datetime(&time) {
        chrono::LocalResult::Single(t) => Some(t.to_utc()),
        chrono::LocalResult::Ambiguous(a, b) => Some(a.min(b).to_utc()),
        chrono::LocalResult::None => None,
    };
    earliest(at).or_else(|| earliest(at + Duration::hours(1)))
}

fn record(alarm: &Alarm, now: DateTime<Utc>) -> Value {
    json!({
        "id": alarm.id,
        "due": show(alarm.due),
        "in": span(alarm.due - now),
        "repeat": alarm.every.map(Repeat::describe),
        "rang": alarm.rang,
        "times": alarm.times,
        "message": alarm.message,
    })
}

fn with_caveat(mut record: Value, now: DateTime<Utc>) -> String {
    record["now"] = json!(show(now));
    if !WAKES.load(Ordering::Relaxed) {
        record["warning"] = json!(
            "This process ends with the current turn, so nothing will wake you on time. Alarms ring when the session is next opened interactively or with --stay. If the work must happen now, wait for it in this turn instead."
        );
    }
    record.to_string()
}

pub fn show(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string()
}

pub fn span(time: Duration) -> String {
    let s = time.num_seconds().max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        3600..86_400 => format!("{}h {:02}m", s / 3600, s / 60 % 60),
        _ => format!("{}d {:02}h", s / 86_400, s / 3600 % 24),
    }
}

/// `/schedule`.
pub fn overview(alarms: &[Alarm], now: DateTime<Utc>) -> Vec<String> {
    let mut out = vec![format!("Now {}", show(now)), String::new()];
    for alarm in alarms {
        let when = if alarm.due > now {
            format!("in {}", span(alarm.due - now))
        } else {
            "due".into()
        };
        let mut head = format!("{}  {}  ({when})", alarm.id, show(alarm.due));
        if let Some(every) = alarm.every {
            head.push_str(&format!("  {}", every.describe()));
            match alarm.times {
                Some(times) => head.push_str(&format!(", {} of {times} done", alarm.rang)),
                None => head.push_str(&format!(", rang {} time(s), until cancelled", alarm.rang)),
            }
        }
        out.push(head);
        out.extend(alarm.message.lines().map(|line| format!("    {line}")));
        out.push(String::new());
    }
    out.push(
        "Cancel with /schedule cancel <id | all>. Alarms ring while this session is open.".into(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, SessionStore) {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionStore::open_at(dir.path().join("s.jsonl")).unwrap();
        (dir, session)
    }

    fn set(session: &mut SessionStore, args: Value) -> Result<Alarm> {
        let mut args = args;
        args["action"] = json!("set");
        let out: Value = serde_json::from_str(&execute(&args, session)?)?;
        Ok(active(&session.entries)
            .into_iter()
            .find(|a| out["id"] == a.id)
            .unwrap())
    }

    #[test]
    fn times_are_read_as_a_person_would_mean_them() {
        let (_dir, mut s) = store();
        let now = Utc::now();
        let near = |at: DateTime<Utc>, secs: i64| {
            (at - now - Duration::seconds(secs)).num_seconds().abs() <= 2
        };
        for (text, secs) in [
            ("90", 90),
            ("90s", 90),
            ("20m", 1200),
            ("2h", 7200),
            ("1d", 86_400),
        ] {
            assert!(
                near(
                    set(&mut s, json!({"message": "x", "in": text}))
                        .unwrap()
                        .due,
                    secs
                ),
                "{text}"
            );
        }
        let clock = (now + Duration::minutes(5)).with_timezone(&Local);
        let at = set(
            &mut s,
            json!({"message": "x", "at": clock.format("%H:%M").to_string()}),
        )
        .unwrap()
        .due;
        assert!(at > now && at - now <= Duration::minutes(5), "{at}");
        // A time that has passed today means tomorrow.
        let past = (now - Duration::minutes(5)).with_timezone(&Local);
        let at = set(
            &mut s,
            json!({"message": "x", "at": past.format("%H:%M").to_string()}),
        )
        .unwrap()
        .due;
        assert!(at - now > Duration::hours(22), "{at}");
        for bad in [
            json!({"in": "5m"}),
            json!({"message": "x"}),
            json!({"message": "x", "in": "5m", "at": "10:00"}),
            json!({"message": "x", "in": "soon"}),
            json!({"message": "x", "in": "0m"}),
            json!({"message": "x", "in": "99999999999999999d"}),
            json!({"message": "x", "at": "2001-01-01 00:00"}),
            json!({"message": "x", "at": "25:00"}),
            json!({"message": "x", "every": "5s"}),
            json!({"message": "x", "in": "5m", "times": 3}),
            json!({"message": "x", "every": "5m", "times": 0}),
            json!({"message": "x", "in": "5m", "every": 300}),
            json!({"message": "x", "in": 60}),
            json!({"message": "x", "in": "5m", "repeat": "1h"}),
        ] {
            assert!(set(&mut s, bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn long_dormancy_on_second_repeat_skips_in_constant_time() {
        let (_dir, mut s) = store();
        let alarm = set(&mut s, json!({"message": "tick", "every": "60s"})).unwrap();
        let later = alarm.due + Duration::days(365) + Duration::seconds(30);
        let woken = wake(&s.entries, later).unwrap();
        assert!(
            woken.note.contains("525600 later occurrence(s) skipped"),
            "{}",
            woken.note
        );
        s.append_all(woken.receipts).unwrap();
        let left = active(&s.entries);
        assert_eq!(left.len(), 1);
        assert_eq!(
            left[0].due,
            alarm.due + Duration::days(365) + Duration::seconds(60)
        );
    }

    #[test]
    fn rings_once_and_repeats_without_piling_up() {
        let (_dir, mut s) = store();
        let once = set(&mut s, json!({"message": "check build", "in": "10m"})).unwrap();
        let often = set(
            &mut s,
            json!({"message": "poll", "every": "5m", "times": 3}),
        )
        .unwrap();
        assert!(wake(&s.entries, Utc::now()).is_none());
        // Asleep for 21 minutes: the repeating one is due four times over.
        let later = Utc::now() + Duration::minutes(21);
        let first = wake(&s.entries, later).unwrap();
        assert!(first.note.starts_with(NOTICE) && first.note.contains("check build"));
        assert!(
            first.note.contains("3 later occurrence(s) skipped"),
            "{}",
            first.note
        );
        assert_eq!(
            wake(&s.entries, later).unwrap().receipts.len(),
            2,
            "unwritten receipts change nothing"
        );
        s.append_all(first.receipts).unwrap();
        let left = active(&s.entries);
        assert_eq!((left.len(), &left[0].id, left[0].rang), (1, &often.id, 1));
        assert!(left[0].due > later && left[0].id != once.id);
        let reopened = SessionStore::open_at(s.path.clone()).unwrap();
        assert_eq!(active(&reopened.entries), left);
        for _ in 0..2 {
            let due = active(&s.entries)[0].due;
            let next = wake(&s.entries, due).unwrap();
            s.append_all(next.receipts).unwrap();
        }
        assert!(
            active(&s.entries).is_empty(),
            "three times means three times"
        );
    }

    #[test]
    fn daylight_saving_gap_and_overlap() {
        // Run under TZ=America/New_York. Other zones may have no such transition.
        let gap = "2026-03-08T02:30:00".parse().unwrap();
        if !matches!(Local.from_local_datetime(&gap), chrono::LocalResult::None) {
            return;
        }
        let (_dir, mut s) = store();
        let due = from_local("2026-03-07T02:30:00".parse().unwrap()).unwrap();
        s.append(SessionPayload::Alarm {
            event: AlarmEvent::Set {
                id: "a".into(),
                due,
                every: Some(Repeat::Days(1)),
                message: "alarm".into(),
                times: None,
            },
        })
        .unwrap();
        for _ in 0..2 {
            let now = active(&s.entries)[0].due;
            s.append_all(wake(&s.entries, now).unwrap().receipts)
                .unwrap();
        }
        assert_eq!(
            active(&s.entries)[0].due,
            from_local("2026-03-09T02:30:00".parse().unwrap()).unwrap()
        );
        let overlap = "2026-11-01T01:30:00".parse().unwrap();
        if let chrono::LocalResult::Ambiguous(first, last) = Local.from_local_datetime(&overlap) {
            assert_eq!(
                parse_time("01:30", first.min(last).to_utc()).unwrap(),
                first.max(last).to_utc()
            );
        }
    }

    #[test]
    fn daily_alarms_keep_their_wall_clock_time() {
        let at = from_local("2026-03-28T09:00:00".parse().unwrap()).unwrap();
        let mut next = at;
        for _ in 0..300 {
            next = Repeat::Days(1).after(next);
        }
        assert_eq!(
            next.with_timezone(&Local).format("%H:%M").to_string(),
            "09:00"
        );
    }

    #[test]
    fn failed_user_cancellation_is_retried_with_later_requests() {
        let (dir, mut s) = store();
        let a = set(&mut s, json!({"message": "a", "in": "1h"})).unwrap();
        let b = set(&mut s, json!({"message": "b", "in": "1h"})).unwrap();
        let cancels = UserCancels::default();
        cancels.push(&a.id);
        let path = std::mem::replace(&mut s.path, dir.path().join("s.jsonl/blocked"));
        assert!(cancels.apply(&mut s).is_err());
        s.path = path;
        cancels.clone().push(&b.id);
        assert!(cancels.apply(&mut s).unwrap());
        assert!(active(&s.entries).is_empty());
        assert!(cancels.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn ids_can_be_shortened_and_the_user_can_cancel_anytime() {
        let (_dir, mut s) = store();
        let a = set(&mut s, json!({"message": "a", "in": "1h"})).unwrap();
        set(&mut s, json!({"message": "b", "in": "1h"})).unwrap();
        let alarms = active(&s.entries);
        assert_eq!(find(&alarms, &a.id[..6]).unwrap().join(","), a.id);
        assert_eq!(find(&alarms, "all").unwrap().len(), 2);
        assert!(find(&alarms, "").is_err() && find(&alarms, "zzz").is_err());
        let cancels = UserCancels::default();
        cancels.push(&a.id);
        cancels.push("gone");
        assert!(cancels.apply(&mut s).unwrap() && !cancels.apply(&mut s).unwrap());
        assert_eq!(active(&s.entries).len(), 1);
        execute(&json!({"action": "cancel", "id": "all"}), &mut s).unwrap();
        assert!(active(&s.entries).is_empty());
    }

    #[test]
    fn set_accepts_zero_filled_optional_schema_fields_from_strict_models() {
        let (_dir, mut s) = store();
        // Strict schema models fill id="", at="", every="", and times=0 or 1 on one-shot set.
        for times in [0, 1] {
            let alarm = set(
                &mut s,
                json!({
                    "id": "",
                    "message": "check deploy",
                    "in": "5m",
                    "at": "",
                    "every": "",
                    "times": times
                }),
            )
            .unwrap();
            assert_eq!(alarm.message, "check deploy");
            assert_eq!(alarm.every, None);
            assert_eq!(alarm.times, None);
        }
        // Non-empty id on set and times >= 2 without every are still rejected.
        assert!(set(&mut s, json!({"id": "custom", "message": "x", "in": "5m"})).is_err());
        assert!(
            set(
                &mut s,
                json!({"id": "", "message": "x", "in": "5m", "times": 2})
            )
            .is_err()
        );
    }
}
