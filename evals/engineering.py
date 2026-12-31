"""Pinned engineering suite. No model calls without --run. See evals/PLAN.md."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import sys

from evals.bench import DEFAULT_AUTH, REPO_ROOT, check_all_tasks, run_single_trial
from evals.tasks import ALL_TASKS
from evals.tasks.parallel import TASKS as PARALLEL
from evals.tasks.project import BASELINE as BASE, TASKS as PROJECT

MODEL = "gpt-6.2-sol"
FIXTURES = (
    "epistemic_stale_edit",
    "epistemic_pipe_masking",
    "edit_crlf_tabs_duplicates",
    "edit_bom_multifile_migration",
    "undo_experiment_cleanup",
    "context_needle_after_noise",
    "hard_compaction_survival",
)
BY_NAME = {t.name: t for t in ALL_TASKS}
SUITE = [BY_NAME[n] for n in FIXTURES] + PROJECT + PARALLEL
METRICS = ("requests", "wall_sec", "input_tokens", "output_tokens", "cached_tokens")


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def suite_hash():
    root = Path(__file__).resolve().parent
    files = [
        root / "bench.py",
        root / "engineering.py",
        *sorted((root / "tasks").glob("*.py")),
    ]
    return hashlib.sha256("".join(map(digest, files)).encode()).hexdigest()


def schedule(tasks, versions, trials):
    for trial in range(1, trials + 1):
        for index, task in enumerate(tasks):
            order = versions if (index + trial) % 2 else versions[::-1]
            for version in order:
                yield task, version, trial


def eligible(row):
    return row["passed"] and row["requests"] is not None


def report(rows, versions):
    groups = {
        v: {(r["task"], r["trial"]): r for r in rows if r["version"] == v}
        for v in versions
    }
    common = set.intersection(
        *(
            {key for key, row in group.items() if eligible(row)}
            for group in groups.values()
        )
    )
    lines = [
        f"# codex/{MODEL} · high · {BASE[:7]} fixtures",
        "",
        f"Cost totals on {len(common)} matched successful trials with telemetry only. Quality includes failures.",
        "",
        "|Build|Pass|Timeout|Requests|Seconds|Input|Output|Cached|",
        "|---|---|---|---|---|---|---|---|",
    ]
    for version, group in groups.items():
        sums = [sum(group[k][metric] for k in common) for metric in METRICS]
        passed = sum(r["passed"] for r in group.values())
        timeouts = sum(r["timed_out"] for r in group.values())
        values = [str(round(n, 2)) if common else "-" for n in sums]
        lines.append(
            f"|{version}|{passed}/{len(group)}|{timeouts}|" + "|".join(values) + "|"
        )
    lines += [
        "",
        "|Task|Trial|Build|Grade|Requests|Seconds|Root/Worker/Compact|Tools|Errors|",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for r in rows:
        t = r["telemetry"]
        counts = f"{t.get('parent_requests', '-')}/{t.get('subagent_requests', '-')}/{r['compactions']}"
        grade = "PASS" if r["passed"] else ("TIMEOUT" if r["timed_out"] else "FAIL")
        lines.append(
            f"|{r['task']}|{r['trial']}|{r['version']}|{grade}|{r['requests'] or '-'}|"
            f"{r['wall_sec']}|{counts}|{r['total_tool_calls']}|{r['total_tool_errors']}|"
        )
    return "\n".join(lines) + "\n"


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    mode = p.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--run", action="store_true")
    p.add_argument(
        "--baseline", type=Path, default=REPO_ROOT / "evals/results/7bc5631/gap-harness"
    )
    p.add_argument("--candidate", type=Path)
    p.add_argument("--out", type=Path)
    p.add_argument("--auth", type=Path, default=DEFAULT_AUTH)
    p.add_argument("--tasks", nargs="+", choices=[t.name for t in SUITE])
    p.add_argument("-k", type=int, default=1)
    args = p.parse_args(argv)
    tasks = [t for t in SUITE if not args.tasks or t.name in args.tasks]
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
        baseline_source=BASE,
        binaries=hashes,
        suite=suite_hash(),
        provider="codex",
        model=MODEL,
        effort="high",
        trials=args.k,
        tasks=[t.name for t in tasks],
        timeout=240,
        tool_cap=40,
    )
    (args.out / "config.json").write_text(json.dumps(config, indent=2))
    rows = []
    with (args.out / "runs.jsonl").open("x") as log:
        for task, version, trial in schedule(tasks, list(bins), args.k):
            if digest(bins[version]) != hashes[version]:
                raise RuntimeError(f"{version} binary changed mid-run")
            row = run_single_trial(
                task,
                "full",
                trial,
                bins[version],
                args.auth.resolve(),
                "codex",
                MODEL,
                config["timeout"],
                config["tool_cap"],
                fixed_effort="high",
            )
            row["version"] = version
            rows.append(row)
            print(json.dumps(row, ensure_ascii=False), file=log, flush=True)
            print(
                version,
                task.name,
                row["passed"],
                row["requests"],
                row["wall_sec"],
                flush=True,
            )
            (args.out / "report.md").write_text(report(rows, list(bins)))
    return 0 if all(map(eligible, rows)) else 1


if __name__ == "__main__":
    sys.exit(main())
