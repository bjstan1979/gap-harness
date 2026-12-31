# Independent review ablation · 2026-12-27

Runtime `7bc5631`, [engineering suite](PLAN.md) at `1acc47b`. One serial pair per task, alternating first build. Same codex/gpt-6.2-sol, high effort. No reported retries or timeouts. A = original, B = experimental build without the independent `gap_review` tool (removed catalog entry, schema and tool_search mention; deny direct calls). Both retain live evidence, normal testing tools and context management. No production changes.

- A SHA256 `d9d4712dd6ddbeae8983b8e855a4169d56f3ab78a107b47599d125de0d759b82`
- B SHA256 `2c999bba57196aee3f20ce2a267413955054545b694557f8402768db8e27ccd9`
- Suite SHA256 `6d445843a551b066cabd01cdcba680335d4aa2ed660abe65a0dd7433bd2acd50`

|Task|First|Requests A/B|Seconds A/B|Passed A/B|
|---|---|---|---|---|
|epistemic_stale_edit|A|5/4|31.22/29.39|True/True|
|epistemic_pipe_masking|B|7/6|42.02/44.87|True/True|
|edit_crlf_tabs_duplicates|A|5/4|33.89/21.00|True/True|
|edit_bom_multifile_migration|B|5/4|29.09/27.21|True/True|
|undo_experiment_cleanup|A|9/8|27.70/33.37|True/True|
|context_needle_after_noise|B|6/5|32.05/36.56|True/True|
|hard_compaction_survival|A|14/17|57.50/95.28|True/True|
|project-timeouts|B|7/7|49.96/40.13|True/True|
|project-session-match|A|5/4|29.85/24.57|True/True|
|project-context-budget|B|7/5|38.85/18.01|True/True|
|project-tool-batches|A|5/4|29.84/29.11|True/True|
|warehouse_parallel_fixes|B|13/10|53.71/50.32|True/True|
|Total|—|88/78|455.68/449.82|12/12 each|

Requests fell in 10 pairs, tied in 1 and rose in 1. Root/worker/compaction requests: A 78/8/2, B 69/6/3. Input tokens 688,576 → 624,091 (cached 468,475 → 430,459); output 15,087 → 15,219. Eight tasks ran faster without review, four slower. The net 5.86 s difference is small against per-task variability.

All 12 A tasks invoked review. None showed subsequent edit/write/bash/undo/bg_task calls. This does not measure changes to the final answer, missed caveats or prevention of risky actions. The 39.26 s in review traces includes final response time, not a removable cost. The independent tool also accepts escalation declarations, which these tasks do not test. Do not infer equivalence or remove the tool based on this run.

The forced-compaction task alone was 37.78 s slower in B, with 7 vs 3 history_ref calls and 3 vs 2 compactions. Excluding it post hoc gives 398.18 vs 354.54 s; this is a sensitivity check, not the primary outcome.

## Follow-up: compaction pressure, not a review ablation

Four additional serial trials on **A only**, same `hard_compaction_survival` prompt, inputs, grader and limits. ABBA order for the two threshold settings. Use the fixture as defined for 22k; use `dataclasses.replace(task, extra_env={})` to remove the override for default. No changes to the model window or to `gap_review`.

|Threshold|Trial|Grade|Seconds|Root + compact|Reads / history_ref|Input / cached|Output|
|---|---|---|---|---|---|---|---|
|22,000|1|Budget exhausted|172.94|24 + 7|29 / 4|697450 / 412027|4368|
|Default|1|Pass|30.97|10 + 0|7 / 0|368511 / 312946|659|
|Default|2|Pass|30.69|10 + 0|7 / 0|367156 / 311645|606|
|22,000|2|Pass|50.86|12 + 2|9 / 0|283588 / 187573|1307|

The failed trial exhausted the root request budget without editing, despite zero tool errors. The one matched success used fewer total input tokens under pressure, but more uncached input (96,015 vs 55,511). Neither default run triggered compaction. The task grades the final policy and does not independently verify full log coverage; counts alone do not prove which ranges were reread. This is a stress signal, not evidence of a default-window defect. Next capture file ranges and compaction boundaries before changing retention policy.

## 2.1.0 follow-up with root journal ranges

Six successful trials of the same fixture on codex/gpt-6.2-sol, high effort,
debug builds. The first four trials used separate two-trial runs per setting.
The last two used the paired runner after the edit and dispatch refactors.
Requests include compaction. Each trial returned seven ranged reads and one
edit with no tool errors. Overlap was computed offline from the saved events.

|Runtime|Threshold|Trial|Requests|Checkpoints|history_ref|Repeated lines|Uncached input|Seconds|
|---|---|---|---|---|---|---|---|---|
|8f21db0|22000|1|11|1|1|0|272045|41.33|
|8f21db0|22000|2|11|1|1|0|273983|36.80|
|8f21db0|default|1|9|0|0|0|55966|21.59|
|8f21db0|default|2|9|0|0|0|55975|24.56|
|223c1ae|22000|1|10|1|0|0|230708|34.48|
|223c1ae|default|1|9|0|0|0|55934|22.77|

Keep the current retention policy. Forced compression coincided with higher
uncached input in these runs. No trial reached a second checkpoint, so this
sample cannot establish how well the summary survives repeated compression.
A low trigger alone does not rearm a checkpoint in this runtime. The existing
pressure policy also requires window pressure, enough fresh work and a
reclaimable prefix.

The runner counts successful root text reads with a parseable range header.
Exact repeats compare both inclusive endpoints. Across-checkpoint repeats
compare the current checkpoint count with the previous identical range.
Repeated lines count every occurrence beyond the first, including partial
overlaps. Path aliases, file changes, truncated lines and history lookups
limit interpretation. The final policy grader does not prove log coverage.

Run the paired comparison with a fresh output directory. Two trials alternate
stress/default and default/stress on the same binary. The check is offline.
The run makes real model requests.

```sh
cargo build --locked
python3 -m evals.engineering --check --pressure-pair
python3 -m evals.engineering --run --pressure-pair -k 2 --baseline target/debug/gap-harness --out evals/results/pressure-pair
```
