# Gap Harness 目录指南

[English](repository.en.md)

从 Rust 入口 `src/main.rs` 开始。查运行参数和个人配置请看[配置参考](configuration.md)。下表中的路径均相对仓库根目录。

| 要做的事 | 从哪里开始 |
| --- | --- |
| 调整交互界面、无界面运行或编辑器接入 | `src/tui/`、`src/headless.rs`、`src/acp.rs` |
| 修改工具执行、会话和子任务 | `src/agent/`，进程监管另见 `src/supervisor.rs` 和 `src/supervisor/` |
| 修改 `grep` | 工具在 `src/agent/grep.rs`，匹配引擎在 `crates/gap-search/`，用 `cargo test -p gap-search` 单独测试 |
| 修改提示词、执行检查或测试证据跟踪 | `src/gap/` 和[证据模型](evidence.zh-CN.md) |
| 接入模型或调整配置 | `src/provider/`、`src/config.rs`、`src/model_default.rs` 和[自定义端点](custom-providers.md) |
| 修改 Windows 便携版 | `src/windows_portable.rs` 编入 `portable/` 中的初始模板，已有文件会保留。`build.rs` 使用 `assets/` 下的图标，`.cargo/config.toml` 设置 MSVC 静态运行库 |
| 开发可选插件 | `plugins/README.md` 和 `plugins/agent-speech-bridge/` |
| 排查回归或发布问题 | `tests/` 放集成测试和端到端脚本，`.github/workflows/ci.yml` 列出自动检查项，`release.yml` 定义各平台打包步骤 |
| 比较模型表现 | `evals/PLAN.md` 说明评测流程，`evals/tasks/` 定义任务，`evals/fixtures/` 保存离线输入。基线报告记录当时的版本和条件 |

## 离线检查

在仓库根目录使用 Linux、Git 和 Python 3.10+。以下检查无需登录模型服务。

```sh
python3 -B -m unittest discover -s evals
python3 -B evals/bench.py --check-tasks
python3 -B -m evals.engineering --check
```

验证 CLI 时先执行 `cargo build --release --locked`，再运行 `python3 -B tests/smoke.py`。它使用本地模拟服务。`tests/edit_free.py` 和 `tests/edit_stress.py` 的 `--live` 模式会调用真实模型，可能产生费用。

## 本地文件清理

- 可以在编译停止后清理 `target/debug/incremental/` 和 `target/<平台>/debug/incremental/`。下次开发构建可能更慢。Python 的 `__pycache__/` 和 Ruff 的 `.ruff_cache/` 也可重建。
- 先检查 `target/` 里的程序、打包文件、日志和诊断包。执行 `cargo clean` 前把要保留的文件移出构建目录。根目录的 `dist/` 用于发布打包。
- 单独管理 `evals/results/` 下的原始报告和基准程序。报告可能包含私有内容。运行时的 `.gap-harness/` 可能含凭据和会话，勿随发布包分发。
