use crate::provider::types::{ChatMessage, ToolSpec};
#[path = "context_policy.rs"]
mod policy;
pub use policy::*;
#[path = "context_reduction.rs"]
mod reduction;
#[path = "context_summary.rs"]
mod summary;
pub use reduction::*;
pub use summary::*;

pub const AUTO_COMPACT_RATIO_NUM: usize = 80;
pub const AUTO_COMPACT_RESERVE_TOKENS: usize = 20_000;
pub const MAX_REDUCTION_LEVEL: u8 = 3;
const EST_TOKENS_PER_IMAGE: usize = 1_600;

pub fn auto_compact_enabled() -> bool {
    std::env::var("GAP_AUTO_COMPACT")
        .map(|v| v.trim() != "0")
        .unwrap_or(true)
}

pub fn auto_compact_override_tokens() -> Option<usize> {
    std::env::var("GAP_AUTO_COMPACT_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
}

/// Scale with the actual model window. Explicit thresholds are capped at the
/// window; the default leaves proportional headroom and a small-window reserve.
pub fn compute_auto_compact_threshold(
    context_window: usize,
    override_tokens: Option<usize>,
) -> usize {
    let window = context_window.max(1);
    if let Some(custom) = override_tokens.filter(|&n| n > 0) {
        return custom.min(window);
    }
    let by_ratio = ((window as u128 * AUTO_COMPACT_RATIO_NUM as u128) / 100) as usize;
    // Keep the reserve proportional for small context windows. A fixed 20k
    // reserve creates a sharp discontinuity just above 20k.
    let reserve =
        AUTO_COMPACT_RESERVE_TOKENS.min(window.saturating_sub(AUTO_COMPACT_RESERVE_TOKENS) / 2);
    let by_reserve = window.saturating_sub(reserve);
    by_ratio.min(by_reserve).max(1)
}

pub fn effective_context_limit_with(
    context_window: usize,
    auto_compact: bool,
    override_tokens: Option<usize>,
) -> usize {
    let window = context_window.max(1);
    if auto_compact {
        compute_auto_compact_threshold(window, override_tokens)
    } else {
        window
    }
}

/// Effective context budget used by the HUD (`100%` mark):
/// - Auto-compaction enabled: matches the actual auto-compaction threshold.
/// - Auto-compaction disabled (`GAP_AUTO_COMPACT=0`): falls back to the model's full window.
pub fn effective_context_limit(context_window: usize) -> usize {
    effective_context_limit_with(
        context_window,
        auto_compact_enabled(),
        auto_compact_override_tokens(),
    )
}

pub fn estimate_tools_tokens(tools: &[ToolSpec]) -> usize {
    tools
        .iter()
        .map(|t| {
            let schema = serde_json::to_string(&t.parameters).unwrap_or_default();
            estimate_tokens(&t.name)
                + estimate_tokens(&t.description)
                + estimate_tokens(&schema)
                + 12
        })
        .sum()
}

pub fn estimate_request_tokens(
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
) -> usize {
    estimate_tokens(system_prompt)
        + estimate_messages_tokens(messages)
        + estimate_tools_tokens(tools)
        + 16
}

/// Calibrates the local token estimate against the last server-reported `input_tokens`
/// using a clamped ratio (`obs_in / obs_est`, clamped to `[0.5, 2.0]` once `obs_est >= 256`).
/// - On growth (`est_ctx >= obs_est`), scales the incremental delta by the observed ratio.
/// - On shrinkage (e.g. right after compaction), scales `est_ctx` proportionally instead of
///   retaining a stale additive offset from the pre-compaction context.
pub fn calibrate_context_tokens(est_ctx: usize, last_observed: Option<(usize, usize)>) -> usize {
    match last_observed {
        Some((obs_in, obs_est)) if obs_est >= 256 && obs_in > 0 => {
            // Scale factor in permille [500, 2000] (i.e. 0.5x .. 2.0x).
            let scale_permille = ((obs_in as u128) * 1000 / (obs_est as u128)).clamp(500, 2000);
            if est_ctx >= obs_est {
                let delta = (est_ctx - obs_est) as u128;
                let scaled_delta = ((delta * scale_permille + 500) / 1000) as usize;
                obs_in.saturating_add(scaled_delta)
            } else {
                (((est_ctx as u128) * scale_permille + 500) / 1000) as usize
            }
        }
        Some((obs_in, obs_est)) => {
            if est_ctx >= obs_est {
                obs_in.saturating_add(est_ctx - obs_est)
            } else {
                obs_in.saturating_sub(obs_est - est_ctx)
            }
        }
        None => est_ctx,
    }
}

/// BPE-calibrated single-pass token estimator (in 1/100 token units):
/// accounts for CJK & fullwidth punctuation (~1.0 tok/char), code/JSON punctuation
/// (~0.70 tok/char), digits (~0.40 tok/char), newlines (~0.50), spaces (~0.15),
/// ASCII letters (~0.25), other BMP scripts (~0.65), and astral/emoji (~2.0).
pub(super) fn token_units(text: &str) -> usize {
    let mut units = 0usize;
    for ch in text.chars() {
        units += if ch.is_ascii() {
            if ch.is_ascii_alphabetic() {
                25
            } else if ch.is_ascii_digit() {
                40
            } else if ch == '\n' {
                50
            } else if ch.is_ascii_whitespace() {
                15
            } else {
                70
            }
        } else if is_cjk_or_fullwidth(ch) {
            100
        } else if (ch as u32) >= 0x1_0000 {
            200
        } else {
            65
        };
    }
    units
}

pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    ((token_units(text) + 50) / 100).max(1)
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

fn is_cjk_or_fullwidth(c: char) -> bool {
    is_cjk(c) || matches!(c as u32, 0x3000..=0x303F | 0xFF00..=0xFFEF)
}

pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

/// Estimates tokens contributed by replayed assistant `thinking` (`reasoning_content`).
/// When `all_turns` is `false`, counts only assistant messages in the active user turn
/// (matching `ReasoningReplay::Present`); when `true`, counts every assistant message
/// (matching `ReasoningReplay::Always`).
pub fn estimate_replayed_thinking_tokens(messages: &[ChatMessage], all_turns: bool) -> usize {
    let start = if all_turns {
        0
    } else {
        messages
            .iter()
            .rposition(|m| {
                matches!(
                    m,
                    ChatMessage::User { content, .. }
                        if !crate::agent::runner::is_async_notice(content)
                )
            })
            .map_or(0, |idx| idx + 1)
    };
    messages[start..]
        .iter()
        .map(|m| match m {
            ChatMessage::Assistant { thinking, .. } if !thinking.trim().is_empty() => {
                estimate_tokens(thinking)
            }
            _ => 0,
        })
        .sum()
}

pub fn estimate_message_tokens(m: &ChatMessage) -> usize {
    match m {
        ChatMessage::Harness { content } => estimate_tokens(content) + 4,
        ChatMessage::User { content, images } => {
            estimate_tokens(content) + images.len() * EST_TOKENS_PER_IMAGE + 4
        }
        ChatMessage::Assistant {
            content,
            tool_calls,
            ..
        } => {
            // Exclude `thinking` by default; callers that replay
            // `reasoning_content` add `estimate_replayed_thinking_tokens`.
            let tc_toks: usize = tool_calls
                .iter()
                .map(|tc| estimate_tokens(&tc.name) + estimate_tokens(&tc.arguments) + 8)
                .sum();
            estimate_tokens(content) + tc_toks + 4
        }
        ChatMessage::Tool {
            content, images, ..
        } => estimate_tokens(content) + images.len() * EST_TOKENS_PER_IMAGE + 6,
    }
}

fn exceeds_chars(s: &str, limit: usize) -> bool {
    s.chars().nth(limit).is_some()
}

fn truncate_for_summary(s: &str, limit: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= limit {
        s.to_string()
    } else {
        // Verdicts and stack traces sit at the end of tool output.
        let tail = limit / 3;
        let head: String = chars[..limit - tail].iter().collect();
        let end: String = chars[chars.len() - tail..].iter().collect();
        format!("{head}… [{} chars truncated] …{end}", chars.len() - limit)
    }
}

/// Keep tool invocations and their complete result batches on the same side.
pub fn safe_split(items: &[(String, ChatMessage)], keep: usize) -> usize {
    let mut i = items.len().saturating_sub(keep);
    while i > 0 && matches!(items.get(i), Some((_, ChatMessage::Tool { .. }))) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_how_servers_reject_a_long_context() {
        for error in [
            r#"HTTP 400 Bad Request: {"code":"1261","message":"Prompt exceeds max length"}"#,
            "HTTP 400 Bad Request: Range of input length should be [1, 129024]",
            "Your request exceeded model token limit: 131072 (requested: 140000)",
            "the request exceeds the available context size, try increasing it",
            "The number of tokens to keep from the initial prompt is greater than the context length",
            "The input token count (1196265) exceeds the maximum number of tokens allowed (1048575)",
            "This model's maximum prompt length is 131072 but the request contains 537812 tokens",
            "Please reduce the length of the messages or completion",
            "litellm.ContextWindowExceededError: too long",
            "invalid params, context window exceeds limit",
            "This model's maximum context length is 8192 tokens",
        ] {
            assert!(is_context_error(error), "{error}");
        }
        for error in [
            "HTTP 429 Too Many Requests: Too many tokens, please wait",
            "Rate limit reached: token limit exceeded for this minute",
            "HTTP 400 Bad Request: tools exceeds the limit of 128",
            "HTTP 401 Unauthorized: invalid api key",
        ] {
            assert!(!is_context_error(error), "{error}");
        }
    }

    #[test]
    fn user_images_count_and_are_noted_in_summary_input() {
        let image = crate::provider::types::ImageAttachment {
            mime_type: "image/png".into(),
            data: "AA".into(),
        };
        let shown = ChatMessage::User {
            content: "look".into(),
            images: vec![image; 2],
        };
        assert!(estimate_messages_tokens(std::slice::from_ref(&shown)) > 2 * EST_TOKENS_PER_IMAGE);
        let items = vec![("e_1".to_owned(), shown)];
        assert!(
            build_budgeted_transcript(&items, None, 4000)
                .unwrap()
                .text
                .contains("look\n[2 image(s) attached; not shown]")
        );
    }

    #[test]
    fn cjk_token_estimator_and_fence_guard() {
        assert_eq!(estimate_tokens("你好世界"), 4);
        assert_eq!(estimate_tokens("hello world!"), 3);
        assert!(!has_unclosed_fence("```rust\nfn a() {}\n```"));
        assert!(has_unclosed_fence("```rust\nfn a() {}"));
        let prev = "## Key Decisions\n- Use Ratatui\n\n## Progress\n- Done";
        let next = "## Progress\n- Continued";
        let merged = merge_stable_sections(Some(prev), next);
        assert!(merged.contains("## Inherited Key Decisions"));
        assert!(merged.contains("- Use Ratatui"));
    }

    #[test]
    fn inherited_constraints_survive_repeated_compaction() {
        let first = "## Key Decisions\n- never touch vendor/";
        let second = merge_stable_sections(Some(first), "## Key Decisions\n- use sqlite");
        let third = merge_stable_sections(Some(&second), "## Key Decisions\n- use sqlite");
        let fourth = merge_stable_sections(Some(&third), "## Progress\n- done");
        for text in [&second, &third, &fourth] {
            assert_eq!(text.matches("never touch vendor/").count(), 1, "{text}");
            assert_eq!(text.matches("use sqlite").count(), 1, "{text}");
        }
        let facts: String = (0..5000).map(|i| format!("- rule {i}\n")).collect();
        let bulky = format!("## Key Decisions\n{facts}");
        let capped = merge_stable_sections(Some(&bulky), "## Progress\n- x");
        assert!(capped.chars().count() < MAX_INHERITED_CHARS + 1000 && capped.contains("dropped"));
    }

    #[test]
    fn merge_stable_sections_caps_total_budget_and_dedupes_known_rewrite() {
        let decs: String = (0..200)
            .map(|i| format!("- Architectural decision number {i} for storage subsystem\n"))
            .collect();
        let ctxs: String = (0..50)
            .map(|i| format!("- Stale git status line {i}: no code changes yet\n"))
            .collect();
        let bulky_both = format!("## Key Decisions\n{decs}\n## Critical Context\n{ctxs}");
        let capped = merge_stable_sections(Some(&bulky_both), "## Progress\n- step");
        assert!(
            capped.chars().count() < MAX_INHERITED_CHARS + 500,
            "summary exceeded inherited budget: {}",
            capped.chars().count()
        );
        // Volatile Critical Context from an earlier compaction must not be
        // resurrected as stale Inherited Critical Context.
        assert!(
            !capped.contains("Inherited Critical Context")
                && !capped.contains("no code changes yet"),
            "stale critical context leaked into inherited block: {capped}"
        );

        // Paraphrased line in new summary should suppress stale duplicate from prev
        let prev =
            "## Key Decisions\n- Implement core GKV2 storage layer using Python stdlib only.";
        let next = "## Key Decisions\n- Continue implementing core GKV2 storage layer using **Python stdlib only**.\n## Progress\n- done";
        let merged = merge_stable_sections(Some(prev), next);
        assert!(
            !merged.contains("## Inherited Key Decisions"),
            "paraphrased decision should not duplicate into Inherited block: {merged}"
        );
    }

    #[test]
    fn compaction_preserves_distinct_constraints_and_promotes_only_stable_copies() {
        let first = "## Key Decisions\n- Always enable remote writes for staging deployments.\n- Write only to /data/a for nightly snapshot jobs.\n- Keep the release gate until owners sign off.\n- Require `cache != 0` when recovering snapshots.";
        let second = merge_stable_sections(
            Some(first),
            "## Key Decisions\n- Always disable remote writes for staging deployments.\n- Write only to /data/b for nightly snapshot jobs.\n- Require `cache = 0` when recovering snapshots.\n## Critical Context\n- Keep the release gate until owners sign off.",
        );
        let third = merge_stable_sections(Some(&second), "## Progress\n- Continued");
        let inherited = extract_h2_section(&third, "Inherited Key Decisions").unwrap();
        for line in first.lines().skip(1).chain(second.lines().filter(|line| {
            line.contains("Always disable")
                || line.contains("/data/b")
                || line.contains("cache = 0")
        })) {
            assert!(
                inherited.lines().any(|actual| actual == line),
                "lost {line}: {third}"
            );
        }
    }

    #[test]
    fn seeded_multiround_compaction_retains_every_stable_constraint_within_budget() {
        use std::collections::{BTreeMap, BTreeSet};

        // Fixed seeds and integer-only sampling make failures reproducible.
        for seed in [1_u64, 0xc0ffee, 0xdead_beef, 0x1234_5678] {
            let mut state = seed;
            let mut next = |upper| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % upper
            };
            let mut previous = None;
            let mut expected = BTreeSet::new();
            for round in 0..64 {
                let mut stable = BTreeSet::new();
                let mut volatile = BTreeSet::new();
                for _ in 0..5 {
                    let action = ["enable", "disable"][next(2) as usize];
                    let slot = next(8);
                    let condition = ["!=", "="][next(2) as usize];
                    let text =
                        format!("- {action} writes for /data/{slot} if `缓存 {condition} 0`.");
                    if round % 5 != 4 && next(3) == 0 {
                        stable.insert(text);
                    } else {
                        // Can echo old decisions or introduce non-stable lookalikes.
                        volatile.insert(text);
                    }
                }
                expected.extend(stable.iter().cloned());
                assert!(
                    expected
                        .iter()
                        .map(|line| line.chars().count() + 2)
                        .sum::<usize>()
                        <= MAX_INHERITED_CHARS
                );
                let section = |heading: &str, lines: &BTreeSet<String>| {
                    format!(
                        "## {heading}\n{}",
                        lines.iter().cloned().collect::<Vec<_>>().join("\n")
                    )
                };
                let draft = format!(
                    "{}\n\n{}\n\n## Progress\n- Round {round}",
                    section("Key Decisions", &stable),
                    section("Critical Context", &volatile)
                );
                let merged = merge_stable_sections(previous.as_deref(), &draft);
                let mut actual = BTreeMap::new();
                for heading in ["Key Decisions", "Inherited Key Decisions"] {
                    if let Some(body) = extract_h2_section(&merged, heading) {
                        for line in body.lines().filter(|line| !line.is_empty()) {
                            *actual.entry(line.to_owned()).or_insert(0) += 1;
                        }
                    }
                }
                assert_eq!(
                    actual,
                    expected.iter().map(|line| (line.clone(), 1)).collect(),
                    "seed {seed:#x}, round {round}: {merged}"
                );
                previous = Some(merged);
            }
        }
    }

    #[test]
    fn transcript_keeps_call_arguments_and_the_end_of_output() {
        use crate::provider::types::ToolCall;
        let items = [
            (
                "e_1".to_string(),
                ChatMessage::Assistant {
                    content: String::new(),
                    thinking: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "c".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"cargo test"}"#.into(),
                    }],
                    responses: None,
                },
            ),
            (
                "e_2".to_string(),
                ChatMessage::Tool {
                    process: None,
                    tool_call_id: "c".into(),
                    tool_name: "bash".into(),
                    content: format!("{}test result: FAILED", "x".repeat(9000)),
                    is_error: true,
                    images: Vec::new(),
                },
            ),
        ];
        let CompactionTranscript {
            text,
            history_refs: refs,
            ..
        } = build_budgeted_transcript(&items, None, 4000).unwrap();
        assert!(text.contains("cargo test") && text.contains("test result: FAILED"));
        assert!(text.len() > 9000 && refs.is_empty());
    }

    #[test]
    fn dynamic_auto_compact_threshold_scales_with_context_window() {
        for (window, expected) in [
            (19_999, 15_999),
            (20_000, 16_000),
            (20_001, 16_000),
            (24_000, 19_200),
            (60_000, 40_000),
        ] {
            assert_eq!(compute_auto_compact_threshold(window, None), expected);
        }
        let mut last = 0;
        for window in 1000..=100_000 {
            let threshold = compute_auto_compact_threshold(window, None);
            assert!(
                threshold >= last && threshold >= window / 2,
                "window={window}"
            );
            last = threshold;
        }
        assert_eq!(compute_auto_compact_threshold(64_000, None), 44_000);
        assert_eq!(compute_auto_compact_threshold(128_000, None), 102_400);
        assert_eq!(compute_auto_compact_threshold(168_000, None), 134_400);
        assert_eq!(compute_auto_compact_threshold(200_000, None), 160_000);
        assert_eq!(compute_auto_compact_threshold(272_000, None), 217_600);
        assert_eq!(compute_auto_compact_threshold(500_000, None), 400_000);
        assert_eq!(compute_auto_compact_threshold(1_000_000, None), 800_000);
        assert_eq!(compute_auto_compact_threshold(16_000, None), 12_800);

        // Explicit override bypasses the formula and clamps to model window
        assert_eq!(
            compute_auto_compact_threshold(1_000_000, Some(500_000)),
            500_000
        );
        assert_eq!(
            compute_auto_compact_threshold(128_000, Some(200_000)),
            128_000
        );

        // Disabling auto-compact falls back to full context window
        assert_eq!(effective_context_limit_with(272_000, true, None), 217_600);
        assert_eq!(effective_context_limit_with(272_000, false, None), 272_000);
    }

    #[test]
    fn calibrate_context_tokens_tracks_growth_and_shrinkage() {
        assert_eq!(calibrate_context_tokens(50_000, None), 50_000);
        // Observed ratio 45_000 / 42_000 = 1.071x: growth delta +8_000 scales by 1.071x -> +8_568
        assert_eq!(
            calibrate_context_tokens(50_000, Some((45_000, 42_000))),
            53_568
        );
        // Shrinkage (e.g. post-compaction) scales proportionally: 32_000 * 1.071 -> 34_272
        assert_eq!(
            calibrate_context_tokens(32_000, Some((45_000, 42_000))),
            34_272
        );
    }

    #[test]
    fn token_estimator_distinguishes_code_cjk_punct_and_emoji() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("，。！？"), 4);
        assert_eq!(estimate_tokens("😀🎉"), 4);
        let json_sample = r#"{"a":123,"b":[1,2,3]}"#;
        // Much closer to real BPE (~14) than naive len/4 (5).
        assert!(estimate_tokens(json_sample) >= 10);
    }

    #[test]
    fn estimate_messages_tokens_excludes_unsent_thinking_and_counts_tool_calls() {
        let with_thinking = vec![ChatMessage::Assistant {
            content: "done".into(),
            thinking: "reasoning ".repeat(10_000),
            tool_calls: vec![crate::provider::types::ToolCall {
                id: "c1".into(),
                name: "write".into(),
                arguments: r#"{"path":"a.rs","content":"hello"}"#.into(),
            }],
            responses: None,
        }];
        let without_thinking = vec![ChatMessage::Assistant {
            content: "done".into(),
            thinking: String::new(),
            tool_calls: vec![crate::provider::types::ToolCall {
                id: "c1".into(),
                name: "write".into(),
                arguments: r#"{"path":"a.rs","content":"hello"}"#.into(),
            }],
            responses: None,
        }];
        assert_eq!(
            estimate_messages_tokens(&with_thinking),
            estimate_messages_tokens(&without_thinking)
        );
        assert!(estimate_messages_tokens(&with_thinking) < 100);
    }

    #[test]
    fn recovery_context_degrades_across_levels_and_bounds_large_payloads() {
        let items = vec![
            ("e1".to_string(), ChatMessage::user("u".repeat(50_000))),
            (
                "e2".to_string(),
                ChatMessage::Assistant {
                    content: "a".repeat(20_000),
                    thinking: "t".repeat(20_000),
                    tool_calls: vec![crate::provider::types::ToolCall {
                        id: "tc1".into(),
                        name: "write".into(),
                        arguments: format!(r#"{{"content":"{}"}}"#, "w".repeat(50_000)),
                    }],
                    responses: None,
                },
            ),
            (
                "e3".to_string(),
                ChatMessage::Tool {
                    process: None,
                    tool_call_id: "tc1".into(),
                    tool_name: "write".into(),
                    content: "r".repeat(20_000),
                    is_error: false,
                    images: Vec::new(),
                },
            ),
        ];

        let l1 = recovery_context_at_level(&items, 1, |_| false);
        let l2 = recovery_context_at_level(&items, 2, |_| false);
        let l3 = recovery_context_at_level(&items, 3, |_| false);

        let t1 = estimate_messages_tokens(&l1);
        let t2 = estimate_messages_tokens(&l2);
        let t3 = estimate_messages_tokens(&l3);
        assert!(
            t1 > t2 && t2 > t3,
            "expected t1({t1}) > t2({t2}) > t3({t3})"
        );
        assert!(t3 < 1_500, "level 3 should be compact, got {t3} tokens");

        for msgs in [&l1, &l2, &l3] {
            for msg in msgs {
                if let ChatMessage::Assistant {
                    thinking,
                    tool_calls,
                    ..
                } = msg
                {
                    assert!(thinking.is_empty());
                    for tc in tool_calls {
                        let parsed: serde_json::Value = serde_json::from_str(&tc.arguments)
                            .expect("truncated tool arguments must stay valid JSON");
                        assert_eq!(parsed["_truncated"], true);
                    }
                }
            }
        }
    }

    #[test]
    fn cjk_transcript_fits_token_budget() {
        // 300 CJK characters = 900 UTF-8 bytes (> 800 bytes, <= 800 chars).
        let cjk_300 = "汉".repeat(300);
        let items = [(
            "e1".to_string(),
            ChatMessage::Tool {
                process: None,
                tool_call_id: "tc1".into(),
                tool_name: "bash".into(),
                content: cjk_300,
                is_error: false,
                images: Vec::new(),
            },
        )];
        let refs = build_budgeted_transcript(&items, None, 320)
            .unwrap()
            .history_refs;
        assert!(
            refs.is_empty(),
            "300 CJK chars and a short header fit in 320 tokens"
        );
    }

    #[test]
    fn harness_context_counts_tokens_without_claiming_user_intent() {
        let notice = ChatMessage::Harness {
            content: "notice".repeat(1000),
        };
        assert_eq!(
            estimate_messages_tokens(std::slice::from_ref(&notice)),
            estimate_tokens(&"notice".repeat(1000)) + 4
        );
        let items = [("e1".into(), notice)];
        let text = build_budgeted_transcript(&items, None, 4000).unwrap().text;
        assert!(text.starts_with("[e1 HARNESS]\nnotice"));
        assert!(
            matches!(&recovery_context_at_level(&items, 3, |_|false)[0], ChatMessage::Harness { content } if content.len() < 6000)
        );
    }

    #[test]
    fn reduced_history_keeps_only_current_attachments_before_the_cut() {
        let mut items: Vec<_> = ["old", "current"]
            .into_iter()
            .map(|id| {
                (
                    id.to_owned(),
                    ChatMessage::User {
                        content: id.into(),
                        images: vec![crate::provider::types::ImageAttachment {
                            mime_type: "image/png".into(),
                            data: id.into(),
                        }],
                    },
                )
            })
            .collect();
        items.extend((0..5).map(|n| {
            (
                n.to_string(),
                ChatMessage::Harness {
                    content: "note".into(),
                },
            )
        }));
        for level in 1..=3 {
            let reduced = recovery_context_at_level(&items, level, |id| id == "current");
            let data: Vec<_> = reduced
                .iter()
                .filter_map(|m| match m {
                    ChatMessage::User { images, .. } => images.first().map(|i| i.data.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(data, ["current"]);
        }
    }

    #[test]
    fn recovery_context_preserves_summary_and_real_requests_over_notices() {
        let items = vec![
            (
                "e1".to_string(),
                ChatMessage::user("[Compacted Session Summary]\n## Key Decisions\n- KEEP-DECISION"),
            ),
            ("e2".to_string(), ChatMessage::user("Real user constraint")),
            (
                "e3".to_string(),
                ChatMessage::Harness {
                    content: "<channels>not a request</channels>".into(),
                },
            ),
            (
                "e4".to_string(),
                ChatMessage::user("[Background task update] job done"),
            ),
            (
                "e5".to_string(),
                ChatMessage::user("[The user ran a shell command]\n$ ls\nok"),
            ),
            (
                "e6".to_string(),
                ChatMessage::Tool {
                    process: None,
                    tool_call_id: "tc_text".into(),
                    tool_name: "bash".into(),
                    content: "z".repeat(5_000),
                    is_error: false,
                    images: Vec::new(),
                },
            ),
        ];
        let reduced = recovery_context_at_level(&items, 2, |_| false);
        let first = match &reduced[0] {
            ChatMessage::User { content, .. } => content,
            other => panic!("expected User header, got {other:?}"),
        };
        assert!(first.contains("KEEP-DECISION"), "{first}");
        assert!(first.contains("Real user constraint"), "{first}");
        assert!(!first.contains("<channels>"), "{first}");
        let last_tool = match reduced.last().unwrap() {
            ChatMessage::Tool { content, .. } => content,
            other => panic!("expected Tool, got {other:?}"),
        };
        assert!(!last_tool.contains("images omitted"), "{last_tool}");
    }

    #[test]
    fn estimate_replayed_thinking_tokens_respects_turn_scope() {
        let msgs = vec![
            ChatMessage::user("first task"),
            ChatMessage::Assistant {
                content: "done".into(),
                thinking: "old reasoning words here".into(),
                tool_calls: Vec::new(),
                responses: None,
            },
            ChatMessage::user("second task"),
            ChatMessage::Assistant {
                content: "working".into(),
                thinking: "new reasoning".into(),
                tool_calls: Vec::new(),
                responses: None,
            },
        ];
        let active_only = estimate_replayed_thinking_tokens(&msgs, false);
        let all = estimate_replayed_thinking_tokens(&msgs, true);
        assert_eq!(active_only, estimate_tokens("new reasoning"));
        assert_eq!(
            all,
            estimate_tokens("old reasoning words here") + estimate_tokens("new reasoning")
        );
    }
}
