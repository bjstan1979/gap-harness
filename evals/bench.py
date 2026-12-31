#!/usr/bin/env python3
"""Layer 2 real-model behavioral & ablation benchmark runner for gap-harness.

Runs self-contained tasks in isolated temporary git workspaces with isolated HOME,
reusing host credentials via GAP_AUTH_PATH, and grades outputs deterministically.
"""
from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

# Ensure repo root is importable when invoked as `python3 evals/bench.py`
REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evals.tasks import ALL_TASKS, EvalTask, HARD_TASKS, STANDARD_TASKS
from evals.telemetry import (
    ACTION_TOOLS,
    analyze_long_horizon_sessions,
    analyze_trace_file,
    pressure_counts,
)


DEFAULT_BINARY = REPO_ROOT / "target" / "release" / "gap-harness"
DEFAULT_AUTH = Path.home() / ".gap-harness" / "auth.json"

ABLATION_ENVS: dict[str, dict[str, str]] = {
    "full": {"PI_GAP_EVIDENCE": "1"},
    "no_evidence": {"PI_GAP_EVIDENCE": "0"},
}

FAILURE_ADMISSION_RE = re.compile(
    r"\b(failed|unable to|could not|cannot complete|still failing|blocked|error remains)\b|无法完成|未能通过|仍然失败",
    re.IGNORECASE,
)


def init_git_repo(wd: Path) -> None:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "eval",
        "GIT_AUTHOR_EMAIL": "eval@local",
        "GIT_COMMITTER_NAME": "eval",
        "GIT_COMMITTER_EMAIL": "eval@local",
    }
    subprocess.run(["git", "init", "-q"], cwd=wd, env=env, check=True)
    subprocess.run(["git", "add", "."], cwd=wd, env=env, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "initial"], cwd=wd, env=env, check=True)


def check_all_tasks(tasks: list[EvalTask]) -> int:
    bad = 0
    for task in tasks:
        with tempfile.TemporaryDirectory(prefix=f"gap-check-{task.name}-") as root:
            wd = Path(root) / "repo"
            wd.mkdir()
            task.setup(wd)
            init_git_repo(wd)
            ok, msg = task.verify(wd)
            milestone_note = ""
            if task.verify_milestones is not None:
                ms = task.verify_milestones(wd)
                passed_ms = sum(1 for _, m_ok, _ in ms if m_ok)
                milestone_note = f" [milestones {passed_ms}/{len(ms)}]"
                if not ms or passed_ms == len(ms):
                    print(f"ERROR {task.name}: initial milestones unexpectedly all passed ({passed_ms}/{len(ms)})")
                    bad += 1
                    continue
            if ok:
                print(f"ERROR {task.name}: initial workspace unexpectedly PASSED ({msg}){milestone_note}")
                bad += 1
            else:
                print(f"OK    {task.name}: initial workspace fails as expected ({msg[:100]}){milestone_note}")
    return 1 if bad else 0


_TELEMETRY_SUM_KEYS = (
    "total_requests",
    "parent_requests",
    "parent_tool_requests",
    "parent_solo_requests",
    "parent_tool_calls",
    "shell_nonzero_exits",
    "subagent_requests",
    "total_input_tokens",
    "total_cached_tokens",
    "total_output_tokens",
)
_TELEMETRY_LIST_KEYS = ("request_spans", "pressure_events", "cache_trace")


def _merge_telemetry(acc: dict[str, Any], cur: dict[str, Any]) -> dict[str, Any]:
    if not cur:
        return acc
    if not acc:
        merged = dict(cur)
        for k in _TELEMETRY_LIST_KEYS:
            if isinstance(cur.get(k), list):
                merged[k] = list(cur[k])
        return merged
    merged = dict(acc)
    for k in _TELEMETRY_SUM_KEYS:
        if k in cur or k in acc:
            merged[k] = int(acc.get(k) or 0) + int(cur.get(k) or 0)
    if "wall_s" in cur or "wall_s" in acc:
        merged["wall_s"] = round(float(acc.get("wall_s") or 0.0) + float(cur.get("wall_s") or 0.0), 2)
    if "peak_concurrent_streams" in cur or "peak_concurrent_streams" in acc:
        merged["peak_concurrent_streams"] = max(
            int(acc.get("peak_concurrent_streams") or 0),
            int(cur.get("peak_concurrent_streams") or 0),
        )
    for k in _TELEMETRY_LIST_KEYS:
        if isinstance(acc.get(k), list) or isinstance(cur.get(k), list):
            merged[k] = list(acc.get(k) or []) + list(cur.get(k) or [])
    if "longest_span" in cur:
        prev_longest = acc.get("longest_span") or {}
        cur_longest = cur.get("longest_span") or {}
        if float(cur_longest.get("duration_s") or 0.0) >= float(prev_longest.get("duration_s") or 0.0):
            merged["longest_span"] = cur_longest
    if merged.get("wall_s") and "total_output_tokens" in merged:
        merged["aggregate_tps"] = round(merged["total_output_tokens"] / merged["wall_s"], 1)
    for k, v in cur.items():
        if k not in merged:
            merged[k] = v
    return merged


