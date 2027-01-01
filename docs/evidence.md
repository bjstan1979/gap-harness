# Verification evidence

[中文](evidence.zh-CN.md)

## Guiding principle

**Evidence should be invisible to the model during ordinary work.** Keep tracking observations internally. When a tool reply already explains what happened, including a clear failure, let it stand on its own.

Before adding a notice, identify what the model would otherwise miss, how Gap knows it, and which decision it could change. Prefer attaching that fact to the originating tool reply. For delayed notices, check applicability again before delivery and suppress anything superseded by newer observations.

When reviewing a new notification, test both the blind spot it addresses and the ordinary path that must stay quiet.

## Recorded facts

Gap tracks three separate facts for a command. The shell reports an exit code, signal or interruption. Gap may infer a check outcome from that result, pipeline stages and runner output. A workspace observation determines whether that outcome still applies to the scanned files.

A test can pass at the time it runs and become stale later. A successful tool invocation can also return a nonzero process exit code. Preserve both facts when interpreting the latest evidence.

## What reaches the model

The tool reply is the primary record. Gap adds a live notice only when it can supply an observation missing from that reply. Tracking an outcome does not itself trigger a message or another model call.

| Observation | Where it appears |
| --- | --- |
| A check passed, failed, timed out, was interrupted or skipped all tests | The tool reply carries the process status and available output. |
| A recognized check exits zero but its output suggests failures and its verdict does not already report failure | A conflict note accompanies the original process status. |
| A successful direct edit changes a checked file | The edit reply describes the change. The tracker silently downgrades the earlier result. |
| A scan, undo or worker merge invalidates a current pass | A live notice identifies the affected check and the observed reason. |
| Files change during a foreground check, or a pass lacks a reliable baseline | A live notice reports uncertain applicability without prescribing a fix. |
| A command sequence repeats for three identical cycles, or a workspace boundary event occurs | A bounded notice reports the observation. |
| A worker finishes an authorized check | The parent receives the result in the collection response or wakeup. |
| Automatic compaction may have removed check history | A refreshed delivery snapshot can restore context. |

Pending notices refer to check records by sequence. Rendering selects records still present after the tool batch and refresh. An exact rerun replaces its prior record. A different command or working directory cannot generally establish equivalent coverage. Background results use their job IDs and remain historical, so collecting an older job cannot replace a foreground result for the same command. The runtime acknowledges the prepared frame after persisting the reply.

Headless time limits use a separate `[budget]` line. Gap reports the initial limit, changes of whole-minute bucket and changes of remaining seconds in the last 30 seconds. Clock updates alone do not repeat evidence. The cancellation deadline is independent of these notices.

Bounded tool-call budgets (used by in-process subagents and `GAP_MAX_TURN_TOOL_CALLS`) also use `[budget]` lines in `<channels>`. Gap announces the initial cap (noting that each batched call counts), reports 50% and 25% crossings, and updates on every remaining-call decrease once the low-budget threshold is reached so the agent can prioritize critical work and wrap up before hitting the limit.

## Edit replies and file views

The model can continue editing a file it just created or fully read and successfully edited. An external change, a formatter run by verification, or loss of the current view can require a fresh read for line edits. Unique `oldText` can locate text without an initial read. The editor still checks for stale views.

For a successful edit, the model request can replace numbered additions that exactly repeat a submitted block of `newText` with a count. Hunk coordinates, deletions, unchanged neighbors and verification output remain visible. The tool result includes a `history_ref` entry ID for the original diff. This projection leaves the journal and UI output intact. Previews, failures, unknown verification outcomes, editing notices and archived previews keep their existing detail.

When a failed check already prints the marked failing line and its surrounding source excerpt, Gap skips the duplicate snippet. A bare location or a partial excerpt still gets context when the file matches the recorded edit.

## Freshness

| Observation | Effect on prior evidence |
| --- | --- |
| A named input changes or disappears | Mark the check stale. |
| Another file changes | Mark current checks unknown because the dependency is unclear. |
| The scan is incomplete or the baseline is missing | Mark current checks unknown. |
| A later scan sees the original bytes again | Keep the downgrade until a new check runs. |
| A background job finishes or a session resumes | Keep the historical result with unknown applicability. |

Concurrent checks share a pre-run baseline and one post-run observation. Every check in that batch sees the same changes. A change during execution makes applicability uncertain even when the command exits successfully.

Before the root runtime prepares a model request, it refreshes any remaining current checks. The delivery summary and live evidence use that observation. An unchanged summary can be omitted. If the runtime rebuilds a rejected request after invalidation, the new verdict replaces the evidence portion of the pending frame while its queued events retain their original acknowledgement boundary. Transport retries inside a provider can reuse an already serialized request.

## New Markdown files after pytest

A standalone Markdown file added at the workspace root can be unrelated to a passing test run. Gap silently downgrades that pass to `Unknown` and **continues watching** for a later change. A simultaneous code or configuration change takes priority. Changes during a check, edits to existing documents, removals, worker merges and incomplete scans retain normal reporting.

This exception only applies to plain root-level `pytest` (also `python -m pytest` or `python3 -m pytest`, with optional `-q`, `-v`, `-x` and trailing `&& git diff --check`). It requires complete snapshots containing only new regular root-level `.md` files in the change set. On that path alone, Gap inspects up to 32 Python and pytest configuration files totaling at most 128 KiB. A built-in lexical scanner checks Python identifiers and strings for signs of file access, plugin loading and Markdown references. Recognized project hooks, nontrivial pytest settings, parse failures and budget overruns keep the notice enabled.

This is a notification heuristic. Installed plugins, indirect runtime dependencies and files outside the scanned scope can still affect tests. A quiet change never restores a pass or establishes coverage.

## Limits

Workspace observation compares metadata. It is bounded by 8,192 entries and an 80 ms scan budget checked between entries. Individual filesystem calls may take longer. Ignored directories, symlink destinations and external dependencies may escape observation. Files can change between observations or after a request leaves the runtime. A clean scan establishes neither test coverage nor readiness for delivery.

Check recognition is heuristic. Runner summaries indicating an empty or entirely skipped suite can make a zero exit inconclusive. Custom runners, truncated output and commands with complex shell syntax can hide outcomes. Inspect the raw result and rerun the relevant check when applicability is uncertain.

## Reproducing the checks

Run from the repository root with Node.js and Python 3 with pytest available. The CLI test uses a local HTTP endpoint, temporary workspaces and real commands. It checks the latest evidence received over HTTP, including cases where an older pass remains in message history.

```sh
cargo test --locked
cargo build --locked
GAP_TEST_EXE="$PWD/target/debug/gap-harness" python3 tests/evidence_live.py
```

The [execution timing events](execution-timing.md) include shared evidence work. After the initial command, repeated reads with a current check exercise the per-request refresh. When all checks have been downgraded, reads no longer trigger that scan.
