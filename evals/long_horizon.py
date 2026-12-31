"""Tier 2 Long-Horizon evaluation suite. No model calls without --run.

Targets 20-50 round cross-file refactoring, real compaction survival, and
multi-worker shared-file merge conflict resolution.
"""
from __future__ import annotations

import argparse
from dataclasses import replace
import hashlib
import json
from pathlib import Path
import sys
from typing import Any

from evals.bench import DEFAULT_AUTH, DEFAULT_BINARY, check_all_tasks, run_single_trial
from evals.engineering import digest, eligible, schedule
from evals.tasks.long_horizon import LONG_HORIZON_TASKS

MODEL = "gpt-6.2-sol"
PROVIDER = "codex"
EFFORT = "high"
DEFAULT_TIMEOUT = 600
DEFAULT_MAX_REQUESTS = 55
DEFAULT_TOOL_CAP = 120
METRICS = ("requests", "wall_sec", "input_tokens", "output_tokens", "cached_tokens")


def suite_hash() -> str:
    root = Path(__file__).resolve().parent
    files = [
        root / "bench.py",
        root / "telemetry.py",
        root / "long_horizon.py",
        root / "tasks" / "__init__.py",
        root / "tasks" / "long_horizon.py",
        root / "tasks" / "long_horizon_ext.py",
        root / "tasks" / "long_horizon_blindspots.py",
    ]
    return hashlib.sha256("".join(map(digest, files)).encode()).hexdigest()


def apply_window_mode(task, natural_window: bool):
    if not natural_window or "GAP_AUTO_COMPACT_TOKENS" not in task.extra_env:
        return task
    env = task.extra_env.copy()
    env.pop("GAP_AUTO_COMPACT_TOKENS", None)
    return replace(task, extra_env=env)


def _fmt_pct(val: float) -> str:
    return f"{val * 100:.1f}%"


