# Gap Harness 插件系统（v1 & v2 Phase 1–3）

完整协议规范见 [docs/plugin-v2-rfc.md](../docs/plugin-v2-rfc.md)。

插件宿主运行在主会话的 `AgentRuntime` 中，支持 **TUI**、**Headless**（`-p` / `--json` / `--supervise` / `--stay`）与 **ACP**（`--acp`）三种模式，按插件清单的 `modes` 过滤（v1 默认仅 `["tui"]`，v2 默认全模式）。子代理不重复加载主会话插件。

插件以你的账户权限运行，**没有沙箱**，默认剥离模型提供方密钥环境变量（需要传递环境变量请使用 `${ENV:VAR}` 或 `${ENV?:VAR}` 引用）；仅安装信任的代码，不自动扫描项目目录。

- 配置文件：用户数据目录下的 `plugins.json`（兼容 v1 数组 `["id"]` 与 v2 对象 `{"enabled":["id"],"config":{"id":{...}}}`）。
- 故障隔离：单个插件清单损坏、启动失败或崩溃只将该插件标记为 `errored` 并提示，不影响其他健康插件。
- CLI 调试选项：`--plugin <PATH>`（可重复，直接加载目录或 `plugin.json`）与 `--no-plugins`（安全模式）。
- TUI 管理命令：
  - `/plugin` 或 `/plugin list`：筛选并启用/停用已安装插件，同时显示运行态与版本。
  - `/plugin status`：查看已加载插件的版本、传输方式、状态与订阅事件。
  - `/plugin reload`：优雅停止当前插件、重新加载清单并重启 v2 常驻进程。
  - `/plugin logs <id>`：在分页器中查看该插件捕获的 `stderr` 日志与最近错误。
  - `/plugin enable <id>` / `/plugin disable <id>`：启用或停用插件（空闲时立即重载生效）。

## 安装 Agent Speech Bridge 示例（v2）

先启动 Windows 托盘。从仓库根目录复制示例：

```bash
# Linux / WSL
root="${GAP_HOME:-$HOME}/.gap-harness"
mkdir -p "$root/plugins"
cp -R plugins/agent-speech-bridge "$root/plugins/"
```

```powershell
# Windows GNU 便携版：改为 gap-harness.exe 所在目录
$root = 'D:\Gap\.gap-harness'
New-Item -Type Directory -Force "$root\plugins" | Out-Null
Copy-Item -Recurse .\plugins\agent-speech-bridge "$root\plugins\"
```

在 TUI 输入 `/plugin enable agent-speech-bridge`（或 `/plugin` 打开列表回车切换），也可手工编辑 `$root/plugins.json`（可选 `config` 支持 `muted`、`title`、`client`、`bridge`、`windows_user`）：

```json
{
  "enabled": ["agent-speech-bridge"],
  "config": {
    "agent-speech-bridge": {
      "muted": false
    }
  }
}
```

升级为 Plugin v2（`stdio` 常驻进程）后，提供 `/speech` 斜杠命令控制播放：

- `/speech` 或 `/speech status`：查看静音状态与托盘状态
- `/speech mute` / `/speech unmute`：本会话静音/取消静音（静音时 HUD 显示 `speech:muted` 徽标）
- `/speech stop`：立即停止当前朗读
- `/speech replay`：重播上一条语音摘要
- `/speech say <text>`：手动朗读一段测试文本（上限 400 字）

请同时更新宿主和插件。主会话通过常驻工具 `submit_speech_summary` 提交最多 400 字的摘要。工具参数随会话记录保存。插件按 `turn_id` 在内存中暂存最后一次有效提交，成功结束后播报一次。取消、失败或静音会丢弃摘要。模型漏调工具时，可在 `/plugin logs agent-speech-bridge` 查看跳过记录。

语音摘要可能经在线 TTS 发送，敏感会话请关闭；提示词不是脱敏保证。只在模型给出有效摘要时提交，不朗读整篇回复，不重试、不打断播放。成功只表示已接收。

- Linux 使用 `/usr/bin/python3`。WSL 再调用 `/mnt/c/Users/Administrator/AppData/Local/Programs/Python/Python311/python.exe`；其他用户名设置 `GAP_SPEECH_WINDOWS_USER`。
- Windows 使用用户目录下的 Python 3.11。解释器位置不同可修改已安装清单中的 `command` 或 `windows_command`。两端均调用 Windows 用户目录下的 `Tools/listen-hotkey/dist/listen_cli.py`。
- 独立 Linux 无法直接访问 Windows 命名管道。可设置 `GAP_SPEECH_BRIDGE` 为本机兼容程序的绝对路径，支持 `speak --stdin --title gap-harness --client gap-harness`，读取 UTF-8，成功退出并返回 `{"ok":true}`。

## 安装 Herdr Agent State 插件（v2）