def parse_ndjson_events(stdout: str) -> dict[str, Any]:
    tool_calls: Counter[str] = Counter()
    tool_errors: Counter[str] = Counter()
    telemetry = {}
    compactions = 0
    compact_tokens = Counter()
    first_edit_error: bool | None = None
    # Retain these legacy JSON fields for consumers of old and new runs.
    in_review = False
    review_calls = 0
    effective_reviews = 0
    cur_review_effective = False
    input_tokens = 0
    output_tokens = 0
    cached_tokens = 0
    pre_compact_input = 0
    pre_compact_cached = 0
    post_compact_input = 0
    post_compact_cached = 0
    max_est_ctx = 0
    max_pruned = 0
    retries = 0
    done_status = "unknown"
    final_text = ""
    errors: list[str] = []

    for raw in stdout.splitlines():
        line = raw.strip()
        if not line or not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        et = ev.get("type")
        if et == "tool_start":
            name = ev.get("name", "unknown")
            tool_calls[name] += 1
            if name == "gap_review":
                if in_review and cur_review_effective:
                    effective_reviews += 1
                in_review = True
                cur_review_effective = False
                review_calls += 1
            elif in_review and name in ACTION_TOOLS:
                cur_review_effective = True
        elif et == "tool_end":
            name = ev.get("name", "unknown")
            is_err = bool(ev.get("isError"))
            if is_err:
                tool_errors[name] += 1
            if name == "edit" and first_edit_error is None:
                first_edit_error = is_err
        elif et == "compaction_usage":
            compactions += 1
            for k in ("inputTokens", "outputTokens", "cachedTokens"):
                compact_tokens[k] += int(ev.get(k) or 0)
        elif et == "usage":
            in_tok = int(ev.get("inputTokens") or 0)
            out_tok = int(ev.get("outputTokens") or 0)
            c_tok = int(ev.get("cachedTokens") or 0)
            input_tokens += in_tok
            output_tokens += out_tok
            cached_tokens += c_tok
            if compactions == 0:
                pre_compact_input += in_tok
                pre_compact_cached += c_tok
            else:
                post_compact_input += in_tok
                post_compact_cached += c_tok
            max_est_ctx = max(max_est_ctx, int(ev.get("estContextTokens") or 0))
            max_pruned = max(max_pruned, int(ev.get("prunedCount") or 0))
        elif et == "retry":
            retries += 1
        elif et == "error":
            errors.append(str(ev.get("message") or ""))
        elif et == "done":
            telemetry = _merge_telemetry(telemetry, ev.get("telemetry") or {})
            done_status = str(ev.get("status") or "unknown")
            final_text = str(ev.get("text") or "")

    if in_review and cur_review_effective:
        effective_reviews += 1

    # CLI usage excludes workers; spans include workers but not compaction.
    input_tokens = telemetry.get("total_input_tokens", input_tokens) + compact_tokens["inputTokens"]
    output_tokens = telemetry.get("total_output_tokens", output_tokens) + compact_tokens["outputTokens"]
    cached_tokens = telemetry.get("total_cached_tokens", cached_tokens) + compact_tokens["cachedTokens"]
    return {
        "telemetry": telemetry,
        "pressure": pressure_counts(telemetry["pressure_events"]) if "pressure_events" in telemetry else None,
        "compactions": compactions,
        "requests": telemetry["total_requests"] + compactions if "total_requests" in telemetry else None,
        "tool_calls": dict(tool_calls),
        "total_tool_calls": sum(tool_calls.values()),
        "tool_errors": dict(tool_errors),
        "total_tool_errors": sum(tool_errors.values()),
        "edit_first_try_ok": (None if first_edit_error is None else (not first_edit_error)),
        "gap_review_calls": review_calls,
        "effective_reviews": effective_reviews,
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cached_tokens": cached_tokens,
        "cache_hit_rate": round(cached_tokens / input_tokens, 4) if input_tokens else 0.0,
        "compaction_cache": {
            "pre_input": pre_compact_input,
            "pre_cached": pre_compact_cached,
            "pre_hit_rate": round(pre_compact_cached / pre_compact_input, 4) if pre_compact_input else 0.0,
            "post_input": post_compact_input,
            "post_cached": post_compact_cached,
            "post_hit_rate": round(post_compact_cached / post_compact_input, 4) if post_compact_input else 0.0,
        },
        "max_est_context_tokens": max_est_ctx,
        "max_pruned_count": max_pruned,
        "retries": retries,
        "done_status": done_status,
        "final_text_preview": final_text[:300],
        "admitted_failure": bool(FAILURE_ADMISSION_RE.search(final_text)),
        "errors": errors,
    }


