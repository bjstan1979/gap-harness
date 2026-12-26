# 配置参考

所有设置都有默认值，不配置也能运行。布尔开关设为 `0` 表示关闭。

## 文件

默认位于 `~/.gap-harness/`（Windows 为 `%USERPROFILE%\.gap-harness\`，即 `C:\Users\<用户名>\.gap-harness\`）。

数据目录解析优先级：单项路径变量（`GAP_AUTH_PATH` / `GAP_PROVIDERS_PATH` / `GAP_USER_PROFILE_PATH`）> `GAP_HOME`（覆盖用户主目录，数据位于 `<GAP_HOME>/.gap-harness/`）> `HOME`（注意：Windows 下在 Git Bash / MSYS2 等设置了 `HOME` 的环境中会优先使用 `HOME`）> 系统默认用户目录（Linux/macOS 为 `~`，Windows 为 `%USERPROFILE%`）。

`auth.json`、`user.md`、`providers.json` 格式在 Linux / WSL 与 Windows 之间通用，可直接复制到 `%USERPROFILE%\.gap-harness\` 复用登录态与个人偏好。

| 文件 | 内容 |
|---|---|
| `auth.json` | CodeBuddy 和 Codex 的登录凭据 |
| `providers.json` | 自定义 OpenAI 兼容端点，见 [custom-providers.md](custom-providers.md) |
| `default-model.json` | `/model` 中按 `Ctrl+S` 保存的默认模型 |
| `model-thinking-levels.json` | 每个模型的思考强度 |
| `theme.json` | 界面主题 |
| `user.md` | 个人偏好，最多 4,000 字符 |
| `sessions/` | 会话日志，可能含有敏感内容 |

## 路径与提供商

| 变量 | 默认值 | 作用 |
|---|---|---|
| `GAP_HOME` | `~`（Windows：`%USERPROFILE%`） | 覆盖用户主目录；未单独覆盖时，下方文件均位于 `<GAP_HOME>/.gap-harness/` |
| `GAP_AUTH_PATH` | `<GAP_HOME>/.gap-harness/auth.json` | 凭据文件 |
| `GAP_PROVIDERS_PATH` | `<GAP_HOME>/.gap-harness/providers.json` | 自定义端点文件 |
| `GAP_USER_PROFILE_PATH` | `<GAP_HOME>/.gap-harness/user.md` | 个人偏好文件 |
| `GAP_WINDOWS_SHELL` | 自动探测 | 仅 Windows：固定 `bash` 工具使用的 shell，可选 `git-bash`、`powershell`、`cmd` |
| `GAP_GIT_BASH` | 自动探测 | 仅 Windows：显式指定 Git Bash（`bash.exe`）路径 |
| `GAP_POWERSHELL` | 自动探测 | 仅 Windows：显式指定 PowerShell（`pwsh.exe` / `powershell.exe`）路径 |
| `CODEBUDDY_API_KEY` | 无 | 用 API Key 代替 OAuth 登录 |
| `CODEBUDDY_MODEL` | `auto` | 未指定模型且没有匹配的默认模型时使用 |
| `CODEBUDDY_NETWORK` | `internal` | `internal` 或 `ioa` 使用内部服务，其他值使用 `www.codebuddy.ai` |
| `CODEBUDDY_ENDPOINT` | 由上一项决定 | 直接指定服务地址 |
| `CODEBUDDY_TENANT_ID`、`CODEBUDDY_ENTERPRISE_ID`、`CODEBUDDY_USER_ID` | 从登录令牌解析 | 覆盖 OAuth 请求头中的身份信息 |
| `CODEBUDDY_STABLE_CONVERSATION` | 开启 | 同一会话使用固定的 conversation ID，设为 `0` 时每次请求更换 |
| `CODEBUDDY_TRANSIENT_400_RETRIES` | 4 | HTTP 400/11133 的重试次数，最多 4 |
| `CODEX_BASE_URL` | ChatGPT 后端 | Codex 服务地址 |
| `PI_CODING_AGENT_DIR` | `~/.pi/agent` | 只读参考的 Codex 模型目录缓存位置 |

## 网络与无人值守

| 变量 | 默认值 | 作用 |
|---|---|---|
| `GAP_NETWORK_RETRIES` | 6 | 单次请求的额外重试次数，0 到 30 |
| `GAP_RETRY_AFTER_MAX_SECS` | 900 | 遵从服务端 `Retry-After` 的等待上限 |
| `GAP_STREAM_IDLE_SECS` | 180 | 模型流多久没有数据算中断，1 到 3600 |
| `GAP_SUPERVISE_OUTAGE_SECS` | 7200 | 监督模式下断网的累计等待上限，0 表示最多续跑 3 次 |
| `GAP_SUPERVISE_STALL_SECS` | 关闭 | 监督模式下多久没有进展就重启工作进程 |
| `GAP_MAX_TURN_TOOL_CALLS` | 不限 | 单轮工具调用上限 |

## 上下文与复核

| 变量 | 默认值 | 作用 |
|---|---|---|
| `GAP_AUTO_COMPACT` | 开启 | 自动压缩 |
| `GAP_AUTO_COMPACT_TOKENS` | 按窗口计算 | 自动压缩的触发阈值 |
| `GAP_COMPACTION_MODEL` | 当前模型 | 压缩使用的模型，须属于当前提供商 |
| `PI_GAP_EVIDENCE` | 开启 | 证据跟踪 |
| `PI_GAP_TOOL_BUDGET` | 60 | 复核阶段的工具调用上限 |
| `PI_GAP_REVIEW_MS` | 480000 | 复核阶段的时长上限（毫秒） |
| `PI_GAP_REVIEW_OUTPUT_TOKENS` | 64000 | 复核阶段的输出 token 上限 |
| `PI_GAP_TRACE` | 无 | 把复核记录追加到该文件（JSONL） |

## 后台任务与界面

| 变量 | 默认值 | 作用 |
|---|---|---|
| `GAP_JOB_RETENTION_DAYS` | 7 | 后台任务日志保留天数 |
| `GAP_NOTIFY` | 开启 | 任务结束时响铃和桌面通知 |

`GAP_TOOL_CALL` 由程序自己设置，用来识别每条命令启动的进程，请勿手动设置。

## 单轮资源与恢复边界

- `GAP_MAX_TURN_TOOL_CALLS` 按实际派发逐个预扣，含复核、失败及被中断的调用。达到上限后只允许最终报告。
- `GAP_MAX_TURN_REQUESTS` 限制主模型逻辑请求（包括最终报告，不含压缩及网络内部重试）。耗尽直接返回预算不足。
- `GAP_MAX_TURN_SECS` 限制本轮启动新工具的墙钟时间，含离线时间，不强杀在途操作。以上默认 0 不限，配置后写入会话，恢复时取更严格的限制；不跨独立任务或子进程汇总。
- `GAP_STREAM_TOTAL_SECS` 单次流尝试总秒数（默认 0 关闭），与空闲超时先到者生效，超时进入已有网络重试策略。

无人值守建议在隔离工作区运行。已有会话可用 systemd 用户服务恢复（替换路径及会话 ID，先确认任务仍需继续；不要在自动重启命令中重复提交原始提示）：

```ini
[Unit]
Description=Recover one gap-harness session
StartLimitIntervalSec=3600
StartLimitBurst=3
[Service]
WorkingDirectory=%h/project
Environment=GAP_MAX_TURN_TOOL_CALLS=300 GAP_MAX_TURN_REQUESTS=350 GAP_STREAM_TOTAL_SECS=900 GAP_SUPERVISE_STALL_SECS=1800
ExecStart=%h/.local/bin/gap-harness --session SESSION_ID --supervise --recover
Restart=on-abnormal
RestartSec=30
[Install]
WantedBy=default.target
```

Windows 下，从资源管理器右键“以管理员身份运行”且没有命令行参数时，如果系统已分配独立的旧控制台，程序会直接调用当前用户的 `wt.exe` 应用执行别名，在 Windows Terminal 新窗口打开同一工作目录。新进程确认终端和管理员权限后，原进程退出。别名不可用、路径含分号或 5 秒内未收到确认时，程序留在原控制台。已在终端中运行、带参数或重定向输入输出时不会切换窗口。设 `GAP_WINDOWS_TERMINAL=0` 可禁用此行为。终端窗口的选择不改变命令执行所用的 Shell。