用于在 [Herdr](https://github.com/dnzzl/herdr) 终端中实时上报 `gap-harness` 会话引用、`resume_argv`（支持 Herdr 重启后自动 `gap-harness --session <id>` 恢复会话）与 `working` / `blocked` / `idle` 状态（非 Herdr 环境下自动静默跳过）：

```bash
root="${GAP_HOME:-$HOME}/.gap-harness"
mkdir -p "$root/plugins"
cp -R plugins/herdr-agent-state "$root/plugins/"
```

然后在 TUI 中运行 `/plugin enable herdr-agent-state`（或在 `$root/plugins.json` 的启用列表中加入 `"herdr-agent-state"`）。Linux/WSL 使用 `/usr/bin/node`，Windows 使用 `C:/Program Files/nodejs/node.exe` 并自动连接 `\\.\pipe\<HERDR_SOCKET_PATH>`。

## 开发插件

### v1 一次性钩子（`api_version: 1`）

`id` 与目录同名，字段名全局唯一，均限 1–64 个小写 ASCII 字母、数字或连字符。`event` 为 `turn.completed`。命令是参数数组，首项必须是绝对路径；Windows 可用 `windows_command` 覆盖，支持 `${USERPROFILE}/` 前缀。工作目录为插件目录，不经过 shell。`timeout_ms` 为 1–30000。

省略 `output` 时不注入指令，每次成功结束收到空 `output`。声明 `output` 时，`instruction`（最多 2048 字节）会加入模型提示，模型可在正文末尾另起一行输出 `<gap-name>内容</gap-name>`（将 name 替换为字段名）。识别出的尾行不显示、不写入助手正文。空值、缺失、超过 `max_chars`（1–4096）的值不触发该插件。

标准输入为一个 UTF-8 JSON 对象，以 EOF 结束：

```json
{"api_version":1,"event":"turn.completed","turn_id":"uuid","output":{"speech":"任务完成。"}}
```

标准输出仅写 `{"ok":true}`（最多 8192 字节），退出码 0；标准错误被捕获到插件日志缓冲，可通过 `/plugin logs <id>` 查看。

### v2 常驻 JSON-RPC 插件（`api_version: 2`, `transport: "stdio"`）

详见 [docs/plugin-v2-rfc.md](../docs/plugin-v2-rfc.md)。Phase 1–3 已全部支持：

- 双向 LF 分隔 JSONL（JSON-RPC 2.0）常驻进程，自动捕获 `stderr` 日志与优雅退出。
- 清单能力路由 `capabilities.events`：`session.start`、`session.shutdown`、`before_turn`（支持返回 `prompt_sections` / `message`）、`turn.before_settle`（可触发续跑，每回合硬上限 3 次）、`agent.settled`（含 `status` / `aborted` / `final_text` / `outputs`）、`ui_prompt.start` / `ui_prompt.end`、`input`、`tool.before_call`（支持按工具白名单过滤，超时/报错 fail-closed）、`tool.after_result`（链式改写并默认保留 `process` 结构化字段）、`session.before_compact`（取消或提供自定义摘要）、`session.compacted`、`context.transform`（请求前非破坏性消息投影）、`model.changed` / `effort.changed`。
- 工具注册（`capabilities.tools: true`）：在 `initialize` 返回 `tools`，接入 `tool_search` 延迟挂载（默认 `deferred`，支持 `resident`、`concurrency: "sequential"|"parallel"`、`tool/progress` 进度与 `terminate: true`），禁止静默覆写内置工具。
- 斜杠命令（`capabilities.commands: true`）：在 `initialize` 返回 `commands`，接入 TUI 补全弹窗与 `command/execute`（支持返回 `notice` / `prompt`，重名自动加后缀保护内置命令）。
- 声明式 UI（`capabilities.ui`）：`ui/notify`、`ui/status`（HUD 徽标）、`ui/widget`（输入框上方紧凑面板，重载/退出/崩溃自动清理），以及阻塞式 `ui/confirm` / `ui/select` / `ui/input` 对话框（支持超时倒计时，Headless/ACP 下自动返回 `cancelled: true`）。
- 会话持久化与异步唤醒：`capabilities.session_entries: true` 开放 `session/append_entry` 与 `session/get_entries`（持久化为 `SessionPayload::PluginEntry`，不进 LLM 上下文，跨压缩与 `--resume` 保留）；`capabilities.send_message: true` 开放 `agent/send_message`（支持 `steer` / `follow_up` / `next_turn` 与空闲唤醒，兼容 TUI 及 Headless `--stay`）。
- 零依赖单文件 SDK：提供 [plugins/sdk/gap_plugin.py](sdk/gap_plugin.py)（Python 3 标准库）与 [plugins/sdk/gap_plugin.mjs](sdk/gap_plugin.mjs)（Node.js ESM）。
