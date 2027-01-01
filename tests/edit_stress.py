"""Opt-in live edit stress test. Run with --live after cargo build --release.
Each provider runs sequential cases in disposable workspaces. Uses existing auth.
"""

import argparse
import json
import os
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from itertools import pairwise
from pathlib import Path

MODELS = {
    "codebuddy": "deepseek-v4.1-flash",
    "codex": "gpt-6.2-sol",
    "custom": "sudocode/gpt-6.2-sol",
}
MIX = "\ufeff[甲]\r\n\tmode = off\n[乙]\r\n\tmode = off\r\n[丙]\n\tmode = off"
BLOCKS = "".join(f"#[test]\nfn case_{i}() {{}}\n" for i in range(300))
CASES = {
    "hint": (
        {"cases.rs": BLOCKS},
        {"cases.rs": BLOCKS.replace("case_287", "fixed_287")},
        r'First submit oldText="#[test]\nfn case_287() { }" nearLine=575 '
        r'newText="#[test]\nfn fixed_287() {}". This deliberately misses. '
        'Recover via retry and fixes to rename only case_287.',
    ),
    "columns": (
        {"pairs": "left=off right=off\n"},
        {"pairs": "left=off right=on\n"},
        'First submit oldText="off" newText="on" (deliberately ambiguous). '
        'Recover via retry and fixes to change only right.',
    ),
    "indent_eol": (
        {"block": "  a\r\n  b\r\nend"},
        {"block": "  x\r\n  y\r\nend"},
        r'First try oldText="a\nb\n" newText="x\ny\n". Preserve indentation, CRLF and EOF. '
        'If needed, recover via retry and fixes.',
    ),
    "mixed": (
        {"配置 1.ini": MIX, "pkg.txt": "old\nkeep\n"},
        {
            "配置 1.ini": MIX.replace("[乙]\r\n\tmode = off", "[乙]\r\n\tmode = on"),
            "pkg.txt": "new\nkeep\n",
            "新增/空.txt": "",
            "新增/说明.txt": "OK🙂\n",
        },
        (
            "Using ONE edit(files=...) batch, change only 乙's mode from off to on in 配置 1.ini. "
            "Preserve tabs, BOM, mixed line endings and missing final newline. Change old to new in pkg.txt. "
            "Separately use write to create 新增/空.txt empty and 新增/说明.txt containing OK🙂 and one LF."
        ),
    ),
    "draft": (
        {"a.txt": "one\ntwo\nthree\n", "b.txt": "x\ny\n"},
        {"a.txt": "zero\none\nTWO\nthree\nend\n", "b.txt": "x\n", "c.txt": "C\n"},
        (
            "First preview ONE batch with dryRun=true. In a.txt prepend zero, uppercase two, "
            "append end on separate lines. Delete the y line in b.txt. "
            "Then apply using ONLY the returned retry ID and dryRun=false. Finally use write to create c.txt containing C and LF. All final lines end with LF."
        ),
    ),
    "fragments": (
        {"s.txt": "😀foo:foo:foo\nfoo\nfoo=foo\nfooter\n", "z.txt": "A\nB\nC"},
        {"s.txt": "😀Z:Z:Z\nZ\nZ=Z\nZter\n", "z.txt": "A\nC"},
        (
            "In s.txt replace every literal substring foo by Z, including within words and the whole line, "
            "using oldText and replaceAll:true. In z.txt delete only line B. Preserve final newline state."
        ),
    ),
    "recover": (
        {"u.txt": "id=101\nid=102\nid=103\n", "v.txt": "before\n"},
        {"u.txt": "id=101\nid=202\nid=103\n", "v.txt": "after\n"},
        (
            "Exercise failed batch recovery. First submit a single edit batch with v.txt before to after and "
            "u.txt oldText='id=999' newText='id=202' (intentionally absent, must fail). "
            "Read v.txt to confirm unchanged. Then retry the draft using fixes to correct oldText to id=102. "
            "Preserve trailing newlines."
        ),
    ),
    "verify": (
        {"p.txt": "header\nbody\n"},
        {"p.txt": "header\nbody\ntail\nDONE\n"},
        (
            "Append line tail to p.txt using afterLine with inline verify='exit 7' (intentionally fails). "
            "Then append line DONE exactly once with a passing inline verify command checking the file. "
            "Do not duplicate tail. Keep trailing LF."
        ),
    ),
    "boundary": (
        {"adj.txt": "first\r\nsecond\nthird\r\n", "join.txt": "a\r\nb\nc\r\n"},
        {"adj.txt": "SECOND\nthird\r\n", "join.txt": "Xb\nc\r\n"},
        (
            r'In a single batch edit adj.txt with two operations: oldText "first\n" to "" and '
            r'oldText "second" to "SECOND". In join.txt replace "a\n" with "X" joining the first two lines. '
            r"Use literal newlines in oldText (JSON escape \n). Preserve all untouched line endings."
        ),
    ),
    "large": (
        {"log.txt": "key=OLD\n" * 4000 + "last=OLD"},
        {"log.txt": "key=NEW\n" * 4000 + "last=NEW"},
        (
            "In log.txt replace every OLD with NEW via replaceAll. Use a small read sample, "
            "preserve missing final newline. Verify count 4001 via inline verify."
        ),
    ),
    "twenty": (
        {"index.txt": "pending\n", **{f"out/{i:02}.txt": "pending\n" for i in range(1, 20)}},
        {
            "index.txt": "ready\n",
            **{f"out/{i:02}.txt": f"{i:02}\n" for i in range(1, 20)},
        },
        (
            "One edit batch of exactly 20 files: change pending to ready in index.txt and patch "
            "out/01.txt through out/19.txt each containing just its two-digit number plus one LF. "
            "Use a single inline verify command to check the numbers in all 19 output files."
        ),
    ),
}
PROMPT = (
    "Use read and edit, plus write only for new files. Read the source files first. No other tools or shell writes. "
    "On errors inspect the diagnostic and recover. Report briefly. "
)


