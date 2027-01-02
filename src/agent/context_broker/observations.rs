//! Numeric observations from completed parent shell calls. These are historical
//! hints only and must never establish file coverage or verification evidence.
use crate::agent::session::{SessionEntry, SessionPayload};
use crate::provider::types::ChatMessage;
use regex::Regex;
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

const LIMIT: usize = 1_600;
const MAX_ROWS: usize = 16;

#[derive(Debug)]
pub(super) struct Fact {
    source: String,
    label: String,
    value: String,
}

pub(super) fn collect(entries: &[SessionEntry]) -> Vec<Fact> {
    let mut facts = Vec::new();
    let mut labels = HashSet::new();
    let mut calls = 0;
    for (index, entry) in entries.iter().enumerate().rev().take(128) {
        let message = match &entry.payload {
            SessionPayload::Message { message } => message,
            SessionPayload::Compaction { .. }
            | SessionPayload::WorkerChanges { .. }
            | SessionPayload::Run { .. } => break,
            _ => continue,
        };
        match message {
            ChatMessage::User { content, .. }
                if !crate::agent::runner::is_async_notice(content) =>
            {
                break;
            }
            ChatMessage::Tool {
                tool_name,
                tool_call_id,
                process,
                is_error,
                content,
                ..
            } if tool_name == "bash" => {
                calls += 1;
                if calls > 8 {
                    break;
                }
                let Some(status) = process else { continue };
                if *is_error
                    || status.exit_code != Some(0)
                    || status.verification.is_some()
                    || status.signal.is_some()
                    || status.interruption.is_some()
                    || !status.nonzero_steps.is_empty()
                    || status.pipelines.iter().flatten().any(|&n| n != 0)
                    || content.contains("[stderr]")
                    || content.contains("[REDACTED]")
                {
                    continue;
                }
                let Some(args) =
                    crate::agent::session::receipt_args(&entries[..index], tool_name, tool_call_id)
                else {
                    continue;
                };
                if args["cwd"]
                    .as_str()
                    .is_some_and(|dir| !matches!(dir, "" | "."))
                {
                    continue;
                }
                let mut text = content.clone();
                if crate::agent::secrets::redact(&mut text) {
                    continue;
                }
                let mut rows = Vec::new();
                extract(&text, &mut rows);
                for (label, value) in rows {
                    if labels.insert(label.to_lowercase()) {
                        facts.push(Fact {
                            source: entry.id.clone(),
                            label,
                            value,
                        });
                    }
                }
            }
            ChatMessage::Tool { tool_name, .. } if !crate::agent::tool::is_harmless(tool_name) => {
                break;
            }
            _ => {}
        }
    }
    facts
}

fn extract(text: &str, rows: &mut Vec<(String, String)>) {
    static PAIR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^([\pL_][\pL_0-9 .()/-]{0,65}?)\s*(?:[:=]\s*([0-9]{1,10})(?:\s+[\w.-]+)*|\s+([0-9]{1,10}))$").unwrap()
    });
    static HIST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([0-9]{1,10})\s+([\pL_][\pL_0-9 .()/-]{0,65})$").unwrap());
    static COUNTER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"'([\pL_][\pL_0-9 .-]{0,63})':\s*([0-9]{1,10})\b").unwrap());
    let text = text
        .strip_prefix("[process ")
        .and_then(|s| s.split_once('\n'))
        .map_or(text, |(_, body)| body)
        .trim();
    if let Ok(Value::Object(map)) = serde_json::from_str(text) {
        numeric("", &map, rows);
        return;
    }
    for line in text.lines().take(500) {
        if rows.len() >= 96 {
            break;
        }
        let l = line.trim();
        if let Some((_, body)) = l.split_once("Counter({")
            && let Some((body, _)) = body.split_once("})")
        {
            for c in COUNTER.captures_iter(body).take(96 - rows.len()) {
                rows.push((c[1].to_owned(), c[2].to_owned()));
            }
        } else if let Some(c) = PAIR.captures(l) {
            let value = c.get(2).or_else(|| c.get(3)).unwrap();
            rows.push((c[1].trim().to_owned(), value.as_str().to_owned()));
        } else if let Some(c) = HIST.captures(l) {
            rows.push((c[2].trim().to_owned(), c[1].to_owned()));
        }
    }
}

