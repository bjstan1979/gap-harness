# Execution timing

[中文](execution-timing.zh-CN.md)

`gap-harness --json` emits `execution_timing` records alongside the existing tool and usage events. For example:

```json
{"type":"execution_timing","phase":"tool_body","toolId":"call_123","elapsedUs":4512}
```

Durations use a monotonic clock, in microseconds. `toolId` is `null` for shared work.

| Phase | Measured interval |
| --- | --- |
| `model_wait` | Normal provider stream from request dispatch until it completes, fails, or is dropped; includes provider-side retries and excludes draining buffered events afterward. |
| `model_ttft` | Time from request dispatch until the first streamed delta (`TextDelta`, `ThinkingDelta`, or `ToolCallReady`). |
| `model_stream` | Streaming/decode interval from the first streamed delta until `model_wait` completes or is dropped. |
| `schedule_wait` | From tool-batch entry to that call's admission decision. Includes time spent behind earlier waves, but not the following budget journal or evidence work. Blocked and skipped calls can have this event without a body event. |
| `tool_body` | The tool executor call. For shell this includes process launch and command execution; for synchronous subagents it includes time waiting on the child. |
| `early_tool_body` / `speculative_join_wait` | Background execution of a speculative tool, and the dispatcher's wait to claim its result, respectively. A speculative call may be discarded and never produce `tool_end`. |
| `evidence` | Shell baselines, ordered result finalization, and worker-change evidence. Shared events with a null tool ID include the post-wave workspace observation and the freshness check before a model request while a check is still current. |
| `persistence` | Timed session journal writes for committed model steps and for tool dispatch/results, including durable writes for tool budgets and boundary records. |

These spans may overlap: tools in a wave run in parallel, an early tool can run during `model_wait`, and the next wave's scheduling time covers work done by earlier waves. Do not sum all event durations to calculate elapsed time. This is not exhaustive tracing: separate context compaction, idle worker waits, background probes, and work internal to a tool aren't individually accounted for.

`tool_end` is keyed by call ID. In a concurrent wave it is emitted as soon as that call returns, so tools may finish out of order. The live event shows the tool's own output; GAP review and budget annotations are applied to the ordered model/journal result afterward. The assistant's next request still waits for the batch, and the journal still records tool results in the model's original call order. Use the final `done` event, not `tool_end`, to determine whether the turn completed successfully.

## Round-trip pilot

This pilot tests an instruction, not a different executor: the same Linux release binary, Sudocode `gpt-6.2-sol` at `medium` with adaptive effort disabled, and a fresh workspace and session for each run. Measure model requests and wall time with `done`, and check the answer or resulting files separately.

| Task | Variant | Requests | Wall time | Checks |
| --- | --- | ---: | ---: | --- |
| `edit_bom_multifile_migration` (`evals/tasks/edit_planning.py`) | Original prompt, two runs | 4 / 5 | 19.42 / 26.88 s | Both pass the fixture verifier. The fifth request followed a verification command that exited 129 after invoking `git diff` in the non-repo fixture. |
| Same | Ask to batch known independent reads and edits, keeping verification separate | 4 / 4 | 20.84 / 19.58 s | Both pass. The original prompt already batched the four reads and four edits. |
| Real read-only source audit: trace early tool completion, durable order, payload and TUI status across dispatch, session, headless and TUI | File basenames | 6 | 28.08 s | 12 tool calls; cited answers cover all four points. |
| Same | File basenames plus instruction to batch independent reads | 6 | 32.60 s | 19 tool calls; cited answers cover the same points. |
| Same | Exact paths, skip discovery, batch targeted reads/searches | 5 | 32.51 s | 19 tool calls; cited answers cover the same points. |

The audit's exact-path variant removed the standalone discovery call, but added more tool calls overall and cumulative reported input (43.7k to 51.5k tokens, including cached input). This saved a model request, not wall time. The sample is too small to attribute timing changes to any one factor. It does not justify a global batching instruction. Use exact paths and narrowly scoped searches when the targets are known; use a verification command appropriate to the workspace and preserve checks that establish correctness.
