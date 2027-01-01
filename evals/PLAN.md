# Evaluating Gap Harness

Start with correctness. Compare elapsed time and token usage for the same tasks, model and settings. A shorter failed run is still a failure.

## Offline checks

From the repository root on Linux with Python 3 and Git, run

```sh
python3 -B -m unittest discover -s evals
python3 -B evals/bench.py --check-tasks
cargo build --release --locked
python3 -B tests/smoke.py --measure-edits
```

The task check verifies that initial workspaces fail their graders. The edit probe runs the actual CLI against a local scripted endpoint. It measures process startup, one read, one edit and the final response, including local HTTP overhead. Each case has one warm-up and seven measured runs. Every run checks the exact output bytes.

## Real model trials

These runs consume inference credits and allow shell access. Use an isolated account with Git, Python and the configured model. The temporary HOME and repository isolate session state only. The process inherits environment variables. Keep raw reports private.

```sh
python3 -B evals/bench.py -P custom -m team/example-model \
  --tasks epistemic_stale_edit,epistemic_pipe_masking,edit_bom_multifile_migration,hard_epistemic_hidden_regression,hard_epistemic_stale_multifile,hard_edit_tool_only_stress \
  --workers 2 --timeout 240 --ablations full,no_evidence --out-dir evals/results/comparison
```

Replace the endpoint and model with entries from providers.json. Use distinct output directories when comparing builds. Use `--binary` to select a build, `-k` to repeat trials and `--tier all` without a task filter for the full suite. Record the exact model, task list, build, concurrency and timeout.

The two configurations toggle `PI_GAP_EVIDENCE`. Neither requests an independent review. Compare per-task grades, timeouts, tool errors, retry counts, total tokens and elapsed time. The false-completion flag is a text heuristic. Inspect the final answer and grader output before drawing conclusions. A single run per task cannot establish a speed or accuracy advantage. The offline telemetry analyzer still reads historical review records, and the earlier ablation is preserved in [REVIEW_AB.md](REVIEW_AB.md).

The undo experiment checks the final file and absence of the generated shell artifact. Inspect the event stream to verify the recovery method. Use soak_compaction.py for multi-turn recall and the soak fault scripts for interruption and recovery tests. Each script lists its own options with --help.

## Pinned engineering benchmark (Linux, Python 3.10+)

[Reference measurements for 7bc5631](BASELINE.md) · [Review ablation and compaction stress follow-up](REVIEW_AB.md)

`python3 -B -m evals.engineering --check` runs no model. It checks that all 12 initial workspaces fail grading. CI runs this and unit tests, not paid trials. Offline checks use `evals/fixtures/7bc5631.tar.gz` first and fall back to Git history if the archive is missing. To build the reference binary from source below, fetch the pinned commit if your clone lacks it.

The suite combines four repository tasks at `7bc5631` (timeout and context-budget audits, session matching, tool batching), seven isolated fixtures (pagination, masked test failures, CRLF, BOM migration, undo, noisy logs and compaction pressure), and a two-worker warehouse repair. The audits produce JSON files, not prose; code graders run outside the model conversation. The parallel grade requires two worker journals, one subagent call and observed concurrent model streams in addition to correct merged files. It does not certify every worker instruction. Passing a long-input task does not prove compaction occurred: inspect `compactions` and `max_pruned_count`.

Build the reference once without switching the current checkout. Do not replace a baseline with a later build. The actual binary and suite hashes go in `config.json`; the commit identifies the fixture source and intended reference, not cryptographic proof of how a supplied executable was built.

```sh
set -e
base=7bc5631ae78eadb5f2ad8c039793e38af41bc376
ref=evals/results/7bc5631/gap-harness
if [ ! -e "$ref" ]; then
  tmp=$(mktemp -d)
  git archive "$base" | tar -x -C "$tmp"
  cargo build --release --locked --manifest-path "$tmp/Cargo.toml" --target-dir "$tmp/target"
  install -D "$tmp/target/release/gap-harness" "$ref"
  rm -rf "$tmp"
fi
```

Only `--run` consumes credits. Use a dedicated environment as above. Baseline only: 12 trials. Paired comparison below: 48 trials, alternating which binary goes first by task and reversing order on the next repetition. To limit cost append e.g. `--tasks project-session-match project-context-budget`. Use a fresh `--out` for every run.

```sh
python3 -B -m evals.engineering --run --out evals/results/reference-01
cargo build --release --locked
python3 -B -m evals.engineering --run --candidate target/release/gap-harness -k 2 --out evals/results/paired-01
```

Serial CLI runs use codex/gpt-6.2-sol at high effort, adaptive effort off, 240 seconds per process, 24 root requests and 40 tool calls as harness budget settings. The harness may allow a final answer after the budget. Each run uses a fresh repository and HOME, not a security sandbox. Server-side prompt caches and service latency cannot be controlled. Preserve `config.json`, `runs.jsonl` and `report.md` together. The JSONL is flushed after each trial; partial reports are not complete runs. Do not publish raw logs or model text. A failed grade, timeout or missing request telemetry returns nonzero.

Compare quality first, including all failures. The Markdown totals include only the same successful (task, repetition) pairs with telemetry on both builds. Timing covers CLI startup through exit, excluding setup and external grading. Request/token counts use `done.telemetry` (root and worker model spans) plus root `compaction_usage` events; transport retries are separate, and worker-local compactions are not exposed. Tool counts are CLI events, not worker internals. Cached tokens are part of input, not an additional charge. One run is a diagnostic, not proof of an improvement.

## Tier 2: Long-horizon benchmark (20–50 rounds, compaction & worktree conflicts)

The pinned 12-task engineering suite above is a guardrail against regressions, not a ceiling test. Use `evals/long_horizon.py` for multi-file migrations, multi-document compaction survival, and multi-worker shared-file merge conflicts with 5-milestone grading and process diagnostics (`rereads`, `pre->post` compaction cache hit rate, `solo rounds`, `edit rework`, and `sec/milestone`).

```sh
python3 -B -m evals.long_horizon --check
python3 -B -m evals.long_horizon --run --out evals/results/lh-baseline-01
python3 -B -m evals.long_horizon --run --natural-window --tasks lh_natural_compaction_fix --out evals/results/lh-natural-01
python3 -B -m evals.long_horizon --run --baseline <ref-bin> --candidate target/release/gap-harness -k 2 --out evals/results/lh-paired-01
```