# No mention of history_ref, no restriction on inspection or verification.
OPEN_PROMPT = "Patch with edit and create files with write. Report briefly. "


def cache_breakdown(usage):
    # Usage may be missing on an aborted stream. Never count an absent
    # cachedTokens field as an explicit zero or bridge a missing usage row.
    known = [e for e in usage if e.get("cachedTokensReported") is True]
    pairs = [
        (a, b) for a, b in pairwise(usage) if b.get("cachedTokensReported") is True
    ]
    hit = sum(b["cachedTokens"] for _, b in pairs)
    previous = sum(a["inputTokens"] for a, _ in pairs)
    current = sum(b["inputTokens"] for _, b in pairs)
    return {
        "reported_miss": sum(e["inputTokens"] - e["cachedTokens"] for e in known),
        "followup_requests": len(pairs),
        "followup_inputs": current,
        "followup_cached": hit,
        "previous_inputs": previous,
        "net_growth": current - previous,
        "followup_hit_pct": round(100 * hit / current, 2) if current else None,
        "prior_input_reuse_est_pct": round(100 * hit / previous, 2)
        if previous
        else None,
    }


def compare(base, candidate):
    """Check each task separately without invoking a model."""

    def load(folder):
        return {
            path.parent.name: json.loads(path.read_text())
            for path in folder.glob("*/result.json")
        }

    old, new = load(base), load(candidate)
    if not old or old.keys() != new.keys():
        raise ValueError("Expected identical nonempty provider/case sets")
    passed = True
    for name in sorted(old):
        a, b = old[name], new[name]
        issues = []
        if any(
            a.get(k) != b.get(k) for k in ("provider", "model", "case", "open_tools")
        ):
            issues.append("different configuration")
        if not all(r.get("ok") and r.get("usage_complete") for r in (a, b)):
            issues.append("failed task or incomplete usage")
        for metric in ("requests", "wall_s", "inputs", "outputs"):
            if a.get(metric) is None or b.get(metric) is None:
                issues.append(f"missing {metric}")
            elif b[metric] > a[metric]:
                issues.append(f"{metric} {a[metric]} -> {b[metric]}")
        if issues:
            passed = False
            print("BLOCK", name, *issues)
        else:
            print("PASS", name, "cache %", a.get("hit_pct"), "->", b.get("hit_pct"))
    return passed


