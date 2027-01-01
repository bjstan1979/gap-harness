# Gap Harness repository guide

[中文](repository.md)

Start at `src/main.rs`. For runtime options and personal settings see [Configuration](configuration.en.md). Paths below are relative to the repository root.

| Task | Starting points |
|---|---|
| Terminal UI, headless mode or editor integration | `src/tui/`, `src/headless.rs`, `src/acp.rs` |
| Tools, sessions and subagents | `src/agent/`, plus `src/supervisor.rs` and `src/supervisor/` for worker supervision |
| The `grep` tool | `src/agent/grep.rs`, with the matching engine in `crates/gap-search/` (`cargo test -p gap-search`) |
| Prompts, checks and evidence | `src/gap/` and [Verification evidence](evidence.md) |
| Models and settings | `src/provider/`, `src/config.rs`, `src/model_default.rs` and [Custom endpoints](custom-providers.en.md) |
| Portable Windows builds | `src/windows_portable.rs` embeds `portable/` templates without replacing existing files. `build.rs` uses the icon in `assets/`. `.cargo/config.toml` selects the static MSVC runtime |
| Optional plugins | `plugins/README.md` and `plugins/agent-speech-bridge/` |
| Regressions and packaging | Integration tests and scripts in `tests/`. See `.github/workflows/ci.yml` for checks and `release.yml` for packaging |
| Model evaluations | `evals/PLAN.md`, task definitions under `evals/tasks/` and pinned offline inputs under `evals/fixtures/`. Baselines document the versions and conditions used |

## Offline checks

Use Linux, Git and Python 3.10+ at the repository root. These checks need no model login.

```sh
python3 -B -m unittest discover -s evals
python3 -B evals/bench.py --check-tasks
python3 -B -m evals.engineering --check
```

Build with `cargo build --release --locked` and run `python3 -B tests/smoke.py` against a local scripted service. Live modes of tests/edit_free.py and tests/edit_stress.py can incur charges.

## Local cleanup

Once builds stop, incremental directories in target/debug and target/<platform>/debug are rebuildable, as are Python __pycache__ and Ruff .ruff_cache. Move any binaries, archives, logs and diagnostics you need out of target before running cargo clean. Packaging uses dist at the repository root.

Keep raw reports and reference binaries under evals/results separate. Reports can contain private data. Never distribute your runtime .gap-harness directory with credentials and sessions.
