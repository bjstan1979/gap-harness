# Gap Harness

[中文指南](README.zh-CN.md) · [Releases](https://github.com/bjstan1979/gap-harness/releases) · [Evaluation](evals/PLAN.md)

Gap Harness is a Rust coding agent for the terminal, scripts and ACP editors. It gives the model direct access to your workspace and keeps track of the evidence behind its answers. The design goal is to reduce the time it takes to get a correct result.

If an agent runs a test, edits a file and then reports success, does the test still apply? Gap keeps the original result and tracks subsequent changes. At review time it can flag stale or uncertain evidence so the model can decide what to check again.

## Run it

Download a Linux or Windows build from [Releases](https://github.com/bjstan1979/gap-harness/releases) and put the executable on your PATH. To build from source, use stable Rust and run `cargo build --release --locked`. The executable is in `target/release/`.

**Use a trusted workspace.** The agent can execute commands and access files outside the current directory without asking permission. Use a restricted account or container for untrusted inputs or unattended work. Session logs can contain sensitive tool output.

```sh
gap-harness --login codex
gap-harness -P codex --list-models
gap-harness -P codex "Find the cause of the failing test and verify the fix"
```

CodeBuddy supports `--login codebuddy`. For an OpenAI-compatible Chat Completions server, save the following as `~/.gap-harness/providers.json`, replace the URL and model ID, and set MY_API_KEY in your environment.

```json
{
  "providers": {
    "team": {
      "base_url": "https://api.example.com/v1",
      "api_key_env": "MY_API_KEY",
      "models": [{"id": "example-model", "context_window": 128000}]
    }
  }
}
```

```sh
gap-harness -P custom -m team/example-model
```

## Work with a session

| Goal | Command |
|---|---|
| Continue in this directory | `gap-harness -c` |
| Inspect changes in the terminal | `/diff` |
| Set a persistent goal | `/gap Preserve the public API` |
| Browse earlier sessions | `/resume` and Tab for other directories |
| Run once and stream JSON events | `gap-harness --json -p "Run the tests and summarize failures"` |
| Recover an interrupted run | `gap-harness --session ID --recover` |
| Connect an ACP editor over stdio | `gap-harness --acp` |

During a turn, Enter queues a message and Alt+M sends it immediately. Use `/hotkeys` for the full list.

## Tools and execution

<!-- root-tools -->
| Purpose | Tools |
|---|---|
| Inspect files, images and symbols | `read`, `glob`, `grep` |
| Change files | `write`, `edit`, `undo` |
| Run commands or schedule work | `bash`, `bg_task`, `schedule` |
| Delegate work | `subagent` |
| Track progress, review evidence and retrieve history | `update_plan`, `gap_review`, `history_ref` |
<!-- /root-tools -->

Independent operations can run concurrently. Calls that target the same file are ordered. Workers can use separate Git worktrees for parallel changes and run verification after merging. Long sessions can retrieve original tool output after compaction.

**Optional user constraints.** Start a request with consecutive `@constraint <session|turn> <all|root|worker|explore> <key> <value>` lines, then the task on its own line. For example:

```text
@constraint session all language Chinese
@constraint turn root language English
Review the parser and delegate implementation.
```

For each case-sensitive key, role-specific beats `all`, then `turn` beats `session`, then the latest assignment wins. `-` deletes just that slot, revealing any fallback. Turn settings cover steering and same-turn recovery; built-in children take a snapshot at delegation. Session settings survive compaction and restart. Keys use 1–48 ASCII letters, digits, `.`, `_`, or `-`; values are single lines up to 512 characters. Limit: 32 active slots and 3,000 combined key/value characters. Only explicit directives change these settings. They provide user-level context, not tool permissions or enforcement. Older builds may not read sessions containing constraint records.

**Undo is local to the current runtime.** Use `/undo` to pick a recent write or edit. Up to 64 snapshots are kept in memory. Overwriting an existing file larger than 2 MiB skips its snapshot. Undo cannot recover shell changes, other agents’ writes, external effects or previous sessions. Commit or back up important work before large changes.

## Verify a build

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
python3 -B tests/smoke.py
```

The smoke suite uses a local scripted endpoint. See [evaluation instructions](evals/PLAN.md) for live model trials and [the Chinese guide](README.zh-CN.md) for terminal controls, configuration, recovery and background tasks.

[MIT license](LICENSE)