def unaccounted_files(wd, initial, actual, arguments, edits):
    """Changed paths without any successful non-preview edit in the journal."""
    changed = {
        name
        for name in initial.keys() | actual.keys()
        if name not in initial or initial[name].encode() != actual.get(name)
    }
    for event in edits:
        if event["isError"] or event["output"].startswith("[edit draft"):
            continue
        arg = arguments.get(event["id"], {})
        seen = set()
        while arg.get("retry") and arg["retry"] not in seen:
            seen.add(arg["retry"])
            arg = arguments.get(arg["retry"], {})
        for file in arg.get("files") or [arg]:
            if file.get("path"):
                changed.discard(os.path.relpath(wd / file["path"], wd))
    return sorted(changed)


def run(args, provider, *, cases=CASES, prompt=None, timeout=100):
    if prompt is None:
        prompt = OPEN_PROMPT if args.open_tools else PROMPT
    tracing = getattr(args, "save_trace", False)
    passed = True
    for case in args.cases:
        initial, expected, task = cases[case]
        with tempfile.TemporaryDirectory() as home:
            root = Path(home)
            wd = root / "work"
            wd.mkdir()
            cfg = root / ".gap-harness"
            cfg.mkdir()
            orig = Path.home() / ".gap-harness"
            if provider == "custom":
                config = json.loads((orig / "providers.json").read_text())
                (cfg / "providers.json").write_text(
                    json.dumps(
                        {"providers": {"sudocode": config["providers"]["sudocode"]}}
                    )
                )
            for name, content in initial.items():
                (wd / name).parent.mkdir(parents=True, exist_ok=True)
                (wd / name).write_bytes(content.encode())
            env = dict(
                os.environ,
                HOME=home,
                GAP_HOME=home,
                GAP_AUTH_PATH=str(orig / "auth.json"),
                GAP_ADAPTIVE_EFFORT="0",
                GAP_NOTIFY="0",
            )
            cmd = [
                str(args.exe.resolve()),
                "-P",
                provider,
                "-m",
                MODELS[provider],
                "--effort",
                "medium",
                "--timeout",
                str(timeout),
                "--json",
                "-p",
                prompt + task,
            ]
            start = time.monotonic()
            try:
                r = subprocess.run(
                    cmd,
                    env=env,
                    cwd=wd,
                    capture_output=True,
                    timeout=timeout + 15,
                    check=False,
                )
                wall_s = time.monotonic() - start
                events = [
                    json.loads(l) for l in r.stdout.splitlines() if l.startswith(b"{")
                ]
            except subprocess.TimeoutExpired as exc:
                wall_s = time.monotonic() - start
                events = [
                    json.loads(l)
                    for l in (exc.stdout or b"").splitlines()
                    if l.startswith(b"{") and l.endswith(b"}")
                ]
                events.append(
                    {
                        "type": "error",
                        "status": "timeout",
                        "message": "process timed out",
                    }
                )
            edits = [
                e for e in events if e["type"] == "tool_end" and e["name"] in ("edit", "write")
            ]
            errors = [e["output"][:180] for e in edits if e["isError"]]
            tools = [e["name"] for e in events if e["type"] == "tool_start"]
            actual = {
                str(p.relative_to(wd)): p.read_bytes()
                for p in wd.rglob("*")
                if p.is_file()
            }
            wrong = (
                expected(wd)
                if callable(expected)
                else sorted(
                    k
                    for k in actual.keys() | expected.keys()
                    if k not in expected or actual.get(k) != expected[k].encode()
                )
            )
            status = events[-1].get("status") if events else "timeout"
            usage = [e for e in events if e["type"] == "usage" and e["inputTokens"]]
            done = (
                events[-1].get("usage")
                if events and events[-1]["type"] == "done"
                else None
            )
            # The CLI total includes compaction. Never infer a pass from a
            # truncated trace or from counting only successful usage rows.
            totals = done or {}
            inputs = totals.get("inputTokens", sum(e["inputTokens"] for e in usage))
            cached = totals.get("cachedTokens", sum(e["cachedTokens"] for e in usage))
            outputs = totals.get("outputTokens", sum(e["outputTokens"] for e in usage))
            complete = bool(done and totals["requests"] == len(usage) and usage)
            arguments = {}
            observed = set()
            shell = []
            for log in cfg.glob("sessions/*/*.jsonl"):
                for line in log.read_text().splitlines():
                    row = json.loads(line)
                    if row.get("type") == "run" and row.get("status") == "running":
                        observed.add((row.get("provider"), row.get("model")))
                    for call in row.get("message", {}).get("tool_calls", []):
                        if call["name"] == "bash" and tracing:
                            shell.append(call["arguments"])
                        if call["name"] in ("edit", "write"):
                            try:
                                arguments[call["id"]] = json.loads(call["arguments"])
                            except json.JSONDecodeError:
                                continue
            exercise = True
            if case in ("mixed", "twenty"):
                exercise = any(
                    len(a.get("files") or []) == len(initial)
                    for a in arguments.values()
                )
            if case in ("large", "twenty"):
                exercise &= any("Verification exit 0" in e["output"] for e in edits)

            if case in ("recover", "draft", "hint", "columns"):
                exercise = (
                    len(edits) >= 2
                    and edits[0]["output"].startswith("[edit draft")
                    and (edits[0]["isError"] == (case != "draft"))
                    and any(
                        a.get("retry") == edits[0]["id"] for a in arguments.values()
                    )
                )
            if case == "verify":
                exercise = any("Verification command failed" in err for err in errors) and any(
                    "Verification exit 0" in e["output"] for e in edits
                )
            ok = (
                status == "completed"
                and not wrong
                and exercise
                and bool(edits)
                and (args.open_tools or set(tools) <= {"edit", "read", "write"})
                and not edits[-1]["isError"]
            )
            if tracing:
                uncovered = unaccounted_files(wd, initial, actual, arguments, edits)
                ok &= not uncovered and observed == {(provider, MODELS[provider])}
            passed &= ok
            result = {
                "provider": provider,
                "model": MODELS[provider],
                "case": case,
                "status": status,
                "ok": ok,
                "wrong": wrong,
                "tools": tools,
                "open_tools": args.open_tools,
                "edit_attempts": len(edits),
                "recalls": tools.count("history_ref"),
                "exercise": exercise,
                "errors": errors,
                "wall_s": wall_s,
                "usage_complete": complete,
                "requests": totals.get("requests", len(usage)),
                "outputs": outputs,
                "inputs": inputs,
                "cached": cached,
                **cache_breakdown(usage),
                "hit_pct": round(100 * cached / inputs, 2)
                if complete
                and inputs
                and all(e.get("cachedTokensReported") for e in usage)
                else None,
                "unreported": sum(not e.get("cachedTokensReported") for e in usage),
                "missing_inputs": sum(
                    e["inputTokens"] for e in usage if not e.get("cachedTokensReported")
                ),
                "network_errors": [
                    e.get("message", "")[:160] for e in events if e["type"] == "error"
                ],
            }
            if tracing:
                result.update(uncovered=uncovered, runtime=sorted(observed))
            print(json.dumps(result, ensure_ascii=False), flush=True)
            folder = args.output / (provider + "-" + case)
            folder.mkdir(parents=True, exist_ok=False)
            (folder / "result.json").write_text(json.dumps(result))
            (folder / "events.json").write_text(
                json.dumps(
                    [
                        e
                        for e in events
                        if e["type"] in ("tool_start", "tool_end", "error", "usage")
                    ]
                )
            )
            if tracing:
                (folder / "trace.json").write_text(
                    json.dumps(
                        {
                            "shell": shell,
                            "runtime": sorted(observed),
                            "prompt": cmd[-1],
                            "edits": arguments,
                        },
                        ensure_ascii=False,
                        indent=2,
                    )
                )
            if wrong or callable(expected):
                (folder / "actual.json").write_text(
                    json.dumps({k: v.hex() for k, v in actual.items()})
                )
    return passed


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--live", action="store_true")
    mode.add_argument("--compare", nargs=2, type=Path, metavar=("BASE", "CANDIDATE"))
    parser.add_argument(
        "--open-tools",
        action="store_true",
        help="Allow unrestricted inspection and measure spontaneous recall",
    )
    parser.add_argument("--output", type=Path)
    parser.add_argument("--exe", type=Path, default=Path("target/release/gap-harness"))
    parser.add_argument(
        "--providers", nargs="+", choices=list(MODELS), default=["codebuddy", "codex"]
    )
    parser.add_argument("--cases", nargs="+", choices=list(CASES), default=list(CASES))
    args = parser.parse_args()
    if args.compare:
        raise SystemExit(0 if compare(*args.compare) else 1)
    if not args.output:
        parser.error("--live requires --output")
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    with ThreadPoolExecutor(3) as pool:
        results = list(pool.map(lambda p: run(args, p), args.providers))
    raise SystemExit(0 if all(results) else 1)