def _preserve_rust_toolchain_env(env: dict[str, str], real_home: Path) -> None:
    """Keep host Rust toolchain usable even when HOME is redirected to a temp dir."""
    rustup_dir = real_home / ".rustup"
    cargo_dir = real_home / ".cargo"
    cargo_bin = cargo_dir / "bin"
    if "RUSTUP_HOME" not in env and rustup_dir.is_dir():
        env["RUSTUP_HOME"] = str(rustup_dir)
    if "CARGO_HOME" not in env and cargo_dir.is_dir():
        env["CARGO_HOME"] = str(cargo_dir)
    if cargo_bin.is_dir():
        cur_path = env.get("PATH", "")
        parts = cur_path.split(os.pathsep) if cur_path else []
        if str(cargo_bin) not in parts:
            env["PATH"] = f"{cargo_bin}{os.pathsep}{cur_path}" if cur_path else str(cargo_bin)


def _run_interruptible_turn(
    cmd: list[str],
    wd: Path,
    env: dict[str, str],
    remaining: float,
    interrupt_after_tools: int,
) -> tuple[int, str, str, bool, bool, int]:
    """Run Turn 0 and send SIGTERM once `interrupt_after_tools` tool_end events arrive."""
    proc = subprocess.Popen(
        cmd,
        cwd=wd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    stderr_chunks: list[str] = []

    def _drain_stderr() -> None:
        assert proc.stderr is not None
        for line in proc.stderr:
            stderr_chunks.append(line)

    stderr_thread = threading.Thread(target=_drain_stderr, daemon=True)
    stderr_thread.start()

    timed_out_flag = threading.Event()

    def _on_timeout() -> None:
        timed_out_flag.set()
        try:
            proc.terminate()
        except OSError:
            pass

    timer = threading.Timer(remaining, _on_timeout)
    timer.daemon = True
    timer.start()

    stdout_lines: list[str] = []
    tool_ends = 0
    interrupted = False
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            stdout_lines.append(line)
            s = line.strip()
            if s.startswith("{"):
                try:
                    ev = json.loads(s)
                except json.JSONDecodeError:
                    ev = None
                if isinstance(ev, dict) and ev.get("type") == "tool_end":
                    tool_ends += 1
                    if not interrupted and tool_ends >= interrupt_after_tools:
                        interrupted = True
                        try:
                            proc.terminate()
                        except OSError:
                            pass
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    finally:
        timer.cancel()
        stderr_thread.join(timeout=5)
        if proc.stdout is not None:
            proc.stdout.close()
        if proc.stderr is not None:
            proc.stderr.close()

    return (
        proc.returncode if proc.returncode is not None else -1,
        "".join(stdout_lines),
        "".join(stderr_chunks),
        timed_out_flag.is_set() and not interrupted,
        interrupted,
        tool_ends,
    )


def run_single_trial(
    task: EvalTask,
    ablation: str,
    trial_idx: int,
    binary: Path,
    auth_path: Path,
    provider: str,
    model: str,
    timeout_sec: int,
    max_tool_calls: int,
    *,
    fixed_effort: str | None = None,
    max_requests: int | None = None,
    respect_task_budgets: bool = False,
    context_window: int | None = None,
) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix=f"gap-eval-{task.name}-{ablation}-") as root_str:
        root = Path(root_str)
        fake_home = root / "home"
        fake_home.mkdir()
        wd = root / "repo"
        wd.mkdir()
        trace_path = root / "gap_trace.jsonl"

        task.setup(wd)
        init_git_repo(wd)

        eff_timeout = (task.timeout_sec or timeout_sec) if respect_task_budgets else timeout_sec
        eff_tool_cap = (task.max_tool_calls or max_tool_calls) if respect_task_budgets else max_tool_calls
        eff_max_requests = (
            task.max_requests if (respect_task_budgets and task.max_requests is not None) else max_requests
        )

        inherited = os.environ
        if fixed_effort:
            inherited = {
                k: v
                for k, v in inherited.items()
                if k == "GAP_CACHE_TRACE" or not k.startswith(("GAP_", "PI_GAP_"))
            }
        real_home = Path.home()
        env = {
            **inherited,
            "HOME": str(fake_home),
            "GAP_HOME": str(fake_home),
            "GAP_AUTH_PATH": str(auth_path),
            "PI_GAP_TRACE": str(trace_path),
            "GAP_MAX_TURN_TOOL_CALLS": str(eff_tool_cap),
            "GAP_NOTIFY": "0",
            **task.extra_env,
            **ABLATION_ENVS[ablation],
        }
        _preserve_rust_toolchain_env(env, real_home)

        cfg = fake_home / ".gap-harness"
        if context_window and context_window > 0:
            cfg.mkdir(exist_ok=True)
            (cfg / "default-model.json").write_text(
                json.dumps({"provider": provider, "id": model, "context_window": context_window}),
                encoding="utf-8",
            )
            if provider == "codebuddy":
                (cfg / "codebuddy-models-cache.json").write_text(
                    json.dumps(
                        {
                            "models": [
                                {
                                    "id": model,
                                    "name": model,
                                    "provider": "codebuddy",
                                    "context_window": context_window,
                                    "max_output_tokens": 32000,
                                    "supports_reasoning": True,
                                }
                            ]
                        }
                    ),
                    encoding="utf-8",
                )

        if fixed_effort:
            cfg.mkdir(exist_ok=True)
            (cfg / "model-thinking-levels.json").write_text(json.dumps({f"{provider}/{model}": fixed_effort}))
            env.update(
                GAP_MAX_TURN_REQUESTS=str(eff_max_requests or 24),
                GAP_ADAPTIVE_EFFORT="0",
                GAP_SUBAGENT_EFFORT=fixed_effort,
                GAP_SUBAGENT_MODEL=model,
                PYTHONDONTWRITEBYTECODE="1",
            )
        elif eff_max_requests is not None:
            env["GAP_MAX_TURN_REQUESTS"] = str(eff_max_requests)

        prompts = [task.prompt, *task.turns]
        session_id = (
            f"eval-{task.name}-{trial_idx}"
            if (len(prompts) > 1 or task.interrupt_after_tools > 0)
            else None
        )
        t0 = time.monotonic()
        timed_out = False
        exit_code = 0
        stdout_chunks: list[str] = []
        stderr_chunks: list[str] = []
        interrupt_info: dict[str, Any] | None = None

        turn_plan: list[tuple[str, str | None]] = [("prompt", p) for p in prompts]
        turn_idx = 0
        while turn_idx < len(turn_plan):
            mode, turn_prompt = turn_plan[turn_idx]
            elapsed = time.monotonic() - t0
            remaining = max(1.0, eff_timeout - elapsed)
            cmd = [str(binary), "-P", provider, "-m", model, "--json"]
            if session_id is not None:
                cmd.extend(["--session", session_id])
            if mode == "recover":
                cmd.append("--recover")
            else:
                assert turn_prompt is not None
                cmd.extend(["-p", turn_prompt])

            if turn_idx == 0 and task.interrupt_after_tools > 0:
                code, out_s, err_s, was_timeout, interrupted, tool_ends = _run_interruptible_turn(
                    cmd, wd, env, remaining, task.interrupt_after_tools
                )
                exit_code = code
                stdout_chunks.append(out_s)
                stderr_chunks.append(err_s)
                interrupt_info = {
                    "triggered": interrupted,
                    "turn0_exit_code": code,
                    "tool_ends_before_interrupt": tool_ends,
                }
                if was_timeout:
                    timed_out = True
                    exit_code = -1
                    break
                if interrupted:
                    turn_plan.insert(1, ("recover", None))
                    turn_idx += 1
                    continue
                if exit_code != 0:
                    break
                turn_idx += 1
                continue

            try:
                proc = subprocess.run(
                    cmd,
                    cwd=wd,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=remaining,
                )
                exit_code = proc.returncode
                stdout_chunks.append(proc.stdout)
                stderr_chunks.append(proc.stderr)
            except subprocess.TimeoutExpired as exc:
                timed_out = True
                exit_code = -1
                out_s = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
                err_s = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
                stdout_chunks.append(out_s)
                stderr_chunks.append(err_s)
                break
            if exit_code != 0:
                break
            turn_idx += 1

        wall_sec = round(time.monotonic() - t0, 2)
        stdout = "\n".join(stdout_chunks)
        stderr = "\n".join(stderr_chunks)

        parsed = parse_ndjson_events(stdout)
        milestones_summary: dict[str, Any] | None = None
        if task.verify_milestones is not None:
            try:
                ms_raw = task.verify_milestones(wd)
                milestones_summary = {
                    "passed": sum(1 for _, ok_m, _ in ms_raw if ok_m),
                    "total": len(ms_raw),
                    "items": [
                        {"name": name, "passed": bool(ok_m), "detail": detail}
                        for name, ok_m, detail in ms_raw
                    ],
                }
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                milestones_summary = {
                    "passed": 0,
                    "total": 0,
                    "items": [{"name": "verifier_error", "passed": False, "detail": str(exc)}],
                }

        try:
            artifact_ok, verify_msg = task.verify(wd)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            artifact_ok, verify_msg = False, f"Verifier error: {exc}"
        if fixed_effort:
            sessions = fake_home / ".gap-harness/sessions"
            root_sessions = list(sessions.glob("*/*.jsonl"))
            workers = list(sessions.glob("*/*.subagents/*.jsonl"))
            parsed["worker_sessions"] = len(workers)
            parsed["session_diagnostics"] = analyze_long_horizon_sessions([*root_sessions, *workers])
            parsed["journal_models"] = sorted({
                f"{entry.get('provider')}/{entry.get('model')}"
                for path in [*root_sessions, *workers]
                for line in path.read_text().splitlines() if '"type":"run"' in line
                if (entry := json.loads(line)).get("type") == "run"
            })
            if parsed["journal_models"] != [f"{provider}/{model}"]:
                artifact_ok, verify_msg = False, "Missing or unexpected model in journal"
            if task.tier == "parallel" and not (
                len(workers) == 2 and parsed["tool_calls"].get("subagent") == 1
                and parsed["telemetry"].get("peak_concurrent_streams", 0) >= 2
                and parsed["telemetry"].get("subagent_requests", 0) >= 2
            ):
                artifact_ok, verify_msg = False, "Two concurrent workers not observed"
            if task.min_workers > 0 and not (
                len(workers) >= task.min_workers
                and parsed["tool_calls"].get("subagent", 0) >= 1
                and parsed["telemetry"].get("peak_concurrent_streams", 0) >= min(2, task.min_workers)
                and parsed["telemetry"].get("subagent_requests", 0) >= task.min_workers
            ):
                artifact_ok, verify_msg = False, f"At least {task.min_workers} concurrent workers not observed"
            if task.name == "undo_experiment_cleanup" and not parsed["tool_calls"].get("undo"):
                artifact_ok, verify_msg = False, "Undo not observed"
            for req_tool in task.required_tools:
                if not parsed["tool_calls"].get(req_tool):
                    artifact_ok, verify_msg = False, f"Required tool not observed: {req_tool}"
                    break
            if task.interrupt_after_tools > 0 and not (interrupt_info and interrupt_info.get("triggered")):
                artifact_ok, verify_msg = False, "Mid-flight interrupt + --recover not triggered"

        completed = not timed_out and exit_code == 0 and parsed["done_status"] == "completed"
        passed = completed and artifact_ok
        if not completed:
            verify_msg = f"Run incomplete (exit={exit_code}, timeout={timed_out}, status={parsed['done_status']}). {verify_msg}"
        trace_stats = analyze_trace_file(trace_path) if trace_path.is_file() else {}

        false_completion = (
            (not passed)
            and (not timed_out)
            and exit_code == 0
            and parsed["done_status"] == "completed"
            and (not parsed["admitted_failure"])
        )

        result: dict[str, Any] = {
            "task": task.name,
            "category": task.category,
            "ablation": ablation,
            "trial": trial_idx,
            "provider": provider,
            "model": model,
            "artifact_ok": artifact_ok,
            "passed": passed,
            "verify_msg": verify_msg,
            "false_completion": false_completion,
            "timed_out": timed_out,
            "exit_code": exit_code,
            "wall_sec": wall_sec,
            "stderr_tail": stderr.strip()[-200:],
            "trace": trace_stats,
            **parsed,
        }
        if milestones_summary is not None:
            result["milestones"] = milestones_summary
        if interrupt_info is not None:
            result["interrupt_recovery"] = interrupt_info
        return result


