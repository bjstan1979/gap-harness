use crate::provider::types::{ChatMessage, ToolSpec};
#[path = "context_prune.rs"]
mod prune;
#[path = "context_reduction.rs"]
mod reduction;
#[path = "context_summary.rs"]
mod summary;
pub use prune::*;
pub use reduction::*;
pub use summary::*;

pub const AUTO_COMPACT_RATIO_NUM: usize = 80;
pub const AUTO_COMPACT_RESERVE_TOKENS: usize = 20_000;
pub const AUTO_COMPACT_MAX_TOKENS: usize = 240_000;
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

/// Computes the dynamic auto-compaction trigger threshold for a model's context window:
/// - Explicit `override_tokens` (from `GAP_AUTO_COMPACT_TOKENS`) overrides the formula and
///   only clamps to the model's `context_window`.
/// - Otherwise: `min(80% of window, window - 20k reserve, 240k soft cap)` (falling back to
///   `80%` for tiny windows `<= 20k`).
pub fn compute_auto_compact_threshold(
    context_window: usize,
    override_tokens: Option<usize>,
) -> usize {
    let window = context_window.max(1);
    if let Some(custom) = override_tokens.filter(|&n| n > 0) {
        return custom.min(window);
    }
    let by_ratio = window.saturating_mul(AUTO_COMPACT_RATIO_NUM) / 100;
    // Keep the reserve proportional for small context windows. A fixed 20k
    // reserve creates a sharp discontinuity just above 20k.
    let reserve =
        AUTO_COMPACT_RESERVE_TOKENS.min(window.saturating_sub(AUTO_COMPACT_RESERVE_TOKENS) / 2);
    let by_reserve = window.saturating_sub(reserve);
    let dynamic = by_ratio.min(by_reserve).min(AUTO_COMPACT_MAX_TOKENS);
    if dynamic == 0 {
        by_ratio.max(1)
    } else {
        dynamic
    }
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
/// from the same pre-compaction context so auto-compaction and the HUD agree closely.
pub fn calibrate_context_tokens(est_ctx: usize, last_observed: Option<(usize, usize)>) -> usize {
    match last_observed {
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

/// CJK-aware fast token estimator (matching custom-compaction / context-optimizer):
/// 1 token per CJK character, ~4 ASCII chars per token.
pub fn estimate_tokens(text: &str) -> usize {
    let mut cjk = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if is_cjk(ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    cjk + other.div_ceil(4)
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|m| match m {
            ChatMessage::Harness { content } => estimate_tokens(content) + 4,
            ChatMessage::User { content, images } => {
                estimate_tokens(content) + images.len() * EST_TOKENS_PER_IMAGE + 4
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
                ..
            } => {
                // Wire serializers omit `thinking` when replaying assistant turns, so
                // exclude it from input token estimates. Custom endpoints may get it
                // back; the usage they report corrects the estimate.
                let tc_toks: usize = tool_calls
                    .iter()
                    .map(|tc| estimate_tokens(&tc.name) + estimate_tokens(&tc.arguments) + 8)
                    .sum();
                estimate_tokens(content) + tc_toks + 4
            }
            ChatMessage::Tool {
                content, images, ..
            } => estimate_tokens(content) + images.len() * EST_TOKENS_PER_IMAGE + 6,
        })
        .sum()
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
    fn user_images_count_and_leave_the_context_once_old() {
        let image = crate::provider::types::ImageAttachment {
            mime_type: "image/png".into(),
            data: "AA".into(),
        };
        let shown = ChatMessage::User {
            content: "look".into(),
            images: vec![image; 2],
        };
        assert!(estimate_messages_tokens(std::slice::from_ref(&shown)) > 2 * EST_TOKENS_PER_IMAGE);
        let recent = vec![("e_1".to_owned(), shown.clone())];
        let mut pruner = ContextPruner::default();
        assert_eq!(pruner.prune_all(&recent), std::slice::from_ref(&shown));
        let mut items = recent;
        items.push(("e_2".into(), ChatMessage::user("word ".repeat(200_000))));
        let sent = pruner.prune_all(&items);
        assert!(
            matches!(&sent[0], ChatMessage::User { content, images }
            if images.is_empty() && content.starts_with("look\n[2 attached image(s)")),
            "{:?}",
            sent[0]
        );
        // The same bytes ever after, so that the prompt cache holds.
        assert_eq!(pruner.prepare_messages(&items)[0], sent[0]);
        assert!(
            build_compaction_transcript(&items, None)
                .text
                .contains("look\n[2 image(s) attached]")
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
                },
            ),
            (
                "e_2".to_string(),
                ChatMessage::Tool {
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
        } = build_compaction_transcript(&items, None);
        assert!(text.contains("cargo test") && text.contains("test result: FAILED"));
        assert!(text.len() < 2500 && refs.len() == 1);
    }

    #[test]
    fn parallel_tool_results_reach_the_model_before_normal_pruning() {
        use crate::provider::types::ToolCall;
        let mut pruner = ContextPruner::default();
        let mut items = vec![(
            "call".into(),
            ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: (0..6)
                    .map(|i| ToolCall {
                        id: format!("c{i}"),
                        name: "read".into(),
                        arguments: format!(r#"{{"path":"p{i}"}}"#),
                    })
                    .collect(),
            },
        )];
        for i in 0..6 {
            items.push((
                format!("e{i}"),
                ChatMessage::Tool {
                    tool_call_id: format!("c{i}"),
                    tool_name: "read".into(),
                    content: "x".repeat(60_000),
                    is_error: false,
                    images: Vec::new(),
                },
            ));
        }
        // A steering message may arrive while the tools are executing.
        items.push(("extra".into(), ChatMessage::user("Check all six")));
        pruner.prepare_messages(&items);
        assert_eq!(pruner.pruned_count(), 0);

        let mut pressured = ContextPruner::default();
        pressured.prune_all(&items);
        assert!(pressured.pruned_count() > 0);

        items.push((
            "answer".into(),
            ChatMessage::Assistant {
                content: "Checked".into(),
                thinking: String::new(),
                tool_calls: Vec::new(),
            },
        ));
        pruner.prepare_messages(&items);
        assert!(pruner.pruned_count() > 0);
    }

    #[test]
    fn pruner_locks_stub_deterministically() {
        let mut pruner = ContextPruner::default();
        let old_big = "x".repeat(12_000);
        let recent_big = "y".repeat(200_000);
        let items = vec![
            (
                "e_1".into(),
                ChatMessage::Tool {
                    tool_call_id: "tc_1".into(),
                    tool_name: "read".into(),
                    content: old_big,
                    is_error: false,
                    images: Vec::new(),
                },
            ),
            ("e_2".into(), ChatMessage::user(recent_big)),
        ];
        assert!(
            matches!(&pruner.prepare_messages(&items)[0], ChatMessage::Tool { content, .. } if content.len() == 12_000),
            "one small result is not worth a cache miss"
        );
        let pass1 = pruner.prune_all(&items);
        let pass2 = pruner.prepare_messages(&items);
        assert_eq!(pass1[0], pass2[0]);
        if let ChatMessage::Tool { content, .. } = &pass1[0] {
            assert!(content.contains("history_ref"));
            assert!(content.contains("e_1"));
        } else {
            panic!("expected tool message");
        }
    }

    #[test]
    fn pruner_strips_old_image_attachments_deterministically() {
        use crate::provider::types::ImageAttachment;

        let mut pruner = ContextPruner::default();
        let items = vec![
            (
                "e_1".into(),
                ChatMessage::Tool {
                    tool_call_id: "tc_img".into(),
                    tool_name: "read".into(),
                    content: "Read image file [image/png]".into(),
                    is_error: false,
                    images: vec![ImageAttachment {
                        mime_type: "image/png".into(),
                        data: "AAAA".into(),
                    }],
                },
            ),
            ("e_2".into(), ChatMessage::user("y".repeat(200_000))),
        ];
        let pruned = pruner.prune_all(&items);
        if let ChatMessage::Tool {
            content, images, ..
        } = &pruned[0]
        {
            assert!(images.is_empty());
            assert!(content.contains("pruned from older history"));
        } else {
            panic!("expected tool message");
        }
    }

    /// Tokens the server cannot take from its cache over a session in which every
    /// step adds one result, and how large the largest request became.
    fn uncached_over_a_session(batch: usize) -> (usize, usize) {
        let mut pruner = ContextPruner::default();
        let (mut items, mut last): (Vec<(String, ChatMessage)>, Vec<ChatMessage>) =
            Default::default();
        let (mut uncached, mut largest) = (0, 0);
        for step in 0..80 {
            items.push((
                format!("e_{step}"),
                ChatMessage::Tool {
                    tool_call_id: format!("c_{step}"),
                    tool_name: "bash".into(),
                    content: format!("{step}{}", "x".repeat(12_000)),
                    is_error: false,
                    images: Vec::new(),
                },
            ));
            let now = pruner.prepare(&items, batch);
            let same = now.iter().zip(&last).take_while(|(a, b)| a == b).count();
            uncached += estimate_messages_tokens(&now[same..]);
            largest = largest.max(estimate_messages_tokens(&now));
            last = now;
        }
        (uncached, largest)
    }

    #[test]
    fn pruning_in_batches_keeps_the_upstream_cache_useful() {
        let (each_step, small) = uncached_over_a_session(0);
        let (batched, large) = uncached_over_a_session(PRUNE_BATCH_TOKENS);
        println!("uncached tokens: {each_step} -> {batched}; largest request: {small} -> {large}");
        assert!(batched * 3 < each_step, "{each_step} -> {batched}");
        assert!(
            large <= small + PRUNE_BATCH_TOKENS + 3_100,
            "{small} -> {large}"
        );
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
        assert_eq!(compute_auto_compact_threshold(1_000_000, None), 240_000);
        assert_eq!(compute_auto_compact_threshold(16_000, None), 12_800);

        // Explicit override bypasses soft cap and clamps to model window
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
    fn calibrate_context_tokens_tracks_growth_and_pruning() {
        assert_eq!(calibrate_context_tokens(50_000, None), 50_000);
        assert_eq!(
            calibrate_context_tokens(50_000, Some((45_000, 42_000))),
            53_000
        );
        assert_eq!(
            calibrate_context_tokens(32_000, Some((45_000, 42_000))),
            35_000
        );
    }

    #[test]
    fn pruner_counts_assistant_tool_call_arguments_in_protected_tail() {
        let mut pruner = ContextPruner::default();
        let old_tool = (
            "e1".to_string(),
            ChatMessage::Tool {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                content: "x".repeat(12_000),
                is_error: false,
                images: Vec::new(),
            },
        );
        // Large assistant tool_calls payload (~45k tokens) should fill the 40k protected tail
        // so the older bash output before it is pruned.
        let big_assistant = (
            "e2".to_string(),
            ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: vec![crate::provider::types::ToolCall {
                    id: "c2".into(),
                    name: "write".into(),
                    arguments: format!("{{\"content\":\"{}\"}}", "a".repeat(180_000)),
                }],
            },
        );
        let prepared = pruner.prune_all(&[old_tool, big_assistant]);
        assert_eq!(pruner.pruned_count(), 1);
        match &prepared[0] {
            ChatMessage::Tool { content, .. } => assert!(content.contains("history_ref")),
            other => panic!("expected tool message, got {other:?}"),
        }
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
        }];
        let without_thinking = vec![ChatMessage::Assistant {
            content: "done".into(),
            thinking: String::new(),
            tool_calls: vec![crate::provider::types::ToolCall {
                id: "c1".into(),
                name: "write".into(),
                arguments: r#"{"path":"a.rs","content":"hello"}"#.into(),
            }],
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
                },
            ),
            (
                "e3".to_string(),
                ChatMessage::Tool {
                    tool_call_id: "tc1".into(),
                    tool_name: "write".into(),
                    content: "r".repeat(20_000),
                    is_error: false,
                    images: Vec::new(),
                },
            ),
        ];

        let l1 = recovery_context_at_level(&items, 1);
        let l2 = recovery_context_at_level(&items, 2);
        let l3 = recovery_context_at_level(&items, 3);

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
    fn utf8_char_thresholds_do_not_overtrigger_on_cjk() {
        // 300 CJK characters = 900 UTF-8 bytes (> 800 bytes, <= 800 chars).
        let cjk_300 = "汉".repeat(300);
        let items = [(
            "e1".to_string(),
            ChatMessage::Tool {
                tool_call_id: "tc1".into(),
                tool_name: "bash".into(),
                content: cjk_300,
                is_error: false,
                images: Vec::new(),
            },
        )];
        let refs = build_compaction_transcript(&items, None).history_refs;
        assert!(
            refs.is_empty(),
            "300 CJK chars (900 bytes) should not exceed 800-char threshold"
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
        let text = build_compaction_transcript(&items, None).text;
        assert!(text.starts_with("[e1 HARNESS]\nnotice"));
        assert!(
            matches!(&recovery_context_at_level(&items, 3)[0], ChatMessage::Harness { content } if content.len() < 6000)
        );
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
                    tool_call_id: "tc_text".into(),
                    tool_name: "bash".into(),
                    content: "z".repeat(5_000),
                    is_error: false,
                    images: Vec::new(),
                },
            ),
        ];
        let reduced = recovery_context_at_level(&items, 2);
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
}
