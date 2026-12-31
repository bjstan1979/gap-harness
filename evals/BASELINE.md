# codex/gpt-6.2-sol · high · 7bc5631 fixtures

Cost totals on 12 matched successful trials with telemetry only. Quality includes failures.

|Build|Pass|Timeout|Requests|Seconds|Input|Output|Cached|
|---|---|---|---|---|---|---|---|
|baseline|12/12|0|86|439.14|637996|14671|461331|

|Task|Trial|Build|Grade|Requests|Seconds|Root/Worker/Compact|Tools|Errors|
|---|---|---|---|---|---|---|---|---|
|epistemic_stale_edit|1|baseline|PASS|5|32.96|5/0/0|8|0|
|epistemic_pipe_masking|1|baseline|PASS|5|36.17|5/0/0|10|0|
|edit_crlf_tabs_duplicates|1|baseline|PASS|5|22.93|5/0/0|5|0|
|edit_bom_multifile_migration|1|baseline|PASS|6|36.48|6/0/0|12|1|
|undo_experiment_cleanup|1|baseline|PASS|9|27.24|9/0/0|12|1|
|context_needle_after_noise|1|baseline|PASS|6|34.35|6/0/0|11|0|
|hard_compaction_survival|1|baseline|PASS|13|57.3|11/0/2|11|0|
|project-timeouts|1|baseline|PASS|8|53.61|8/0/0|21|0|
|project-session-match|1|baseline|PASS|5|28.59|5/0/0|7|0|
|project-context-budget|1|baseline|PASS|7|26.99|7/0/0|9|0|
|project-tool-batches|1|baseline|PASS|5|31.1|5/0/0|7|0|
|warehouse_parallel_fixes|1|baseline|PASS|12|51.42|5/7/0|9|0|

## Reference run · 2026-12-27

- Linux x86_64 release `7bc5631ae78eadb5f2ad8c039793e38af41bc376`, binary SHA256 `d9d4712dd6ddbeae8983b8e855a4169d56f3ab78a107b47599d125de0d759b82`.
- Suite SHA256 `6d445843a551b066cabd01cdcba680335d4aa2ed660abe65a0dd7433bd2acd50`. [Protocol and reproduction](PLAN.md#pinned-engineering-benchmark-linux-python-310).
- One serial pass. 77 parent requests, 7 worker requests, 2 compaction requests. No reported retries. Two worker journals and a peak of two concurrent streams on the warehouse task.
- 38 of 65 parent tool rounds were single-call rounds. Some tasks require sequential operations, so this is not a count of wasted requests. The compaction case explicitly sets a 22,000-token threshold. No trial reported pruning; these results cannot assess the value of the pruner.
- Compare a fresh paired run, not absolute times against this sample. Raw outputs and credentials are not part of this report.