def report(rows: list[dict[str, Any]], versions: list[str], *, provider: str = PROVIDER, model: str = MODEL, effort: str = EFFORT) -> str:
    groups = {
        v: {(r["task"], r["trial"]): r for r in rows if r["version"] == v}
        for v in versions
    }
    common = set.intersection(
        *(
            {key for key, row in group.items() if eligible(row)}
            for group in groups.values()
        )
    ) if groups else set()

    lines = [
        f"# Long-Horizon Eval · {provider}/{model} · {effort}",
        "",
        f"Cost totals on {len(common)} matched successful trials with telemetry only. Quality and milestones include all trials.",
        "",
        "|Build|Pass|Milestones|Timeout|Requests|Seconds|Input|Cached|Uncached|Output|",
        "|---|---|---|---|---|---|---|---|---|---|",
    ]
    for version, group in groups.items():
        all_rows = list(group.values())
        passed = sum(1 for r in all_rows if r["passed"])
        timeouts = sum(1 for r in all_rows if r["timed_out"])
        ms_passed = sum((r.get("milestones") or {}).get("passed", 0) for r in all_rows)
        ms_total = sum((r.get("milestones") or {}).get("total", 0) for r in all_rows)
        ms_str = f"{ms_passed}/{ms_total}" if ms_total else "-"
        if common:
            req = sum(group[k]["requests"] for k in common)
            sec = round(sum(group[k]["wall_sec"] for k in common), 2)
            inp = sum(group[k]["input_tokens"] for k in common)
            cac = sum(group[k]["cached_tokens"] for k in common)
            unc = inp - cac
            out = sum(group[k]["output_tokens"] for k in common)
            vals = [str(req), str(sec), str(inp), str(cac), str(unc), str(out)]
        else:
            vals = ["-"] * 6
        lines.append(
            f"|{version}|{passed}/{len(all_rows)}|{ms_str}|{timeouts}|" + "|".join(vals) + "|"
        )

    lines += [
        "",
        "## Per-Task & Milestones",
        "",
        "|Task|Trial|Build|Grade|Milestones|Requests|Seconds|Root/Worker/Compact|Tools/Err|Failed Milestones|",
        "|---|---|---|---|---|---|---|---|---|---|",
    ]
    for r in rows:
        t = r.get("telemetry") or {}
        counts = f"{t.get('parent_requests', '-')}/{t.get('subagent_requests', '-')}/{r.get('compactions', 0)}"
        grade = "PASS" if r["passed"] else ("TIMEOUT" if r["timed_out"] else "FAIL")
        ms = r.get("milestones") or {}
        ms_str = f"{ms.get('passed', 0)}/{ms.get('total', 0)}" if ms.get("total") else "-"
        failed_names = [item["name"] for item in ms.get("items", []) if not item.get("passed")]
        failed_str = ", ".join(failed_names) if failed_names else "-"
        lines.append(
            f"|{r['task']}|{r['trial']}|{r['version']}|{grade}|{ms_str}|{r.get('requests') or '-'}|"
            f"{r['wall_sec']}|{counts}|{r['total_tool_calls']}/{r['total_tool_errors']}|{failed_str}|"
        )

    lines += [
        "",
        "## Long-Horizon Diagnostics",
        "",
        "|Task|Trial|Build|Rereads (x-ckpt)|Cache (pre->post)|Solo rounds|Edit rework (err)|Workers (peak)|Sec/Milestone|",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for r in rows:
        p = r.get("pressure") or {}
        reread_str = (
            f"{p.get('repeated_ranges', 0)} ({p.get('repeats_across_checkpoints', 0)})"
            if p
            else "-"
        )
        cc = r.get("compaction_cache") or {}
        if cc.get("post_input"):
            cache_str = f"{_fmt_pct(cc.get('pre_hit_rate', 0.0))} -> {_fmt_pct(cc.get('post_hit_rate', 0.0))}"
        elif cc.get("pre_input"):
            cache_str = f"{_fmt_pct(cc.get('pre_hit_rate', 0.0))} (no compact)"
        else:
            cache_str = _fmt_pct(r.get("cache_hit_rate", 0.0))
        diag = r.get("session_diagnostics") or {}
        tb = diag.get("tool_batches") or {}
        solo_str = f"{tb.get('solo', 0)}/{tb.get('rounds', 0)} ({_fmt_pct(tb.get('solo_ratio', 0.0))})" if tb.get("rounds") else "-"
        er = diag.get("edit_rework") or {}
        edit_denom = er.get("total_file_edits") or er.get("total_edits", 0)
        edit_str = f"{er.get('rework_edits', 0)}/{edit_denom} ({er.get('edit_errors', 0)})" if edit_denom else "-"
        t = r.get("telemetry") or {}
        w_str = f"{r.get('worker_sessions', 0)} ({t.get('peak_concurrent_streams', '-')})" if r.get("worker_sessions") is not None else "-"
        ms_ok = (r.get("milestones") or {}).get("passed", 0)
        eff_str = f"{r['wall_sec'] / ms_ok:.1f}s" if ms_ok else "-"
        lines.append(
            f"|{r['task']}|{r['trial']}|{r['version']}|{reread_str}|{cache_str}|{solo_str}|{edit_str}|{w_str}|{eff_str}|"
        )

    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    mode = p.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true", help="Offline check: verify initial workspaces fail all tasks and milestones")
    mode.add_argument("--run", action="store_true", help="Run live model trials (consumes API credits)")
    p.add_argument("--baseline", type=Path, default=DEFAULT_BINARY)
    p.add_argument("--candidate", type=Path)
    p.add_argument("--out", type=Path)
    p.add_argument("--auth", type=Path, default=DEFAULT_AUTH)
    p.add_argument("-P", "--provider", default=PROVIDER)
    p.add_argument("-m", "--model", default=MODEL)
    p.add_argument("--effort", default=EFFORT)
    p.add_argument("--tasks", nargs="+", choices=[t.name for t in LONG_HORIZON_TASKS])
    p.add_argument("-k", type=int, default=1)
    p.add_argument("--natural-window", action="store_true", help="Remove GAP_AUTO_COMPACT_TOKENS stress overrides")
    p.add_argument("--context-window", type=int, default=None, help="Override model context window in isolated eval home (e.g. 200000)")
    args = p.parse_args(argv)

    tasks = [
        apply_window_mode(t, args.natural_window)
        for t in LONG_HORIZON_TASKS
        if not args.tasks or t.name in args.tasks
    ]
    if args.check:
        return check_all_tasks(tasks)
    if not args.out or args.out.exists() or args.k < 1:
        p.error("provide an unused --out directory and positive -k")

    bins = {"baseline": args.baseline.resolve()}
    if args.candidate:
        bins["candidate"] = args.candidate.resolve()
    for path in [args.auth, *bins.values()]:
        if not path.is_file():
            p.error(f"file not found: {path}")

    if check_all_tasks(tasks):
        return 1

    args.out.mkdir(parents=True)
    hashes = {v: digest(path) for v, path in bins.items()}
    config = dict(
        suite="long_horizon_v1",
        suite_hash=suite_hash(),
        binaries=hashes,
        provider=args.provider,
        model=args.model,
        effort=args.effort,
        trials=args.k,
        natural_window=args.natural_window,
        context_window=args.context_window,
        tasks=[t.name for t in tasks],
        default_timeout=DEFAULT_TIMEOUT,
        default_max_requests=DEFAULT_MAX_REQUESTS,
        default_tool_cap=DEFAULT_TOOL_CAP,
    )
    (args.out / "config.json").write_text(json.dumps(config, indent=2), encoding="utf-8")

    rows: list[dict[str, Any]] = []
    with (args.out / "runs.jsonl").open("x", encoding="utf-8") as log:
        for task, version, trial in schedule(tasks, list(bins), args.k):
            if digest(bins[version]) != hashes[version]:
                raise RuntimeError(f"{version} binary changed mid-run")
            row = run_single_trial(
                task,
                "full",
                trial,
                bins[version],
                args.auth.resolve(),
                args.provider,
                args.model,
                DEFAULT_TIMEOUT,
                DEFAULT_TOOL_CAP,
                fixed_effort=args.effort,
                max_requests=DEFAULT_MAX_REQUESTS,
                respect_task_budgets=True,
                context_window=args.context_window,
            )
            row["version"] = version
            rows.append(row)
            print(json.dumps(row, ensure_ascii=False), file=log, flush=True)
            ms = row.get("milestones") or {}
            ms_str = f"{ms.get('passed', 0)}/{ms.get('total', 0)}" if ms.get("total") else "-"
            print(
                version,
                task.name,
                row["passed"],
                f"ms={ms_str}",
                f"req={row.get('requests')}",
                f"{row['wall_sec']}s",
                flush=True,
            )
            (args.out / "report.md").write_text(
                report(rows, list(bins), provider=args.provider, model=args.model, effort=args.effort),
                encoding="utf-8",
            )
    return 0 if all(map(eligible, rows)) else 1


if __name__ == "__main__":
    sys.exit(main())
