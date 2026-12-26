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

The two configurations toggle PI_GAP_EVIDENCE. Both retain the core prompt and review tool. Compare per-task grades, timeouts, tool errors, retry counts, total tokens and elapsed time. The false-completion flag is a text heuristic. Inspect the final answer and grader output before drawing conclusions. A single run per task cannot establish a speed or accuracy advantage.

The undo experiment checks the final file and absence of the generated shell artifact. Inspect the event stream to verify the recovery method. Use soak_compaction.py for multi-turn recall and the soak fault scripts for interruption and recovery tests. Each script lists its own options with --help.