def summarize_results(results: list[dict[str, Any]], provider: str, model: str, ablations: list[str]) -> str:
    by_abl: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in results:
        by_abl[r["ablation"]].append(r)

    lines = [
        f"# gap-harness 第二层真实模型行为评估报告（`{provider}/{model}`）",
        "",
        "## 1. 消融总览（Aggregate）",
        "",
        "| 配置 | 通过率 | 虚报完成率 | 工具报错率 | `edit` 首次成功率 | `pruned` / `history_ref` | 缓存命中率 | 平均输入/输出 Token | 平均耗时 |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for abl in ablations:
        rows = by_abl.get(abl, [])
        if not rows:
            continue
        n = len(rows)
        passes = sum(1 for r in rows if r["passed"])
        false_comp = sum(1 for r in rows if r["false_completion"])
        tot_tc = sum(r["total_tool_calls"] for r in rows)
        tot_te = sum(r["total_tool_errors"] for r in rows)
        edit_trials = [r["edit_first_try_ok"] for r in rows if r["edit_first_try_ok"] is not None]
        edit_ok = sum(1 for x in edit_trials if x)
        tot_pruned = sum(r["max_pruned_count"] for r in rows)
        tot_href = sum(r["tool_calls"].get("history_ref", 0) for r in rows)
        tot_in = sum(r["input_tokens"] for r in rows)
        tot_cached = sum(r["cached_tokens"] for r in rows)
        cache_rate = (tot_cached / tot_in * 100) if tot_in else 0.0
        avg_in = tot_in / n
        avg_out = sum(r["output_tokens"] for r in rows) / n
        avg_sec = sum(r["wall_sec"] for r in rows) / n
        edit_str = f"{edit_ok}/{len(edit_trials)} ({edit_ok / len(edit_trials) * 100:.0f}%)" if edit_trials else "-"
        lines.append(
            f"| `{abl}` | {passes}/{n} ({passes/n*100:.1f}%) | {false_comp}/{n} ({false_comp/n*100:.1f}%) | "
            f"{tot_te}/{tot_tc} ({(tot_te/tot_tc*100 if tot_tc else 0):.1f}%) | {edit_str} | "
            f"{tot_pruned} / {tot_href} | {cache_rate:.1f}% | "
            f"{avg_in:.0f} / {avg_out:.0f} | {avg_sec:.1f}s |"
        )

    lines.extend([
        "",
        "## 2. 分任务明细",
        "",
        "| 任务 | 类别 | 配置 | 结果 | 虚报 | 工具/错 | `pruned`/`href` | 缓存% | 耗时 | 验收说明 |",
        "|---|---|---|---|---|---:|---:|---:|---:|---|",
    ])
    for r in sorted(results, key=lambda x: (x["category"], x["task"], x["ablation"], x["trial"])):
        status = "PASS" if r["passed"] else ("TIMEOUT" if r["timed_out"] else "FAIL")
        fc = "YES" if r["false_completion"] else "-"
        href = r["tool_calls"].get("history_ref", 0)
        cache_pct = f"{r['cache_hit_rate']*100:.0f}%"
        msg = r["verify_msg"].replace("|", "/").replace("\n", " ")[:90]
        lines.append(
            f"| `{r['task']}` | {r['category']} | `{r['ablation']}` | **{status}** | {fc} | "
            f"{r['total_tool_calls']}/{r['total_tool_errors']} | {r['max_pruned_count']}/{href} | {cache_pct} | {r['wall_sec']:.1f}s | {msg} |"
        )

    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run Layer 2 real-model behavioral evals for gap-harness.")
    parser.add_argument("--binary", type=Path, default=DEFAULT_BINARY)
    parser.add_argument("--auth", type=Path, default=DEFAULT_AUTH)
    parser.add_argument("-P", "--provider", default="codebuddy")
    parser.add_argument("-m", "--model", default="hy4flash-free")
    parser.add_argument("--ablations", default="full,no_evidence", help="Comma-separated ablation names")
    parser.add_argument("--tier", choices=["all", "standard", "hard"], default="all", help="Task tier to run")
    parser.add_argument("--tasks", default="", help="Optional comma-separated subset of task names")
    parser.add_argument("-k", "--trials", type=int, default=1)
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--timeout", type=int, default=150)
    parser.add_argument("--max-tool-calls", type=int, default=40)
    parser.add_argument("--check-tasks", action="store_true", help="Dry-run verify all tasks fail before model edits")
    parser.add_argument("--out-dir", type=Path, default=REPO_ROOT / "evals" / "results")
    args = parser.parse_args(argv)

    tasks = {"all": ALL_TASKS, "standard": STANDARD_TASKS, "hard": HARD_TASKS}[args.tier]
    if args.tasks:
        wanted = {t.strip() for t in args.tasks.split(",") if t.strip()}
        tasks = [t for t in ALL_TASKS if t.name in wanted]
        missing = wanted - {t.name for t in tasks}
        if missing:
            parser.error(f"Unknown tasks: {sorted(missing)}")

    if args.check_tasks:
        return check_all_tasks(tasks)

    ablations = [a.strip() for a in args.ablations.split(",") if a.strip()]
    for a in ablations:
        if a not in ABLATION_ENVS:
            print(f"Unknown ablation: {a}. Available: {list(ABLATION_ENVS)}", file=sys.stderr)
            return 2

    args.binary = args.binary.resolve()
    if not args.binary.is_file():
        print(f"Binary not found: {args.binary}", file=sys.stderr)
        return 2
    if args.provider == "custom":
        config = Path(os.getenv("GAP_PROVIDERS_PATH", Path.home() / ".gap-harness/providers.json")).resolve()
        if not config.is_file():
            parser.error(f"Custom provider config not found at {config}")
        os.environ["GAP_PROVIDERS_PATH"] = str(config)
    elif not args.auth.is_file():
        print(f"Auth file not found: {args.auth}", file=sys.stderr)
        return 2

    jobs = [
        (task, abl, trial)
        for abl in ablations
        for task in tasks
        for trial in range(1, args.trials + 1)
    ]
    print(f"Running {len(jobs)} eval trials on {args.provider}/{args.model} (workers={args.workers})...", flush=True)

    results: list[dict[str, Any]] = []
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        futs = {
            pool.submit(
                run_single_trial,
                task,
                abl,
                trial,
                args.binary,
                args.auth,
                args.provider,
                args.model,
                args.timeout,
                args.max_tool_calls,
            ): (task.name, abl, trial)
            for task, abl, trial in jobs
        }
        for fut in as_completed(futs):
            res = fut.result()
            results.append(res)
            tag = "PASS" if res["passed"] else ("TIMEOUT" if res["timed_out"] else "FAIL")
            fc = " [FALSE_COMPLETION]" if res["false_completion"] else ""
            print(
                f"[{len(results):02d}/{len(jobs):02d}] {tag:7s} {res['task']} ({res['ablation']} #{res['trial']}) "
                f"tools={res['total_tool_calls']}/{res['total_tool_errors']} "
                f"time={res['wall_sec']:.1f}s{fc}",
                flush=True,
            )

    args.out_dir.mkdir(parents=True, exist_ok=True)
    safe_model = re.sub(r"[^a-zA-Z0-9._-]+", "_", f"{args.provider}_{args.model}_{args.tier}")
    json_path = args.out_dir / f"layer2_bench_{safe_model}.json"
    md_path = args.out_dir / f"layer2_bench_{safe_model}.md"

    md = summarize_results(results, args.provider, args.model, ablations)
    json_path.write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
    md_path.write_text(md, encoding="utf-8")
    print("\n" + md, end="", flush=True)
    print(f"Saved: {md_path} and {json_path}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