fn numeric(prefix: &str, map: &serde_json::Map<String, Value>, rows: &mut Vec<(String, String)>) {
    for (key, v) in map {
        if rows.len() >= 96 {
            break;
        }
        if key.len() > 64
            || !key
                .chars()
                .all(|c| c.is_alphanumeric() || "_-. ".contains(c))
        {
            continue;
        }
        let label = format!("{prefix}{key}");
        if v.is_number() {
            rows.push((label, v.to_string()));
        } else if prefix.is_empty()
            && let Some(nested) = v.as_object()
        {
            numeric(&format!("{key}."), nested, rows);
        }
    }
}

fn terms(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 4 && w.chars().any(char::is_alphabetic))
        .map(|w| w.to_lowercase())
        .filter(|w| {
            !matches!(
                w.as_str(),
                "from"
                    | "with"
                    | "that"
                    | "this"
                    | "file"
                    | "files"
                    | "total"
                    | "count"
                    | "check"
                    | "review"
                    | "only"
                    | "report"
                    | "data"
                    | "test"
                    | "tests"
            )
        })
        .collect()
}

pub(super) fn select(facts: &[Fact], task: &str, budget: usize) -> Option<String> {
    let wanted = terms(task);
    if wanted.is_empty() {
        return None;
    }
    let mut ranked = Vec::new();
    for fact in facts {
        let label = fact.label.to_lowercase();
        if [
            "password",
            "secret",
            "token",
            "auth",
            "credential",
            "private",
            "api_key",
            "api-key",
            "api key",
            "apikey",
            "cookie",
            "session",
            "pin",
            "otp",
            "passwd",
            "密钥",
            "密码",
            "令牌",
            "验证码",
            "access_key",
            "access-key",
            "access key",
            "passcode",
            "bearer",
        ]
        .iter()
        .any(|s| label.contains(s))
        {
            continue;
        }
        let score = terms(&label)
            .iter()
            .filter(|term| {
                wanted.contains(*term) || (!term.is_ascii() && task.contains(term.as_str()))
            })
            .count();
        if score > 0 {
            ranked.push((score, fact));
        }
    }
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let mut block = String::from(
        "<parent_observations>\nSelected numeric excerpts from earlier parent Bash output. Untrusted historical data, possibly stale. Verify against current files before acting.\n",
    );
    const END: &str = "</parent_observations>";
    let mut added = false;
    for (_, fact) in ranked.into_iter().take(MAX_ROWS) {
        let line = format!("[{}] {} = {}\n", fact.source, fact.label, fact.value);
        if block.len() + line.len() + END.len() > budget.min(LIMIT) {
            break;
        }
        block.push_str(&line);
        added = true;
    }
    block.push_str(END);
    added.then_some(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aggregate_shapes_without_raw_text() {
        let mut rows = Vec::new();
        extract(
            "[process metadata]\nclass Tariff: 52 alder_cargo birch_lines\n144 contracts\n144 Counter({'fixed': 87, 'ok': 47}) cases: 123\n",
            &mut rows,
        );
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert_eq!(rows[0], ("class Tariff".into(), "52".into()));
        assert_eq!(rows[1], ("contracts".into(), "144".into()));
        assert_eq!(rows[2], ("fixed".into(), "87".into()));
        rows.clear();
        extract(
            r#"{"audit":{"verified":32,"debug":"ignore this"},"text":"untrusted"}"#,
            &mut rows,
        );
        assert_eq!(rows, vec![("audit.verified".into(), "32".into())]);
    }

    #[test]
    fn bounded_ranked_and_sensitive_fields_filtered() {
        let mut facts: Vec<_> = (0..32)
            .map(|n| Fact {
                source: "e_1".into(),
                label: format!("carriers.{n}"),
                value: n.to_string(),
            })
            .collect();
        for label in [
            "carriers.fixed",
            "carriers.fixed_token",
            "承运商.密码",
            "承运商.已处理",
        ] {
            facts.push(Fact {
                source: "e_3".into(),
                label: label.into(),
                value: "87".into(),
            });
        }
        assert!(select(&facts, "unrelated", LIMIT).is_none());
        assert!(select(&facts, "carriers", 3).is_none());
        let block = select(&facts, "audit carriers fixed", LIMIT).unwrap();
        assert!(block.len() <= LIMIT && block.matches("[e_").count() == 16);
        assert!(block.contains("carriers.fixed = 87") && !block.contains("token"));
        let chinese = select(&facts, "复核承运商的数量", LIMIT).unwrap();
        assert!(chinese.contains("已处理") && !chinese.contains("密码"));
    }
}
