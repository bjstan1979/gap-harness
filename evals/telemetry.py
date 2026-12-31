#!/usr/bin/env python3
"""Layer 1 offline telemetry analyzer for gap-harness sessions and PI_GAP_TRACE logs.

Reads ~/.gap-harness/sessions/**/*.jsonl (and optional PI_GAP_TRACE JSONL) without
making any LLM API calls, producing quantitative behavioral diagnostics.
"""
from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from datetime import datetime
import json
from pathlib import Path
from typing import Any


ACTION_TOOLS = {"edit", "write", "bash", "undo", "bg_task"}


def parse_iso_ts(raw: str | None) -> float | None:
    if not raw or not isinstance(raw, str):
        return None
    try:
        # Handle trailing Z or +00:00
        return datetime.fromisoformat(raw.replace("Z", "+00:00")).timestamp()
    except ValueError:
        return None


def classify_tool_error(tool_name: str, output: str) -> str:
    text = (output or "").lower()
    if tool_name == "edit":
        if "hash" in text or "stale" in text or "changed since" in text or "must read" in text or "not read" in text:
            return "stale_or_unread"
        if "ambiguous" in text or "multiple" in text or "matches" in text:
            return "ambiguous_match"
        if "not found" in text or "no match" in text or "could not find" in text:
            return "no_match"
        if "line" in text and ("out of range" in text or "invalid" in text or "overlap" in text):
            return "invalid_line_range"
        if "json" in text or "missing" in text or "invalid" in text:
            return "invalid_args"
        return "other_edit_error"
    if tool_name == "bash":
        if "timed out" in text or "timeout" in text:
            return "timeout"
        if "cancelled" in text or "aborted" in text:
            return "cancelled"
        if "exit code" in text or "exited with" in text:
            return "nonzero_exit"
        return "other_bash_error"
    if tool_name == "read":
        if "no such file" in text or "not found" in text or "does not exist" in text:
            return "not_found"
        if "directory" in text:
            return "is_directory"
        if "offset" in text or "beyond" in text:
            return "invalid_offset"
        return "other_read_error"
    if tool_name == "undo":
        if "conflict" in text or "active" in text or "running" in text:
            return "blocked_or_conflict"
        return "other_undo_error"
    return "other_error"


