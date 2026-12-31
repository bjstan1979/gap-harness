#!/usr/bin/env python3
"""Offline summary of GAP_CACHE_TRACE=1 JSONL. No tokenization or provider calls."""
import argparse
import json
from collections import Counter
from pathlib import Path


def percent(n, d):
    return round(100 * n / d, 2) if d else None


def summarize(rows):
    # Attribute actual uncached volume to disjoint request groups, never to a
    # supposed cause. Local changes and a provider miss may be unrelated.
    changes = Counter()
    uncached = Counter()
    measured = cached = missing = stable = comparable = covered = eligible = 0
    stable_zero = 0
    for r in rows:
        flags = r["changes"]
        group = "+".join(flags) or "stable"
        changes[group] += 1
        if r["previous_input"] is not None and r["success"] and "no_body" not in flags:
            comparable += 1
            stable += not flags
        if r["cached"] is None or not 0 <= r["cached"] <= r["input"]:
            missing += 1
            continue
        measured += r["input"]
        cached += r["cached"]
        uncached[group] += r["input"] - r["cached"]
        if not flags and r["success"] and r["previous_input"]:
            stable_zero += r["cached"] == 0
            eligible += r["previous_input"]
            covered += min(r["cached"], r["previous_input"])
    return {
        "requests": len(rows),
        "failed": sum(not r["success"] for r in rows),
        "retries": sum(r["retries"] for r in rows),
        "input_tokens": sum(r["input"] for r in rows),
        "output_tokens": sum(r["output"] for r in rows),
        "missing_or_invalid_cache_usage": missing,
        "measured_input_tokens": measured,
        "cached_tokens": cached if measured else None,
        "uncached_tokens": measured - cached if measured else None,
        "hit_pct": percent(cached, measured),
        "comparable_requests": comparable,
        "stable_requests": stable,
        "stable_request_pct": percent(stable, comparable),
        "stable_zero_hit_requests": stable_zero,
        "stable_previous_input_gap_tokens": eligible - covered if eligible else None,
        "stable_previous_input_coverage_pct": percent(covered, eligible),
        "requests_by_change": dict(changes),
        "uncached_by_change": dict(uncached),
    }


def report(lines):
    rows = []
    incomplete = False
    for line in lines:
        event = json.loads(line)
        if event.get("type") not in ("run", "done"):
            continue
        t = event.get("telemetry") or {}
        trace = t.get("cache_trace", [])
        incomplete |= bool(event.get("supervisor", {}).get("metricsIncomplete"))
        incomplete |= sum("summary" not in r["changes"] for r in trace) != t.get("total_requests", 0)
        rows.extend(trace)
    if not rows:
        raise ValueError("No cache trace. Run with GAP_CACHE_TRACE=1 and use a completed JSONL file.")
    groups = {"main": [], "subagents": [], "compaction": []}
    for r in rows:
        key = "compaction" if "summary" in r["changes"] else "main" if r["actor"] == "root" else "subagents"
        groups[key].append(r)
    return {"incomplete": incomplete, "all": summarize(rows),
            **{k: summarize(v) for k, v in groups.items() if v}}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jsonl", type=Path)
    args = parser.parse_args()
    try:
        with args.jsonl.open(encoding="utf-8") as source:
            print(json.dumps(report(source), indent=2))
    except (OSError, ValueError) as exc:
        parser.error(str(exc))
