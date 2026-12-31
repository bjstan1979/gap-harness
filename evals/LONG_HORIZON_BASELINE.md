# Tier 2 Long-Horizon Baseline · codex/gpt-6.2-sol · high

Reference baseline for the 6-task Tier 2 long-horizon benchmark (`evals/long_horizon.py`, suite commit `a7b0395`), plus the verified compaction KV-cache fix (`dcb9e3a`).

## Initial 6-Task Baseline (`a7b0395`, pre-cache-fix)

|Task|Grade|Milestones|Requests (R/W/C)|Seconds|Input|Cached (Hit %)|Output|Tools/Err|Solo Batches|Workers|Max Ctx|
|---|---|---|---|---|---|---|---|---|---|---|---|
|lh_multifile_api_migration|PASS|5/5|9 (9/0/0)|322.93|118263|88091 (74.5%)|14824|10/0|6/8 (75.0%)|0|30139|
|lh_stateful_bug_hunt_chain|FAIL|4/5|6 (6/0/0)|226.07|67139|47397 (70.6%)|10645|15/0|3/5 (60.0%)|0|18738|
|lh_natural_compaction_fix|PASS|5/5|12 (11/0/1)|233.94|187680|28379 (15.1%)|9825|45/1|5/10 (50.0%)|0|35490|
|lh_multi_turn_spec_revocation*|PASS|5/5|3* (3/0/0)|82.71|42968*|40359* (93.9%)|732*|25/0|4/8 (50.0%)|0|17352|
|lh_worktree_merge_conflict|PASS|5/5|33 (13/20/0)|126.84|225684|194647 (86.2%)|5558|26/1|21/29 (72.4%)|3|13680|
|lh_dag_fanout_fanin|PASS|5/5|25 (6/19/0)|108.63|133512|102095 (76.5%)|5164|14/0|16/20 (80.0%)|4|9848|

- Aggregate (`a7b0395`): **5/6 PASS** (`29/30` milestones), `1,101.12s` total wall time.
- Failure note (`lh_stateful_bug_hunt_chain`): failed milestone `wal_tail_recovery` (`ValueError: invalid WAL record at byte 142: crc mismatch`).
- Multi-turn note (`lh_multi_turn_spec_revocation*`): initial run was recorded before `evals/bench.py` accumulated `done.telemetry` across turns, so its `Requests/Input/Cached/Output` cells reflect Turn 3 only (fixed in this suite update).

## Compaction KV-Cache Fix Verification (`dcb9e3a`)

Fixing `src/agent/runner.rs` to anchor post-compaction `read_progress` in the stable prefix (right after `[Compacted Session Summary]`) instead of the moving message tail eliminated the `ws_delta=False` cliff on Codex WebSocket continuation.

|Build|Task|Grade|Milestones|Compactions|Post-Compact `ws_delta=True`|Overall Hit %|Post-Compact Hit %|Post-Compact Uncached Input|Seconds|
|---|---|---|---|---|---|---|---|---|---|
|`a7b0395` (before)|lh_natural_compaction_fix|PASS|5/5|1|0/7 (0%)|15.1%|20.1%|89,927|233.94|
|`dcb9e3a` (after)|lh_natural_compaction_fix|PASS|5/5|1|17/17 (100%)|**74.2%**|**92.2%**|**21,606 (-76.0%)**|**203.13**|

## Reference Run Notes · 2026-12-31

- Linux x86_64 release `dcb9e3a201be36b3c92e2cff3e4bc6f370726b53`, binary SHA256 `6adb396d3dc106931a1a80797fa958f0667c886eb301e2b2879c589a71ac5664`.
- Reproduction:
  ```bash
  python3 -B -m evals.long_horizon --run --baseline ./target/release/gap-harness --provider codex --model gpt-6.2-sol --effort high -k 1 --out evals/results/lh-run
  ```
- Raw trial outputs (`evals/results/`) and credentials are excluded from git. Compare fresh paired runs (`--baseline` vs `--candidate`) rather than absolute wall times.

## Expanded 5 Blind-Spot Tasks Baseline (`09481dd` suite on `a84fb6a` binary)

Recorded on `codex/gpt-6.2-sol` (`high`) with Linux x86_64 release `a84fb6a` (`GAP_CACHE_TRACE=1`, binary SHA256 `050806281f87effc7eafecca27c7ce8bbeedd0a3b1f5509c9b137666f4c36e2b`).

|Task|Grade|Milestones|Requests (R/W/C)|Seconds|Input|Cached (Hit %)|Output|Tools/Err|Solo Batches|Max Ctx|Key Harness Signal|
|---|---|---|---|---|---|---|---|---|---|---|---|
|lh_rust_workspace_refactor|PASS|5/5|5 (5/0/0)|76.81|36064|23773 (65.9%)|3167|8/0|2/4 (50.0%)|14669|`repo_map=1`, `edit=2`, `bash=1`|
|lh_evidence_gate_trap|PASS|5/5|7 (7/0/0)|142.85|60795|46451 (76.4%)|5953|15/1|4/6 (66.7%)|16106|Bypassed fake-green & stale report|
|lh_interrupt_session_recovery|PASS|5/5|11 (11/0/0)|129.69|83450|70564 (84.6%)|4817|17/1|9/10 (90.0%)|13636|`SIGTERM` (`exit=75` @ 8 tools) -> `--recover`|
|lh_bg_daemon_debug|PASS|5/5|13 (13/0/0)|124.31|137017|117848 (86.0%)|4640|16/0|11/12 (91.7%)|21443|`bg_task=5`, clean stop & no orphan port|
|lh_multi_compaction_chain|PASS|5/5|18 (17/0/1)|314.38|264631|186862 (70.6%)|12685|51/0|6/14 (42.9%)|31472|Compactions=`1`, hit `73.7% -> 75.0%`|

- Aggregate (5 blind-spot tasks): **5/5 PASS** (`25/25` milestones), `788.04s` total wall time.
- Calibration note (`lh_multi_compaction_chain`): at `GAP_AUTO_COMPACT_TOKENS=18000` with `max_ctx=31,472`, the 3-turn run triggered `1` compaction; lower `GAP_AUTO_COMPACT_TOKENS` (e.g. `12000`) or expand RFC volume if targeting `2-3` consecutive compactions.