def analyze_session_file(path: Path) -> dict[str, Any]:
    entries: list[dict[str, Any]] = []
    torn_lines = 0
    with path.open("r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            s = line.strip()
            if not s:
                continue
            try:
                entries.append(json.loads(s))
            except json.JSONDecodeError:
                torn_lines += 1

    run_statuses: list[dict[str, Any]] = []
    models: Counter[str] = Counter()
    tool_calls: Counter[str] = Counter()
    tool_errors: Counter[str] = Counter()
    tool_error_reasons: dict[str, Counter[str]] = defaultdict(Counter)
    undo_actions: Counter[str] = Counter()
    shell_records = 0
    shell_journaled_files = 0
    shell_untracked = 0
    compactions = 0
    plan_updates = 0
    manual_checkpoints = 0
    auto_checkpoints = 0
    alarms = 0

    # Historical compatibility: track review effectiveness in archived sessions.
    # A turn starts on a user message (excluding harness recovery/shell notices if any)
    turns: list[dict[str, Any]] = []
    cur_turn: dict[str, Any] | None = None
    call_name_by_id: dict[str, str] = {}

    first_ts: float | None = None
    last_ts: float | None = None

    for entry in entries:
        ts = parse_iso_ts(entry.get("timestamp"))
        if ts is not None:
            if first_ts is None:
                first_ts = ts
            last_ts = ts

        etype = entry.get("type")
        if etype == "run":
            status = entry.get("status", "unknown")
            provider = entry.get("provider", "unknown")
            model = entry.get("model", "unknown")
            run_statuses.append({"status": status, "provider": provider, "model": model})
            if status == "running":
                models[f"{provider}/{model}"] += 1
        elif etype == "compaction":
            compactions += 1
        elif etype == "plan":
            plan_updates += 1
        elif etype == "checkpoint":
            if entry.get("auto"):
                auto_checkpoints += 1
            else:
                manual_checkpoints += 1
        elif etype == "alarm":
            alarms += 1
        elif etype == "shell":
            shell_records += 1
            if "journaled" in entry and isinstance(entry["journaled"], int):
                shell_journaled_files += entry["journaled"]
            else:
                shell_untracked += 1
        elif etype == "message":
            msg = entry.get("message") or {}
            role = msg.get("role")
            if role == "user":
                content = msg.get("content") or ""
                if not content.startswith("[The user ran a shell command]"):
                    cur_turn = {
                        "tools": [],
                        "review_events": [],
                        "active_review": None,
                    }
                    turns.append(cur_turn)
            elif role == "assistant":
                tcs = msg.get("tool_calls") or []
                for tc in tcs:
                    name = tc.get("name", "unknown")
                    tc_id = tc.get("id", "")
                    if tc_id:
                        call_name_by_id[tc_id] = name
                    tool_calls[name] += 1
                    if name == "undo":
                        try:
                            args = json.loads(tc.get("arguments") or "{}")
                            act = args.get("action", "undo") if isinstance(args, dict) else "unknown"
                        except json.JSONDecodeError:
                            act = "invalid_json"
                        undo_actions[act] += 1
                    if cur_turn is not None:
                        cur_turn["tools"].append(name)
                        if name == "gap_review":
                            rev = {"post_tools": [], "effective": False}
                            cur_turn["review_events"].append(rev)
                            cur_turn["active_review"] = rev
                        elif cur_turn["active_review"] is not None:
                            cur_turn["active_review"]["post_tools"].append(name)
                            if name in ACTION_TOOLS:
                                cur_turn["active_review"]["effective"] = True
            elif role == "tool":
                tname = msg.get("tool_name") or call_name_by_id.get(msg.get("tool_call_id", ""), "unknown")
                if msg.get("is_error"):
                    tool_errors[tname] += 1
                    reason = classify_tool_error(tname, msg.get("content") or "")
                    tool_error_reasons[tname][reason] += 1

    # Derive terminal status per run (a "running" entry followed by terminal status)
    terminal_runs: Counter[str] = Counter()
    pending_running = False
    for r in run_statuses:
        st = r["status"]
        if st == "running":
            if pending_running:
                terminal_runs["abandoned_running"] += 1
            pending_running = True
        else:
            terminal_runs[st] += 1
            pending_running = False
    if pending_running:
        terminal_runs["still_running_or_crashed"] += 1

    total_reviews = sum(len(t["review_events"]) for t in turns)
    effective_reviews = sum(
        1 for t in turns for r in t["review_events"] if r["effective"]
    )
    post_review_calls = sum(
        len(r["post_tools"]) for t in turns for r in t["review_events"]
    )
    coding_turns = sum(
        1 for t in turns if any(name in {"edit", "write", "bash"} for name in t["tools"])
    )
    turns_with_review = sum(1 for t in turns if t["review_events"])

    duration_sec = (last_ts - first_ts) if (first_ts is not None and last_ts is not None and last_ts >= first_ts) else 0.0

    return {
        "session_id": path.stem,
        "path": str(path),
        "entries": len(entries),
        "torn_lines": torn_lines,
        "duration_sec": round(duration_sec, 1),
        "models": dict(models),
        "terminal_runs": dict(terminal_runs),
        "turns": len(turns),
        "coding_turns": coding_turns,
        "turns_with_review": turns_with_review,
        "total_reviews": total_reviews,
        "effective_reviews": effective_reviews,
        "post_review_calls": post_review_calls,
        "tool_calls": dict(tool_calls),
        "tool_errors": dict(tool_errors),
        "tool_error_reasons": {k: dict(v) for k, v in tool_error_reasons.items()},
        "undo_actions": dict(undo_actions),
        "shell_records": shell_records,
        "shell_journaled_files": shell_journaled_files,
        "shell_untracked": shell_untracked,
        "compactions": compactions,
        "plan_updates": plan_updates,
        "manual_checkpoints": manual_checkpoints,
        "auto_checkpoints": auto_checkpoints,
        "alarms": alarms,
    }


def analyze_trace_file(path: Path) -> dict[str, Any]:
    counts: Counter[str] = Counter()
    stale_hits = 0
    unresolved_hits = 0
    budget_blocks = 0
    review_output_tokens: list[int] = []
    review_elapsed_ms: list[int] = []

    with path.open("r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            s = line.strip()
            if not s:
                continue
            try:
                ev = json.loads(s)
            except json.JSONDecodeError:
                continue
            et = ev.get("type", "unknown")
            counts[et] += 1
            if et == "review":
                if (ev.get("staleAfterTestCount") or 0) > 0:
                    stale_hits += 1
                if (ev.get("unresolvedFailureCount") or 0) > 0:
                    unresolved_hits += 1
            elif et == "review_end":
                if ev.get("budgetBlocked"):
                    budget_blocks += 1
                if isinstance(ev.get("reviewOutputTokens"), int):
                    review_output_tokens.append(ev["reviewOutputTokens"])
                if isinstance(ev.get("elapsedMs"), int):
                    review_elapsed_ms.append(ev["elapsedMs"])

    return {
        "events": dict(counts),
        "stale_evidence_hits": stale_hits,
        "unresolved_failure_hits": unresolved_hits,
        "budget_blocks": budget_blocks,
        "avg_review_output_tokens": round(sum(review_output_tokens) / len(review_output_tokens), 1)
        if review_output_tokens
        else 0.0,
        "avg_review_elapsed_ms": round(sum(review_elapsed_ms) / len(review_elapsed_ms), 1)
        if review_elapsed_ms
        else 0.0,
    }


def aggregate_sessions(session_files: list[Path], trace_path: Path | None = None) -> dict[str, Any]:
    per_session = [analyze_session_file(p) for p in sorted(session_files)]

    models: Counter[str] = Counter()
    terminal_runs: Counter[str] = Counter()
    tool_calls: Counter[str] = Counter()
    tool_errors: Counter[str] = Counter()
    tool_error_reasons: dict[str, Counter[str]] = defaultdict(Counter)
    undo_actions: Counter[str] = Counter()

    totals = Counter()
    for s in per_session:
        models.update(s["models"])
        terminal_runs.update(s["terminal_runs"])
        tool_calls.update(s["tool_calls"])
        tool_errors.update(s["tool_errors"])
        for tname, reasons in s["tool_error_reasons"].items():
            tool_error_reasons[tname].update(reasons)
        undo_actions.update(s["undo_actions"])
        for key in (
            "entries",
            "torn_lines",
            "turns",
            "coding_turns",
            "turns_with_review",
            "total_reviews",
            "effective_reviews",
            "post_review_calls",
            "shell_records",
            "shell_journaled_files",
            "shell_untracked",
            "compactions",
            "plan_updates",
            "manual_checkpoints",
            "auto_checkpoints",
            "alarms",
        ):
            totals[key] += s[key]

    total_tc = sum(tool_calls.values())
    total_te = sum(tool_errors.values())
    review_rate = (
        totals["turns_with_review"] / totals["coding_turns"]
        if totals["coding_turns"]
        else 0.0
    )
    review_effective_rate = (
        totals["effective_reviews"] / totals["total_reviews"]
        if totals["total_reviews"]
        else 0.0
    )
    avg_post_review_calls = (
        totals["post_review_calls"] / totals["total_reviews"]
        if totals["total_reviews"]
        else 0.0
    )

    report: dict[str, Any] = {
        "session_count": len(per_session),
        "totals": dict(totals),
        "models": dict(models),
        "terminal_runs": dict(terminal_runs),
        "tool_calls": dict(tool_calls),
        "tool_errors": dict(tool_errors),
        "tool_error_rate": round(total_te / total_tc, 4) if total_tc else 0.0,
        "tool_error_reasons": {k: dict(v) for k, v in tool_error_reasons.items()},
        "undo_actions": dict(undo_actions),
        "review_trigger_rate_on_coding_turns": round(review_rate, 4),
        "review_effective_rate": round(review_effective_rate, 4),
        "avg_post_review_calls": round(avg_post_review_calls, 2),
        "sessions": per_session,
    }
    if trace_path and trace_path.is_file():
        report["gap_trace"] = analyze_trace_file(trace_path)
    return report


def format_markdown(report: dict[str, Any]) -> str:
    t = report["totals"]
    lines = [
        "# gap-harness 会话行为遥测报告（第一层）",
        "",
        f"- **扫描会话数**：{report['session_count']}（总回合 {t.get('turns', 0)}，其中编码/命令回合 {t.get('coding_turns', 0)}，损坏残缺行 {t.get('torn_lines', 0)}）",
        f"- **模型分布**：{', '.join(f'`{k}` × {v}' for k, v in sorted(report['models'].items(), key=lambda x: -x[1])) or '无'}",
        f"- **运行终态**：{', '.join(f'`{k}`: {v}' for k, v in sorted(report['terminal_runs'].items(), key=lambda x: -x[1])) or '无'}",
        f"- **上下文与长程机制**：压缩 {t.get('compactions', 0)} 次 · `update_plan` {t.get('plan_updates', 0)} 次 · 闹钟 {t.get('alarms', 0)}",
        "",
        "## 1. 工具调用与摩擦度",
        "",
        "| 工具 | 调用次数 | 错误次数 | 错误率 | 主要错误分类 |",
        "|---|---:|---:|---:|---|",
    ]
    for name, count in sorted(report["tool_calls"].items(), key=lambda x: -x[1]):
        errs = report["tool_errors"].get(name, 0)
        rate = f"{(errs / count * 100):.1f}%" if count else "0.0%"
        reasons = report["tool_error_reasons"].get(name, {})
        reason_str = ", ".join(f"{k}:{v}" for k, v in sorted(reasons.items(), key=lambda x: -x[1])) or "-"
        lines.append(f"| `{name}` | {count} | {errs} | {rate} | {reason_str} |")

    lines.extend([
        "",
        f"总计工具调用 **{sum(report['tool_calls'].values())}** 次，总错误率 **{report['tool_error_rate'] * 100:.1f}%**。",
        "",
        "## 2. 文件撤销统计",
        "",
        f"- **Agent 主动 `undo` 调用**：{', '.join(f'`{k}`: {v}' for k, v in sorted(report['undo_actions'].items())) or '0 次'}",
    ])

    if t.get("total_reviews", 0):
        lines.extend([
            "",
            "### 历史 `gap_review` 统计",
            "",
            f"- **编码回合复核触发率**：{t.get('turns_with_review', 0)}/{t.get('coding_turns', 0)}（**{report['review_trigger_rate_on_coding_turns'] * 100:.1f}%**）",
            f"- **复核有效率**（复核后触发实际改动/命令）：{t.get('effective_reviews', 0)}/{t.get('total_reviews', 0)}（**{report['review_effective_rate'] * 100:.1f}%**），平均复核后新增工具调用 **{report['avg_post_review_calls']}** 次",
        ])

    if "gap_trace" in report:
        gt = report["gap_trace"]
        lines.extend([
            "",
            "## 3. 历史 `PI_GAP_TRACE` 统计",
            "",
            f"- 事件计数：{gt['events']}",
            f"- 命中 `staleAfterTest`：{gt['stale_evidence_hits']} · 命中 `unresolvedFailure`：{gt['unresolved_failure_hits']} · 触发预算熔断：{gt['budget_blocks']}",
            f"- 复核平均耗时：{gt['avg_review_elapsed_ms']} ms · 平均输出 Token：{gt['avg_review_output_tokens']}",
        ])

    return "\n".join(lines) + "\n"


def discover_sessions(sessions_dir: Path) -> list[Path]:
    if not sessions_dir.exists():
        return []
    return sorted(p for p in sessions_dir.rglob("*.jsonl") if not p.name.startswith(".torn-"))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Analyze gap-harness session JSONL telemetry.")
    parser.add_argument(
        "--sessions-dir",
        type=Path,
        default=Path.home() / ".gap-harness" / "sessions",
        help="Root directory containing gap-harness session JSONL files",
    )
    parser.add_argument("--trace", type=Path, default=None, help="Optional PI_GAP_TRACE JSONL file")
    parser.add_argument("--json-out", type=Path, default=None, help="Write raw JSON report to path")
    parser.add_argument("--md-out", type=Path, default=None, help="Write Markdown report to path")
    args = parser.parse_args(argv)

    files = discover_sessions(args.sessions_dir)
    report = aggregate_sessions(files, trace_path=args.trace)
    md = format_markdown(report)
    print(md, end="")

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")
    return 0


def pressure_counts(events):
    """Exact repeated line coordinates, not proof of unchanged file content."""
    seen = {}
    ranges = []
    checkpoints = reads = repeats = across = 0
    for event in events:
        if event["kind"] == "compact":
            checkpoints += 1
        elif event["kind"] == "read":
            reads += 1
            key = event["file"], event["start"], event["end"]
            ranges.append(key)
            if key in seen:
                repeats += 1
                across += seen[key] < checkpoints
            seen[key] = checkpoints
    # Merge inclusive spans without allocating one entry per line.
    last_file, right, overlap = None, 0, 0
    for file, start, end in sorted(ranges):
        if file != last_file:
            last_file, right = file, 0
        overlap += max(0, min(right, end) - start + 1)
        right = max(right, end)
    return dict(ranged_reads=reads, checkpoints=checkpoints, repeated_lines=overlap,
                repeated_ranges=repeats, repeats_across_checkpoints=across)


def analyze_long_horizon_sessions(session_files: list[Path]) -> dict[str, Any]:
    """Extract long-horizon behavioral diagnostics from root/worker session JSONL files."""
    rounds = 0
    solo_rounds = 0
    max_width = 0
    edits_by_file: Counter[str] = Counter()
    total_edits = 0
    edit_errors = 0
    edit_error_reasons: Counter[str] = Counter()
    call_name_by_id: dict[str, str] = {}

    for path in sorted(session_files):
        if not path.is_file():
            continue
        with path.open("r", encoding="utf-8", errors="replace") as fh:
            for raw in fh:
                s = raw.strip()
                if not s:
                    continue
                try:
                    entry = json.loads(s)
                except json.JSONDecodeError:
                    continue
                if entry.get("type") != "message":
                    continue
                msg = entry.get("message") or {}
                role = msg.get("role")
                if role == "assistant":
                    tcs = msg.get("tool_calls") or []
                    if tcs:
                        rounds += 1
                        width = len(tcs)
                        if width == 1:
                            solo_rounds += 1
                        if width > max_width:
                            max_width = width
                    for tc in tcs:
                        name = tc.get("name", "unknown")
                        tc_id = tc.get("id", "")
                        if tc_id:
                            call_name_by_id[tc_id] = name
                        if name == "edit":
                            total_edits += 1
                            try:
                                args = json.loads(tc.get("arguments") or "{}")
                            except json.JSONDecodeError:
                                args = {}
                            if isinstance(args, dict):
                                if isinstance(args.get("path"), str) and args["path"].strip():
                                    edits_by_file[args["path"].strip()] += 1
                                elif isinstance(args.get("files"), list):
                                    for item in args["files"]:
                                        if isinstance(item, dict) and isinstance(item.get("path"), str):
                                            p = item["path"].strip()
                                            if p:
                                                edits_by_file[p] += 1
                elif role == "tool":
                    tname = msg.get("tool_name") or call_name_by_id.get(msg.get("tool_call_id", ""), "unknown")
                    if tname == "edit" and msg.get("is_error"):
                        edit_errors += 1
                        edit_error_reasons[classify_tool_error("edit", msg.get("content") or "")] += 1

    rework_edits = sum(max(0, count - 1) for count in edits_by_file.values())
    total_file_edits = sum(edits_by_file.values())
    return {
        "tool_batches": {
            "rounds": rounds,
            "solo": solo_rounds,
            "max_width": max_width,
            "solo_ratio": round(solo_rounds / rounds, 4) if rounds else 0.0,
        },
        "edit_rework": {
            "total_edits": total_edits,
            "total_file_edits": total_file_edits,
            "unique_files": len(edits_by_file),
            "rework_edits": rework_edits,
            "edit_errors": edit_errors,
            "error_reasons": dict(edit_error_reasons),
        },
    }


if __name__ == "__main__":
    raise SystemExit(main())
