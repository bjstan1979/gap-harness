# 配置参考

[English](configuration.en.md)

所有设置都有默认值，不配置也能运行。布尔开关设为 `0` 表示关闭。

## 查看启动配置来源

单独运行 `gap-harness --config-sources` 输出 JSON，不启动模型或工具。Windows 仍会按正常启动流程初始化便携目录。

- `files` 说明五个配置文件的路径由哪个变量或平台默认目录决定，不显示实际路径，也不检查文件内容是否有效。
- `web_search_key_source` 只显示来源。connections 表示合并后的连接配置，没有密钥时为 null。
- 压缩、Shell、并发和单轮限制显示来源与解析后的数值或布尔值。无效的正整数覆盖会标为 ignored。压缩阈值为 null 时由模型窗口决定。预算参数非法会返回错误。
- 这里只报告启动环境。会话已用预算、命令行上限和运行时模型切换另行生效。使用 `/subagent-model status` 查看会话内角色模型来源。

## 文件

Linux 和 macOS 默认使用 `~/.gap-harness/`。Windows GNU 和 MSVC 版默认使用 exe 所在目录下的 `.gap-harness`，与当前工作目录和 `HOME` 无关。首次启动会生成中文说明、个人偏好示例、空白配置和独立的接口示例，已有文件不会被覆盖。目录不可写时请将 exe 移至可写位置。

单项路径变量优先于 `GAP_HOME`，再使用平台默认位置。显式设置 `GAP_HOME` 时直接使用其下的 `.gap-harness`，不自动生成便携模板。要继续使用旧版 Windows 用户配置，可在 PowerShell 设置 `$env:GAP_HOME = $env:USERPROFILE`。程序不会自动导入原用户目录中的凭据。

| 文件 | 内容 |
|---|---|
| `auth.json` | CodeBuddy 和 Codex 的登录凭据 |
| `providers.json` | 自定义 OpenAI Chat Completions 或 Anthropic Messages 端点，见 [custom-providers.md](custom-providers.md) |
| `default-model.json` | `/model` 中按 `Ctrl+S` 保存的默认模型 |
| `compaction-model.json` | `/compact-model` 保存的压缩模型 |
| `model-thinking-levels.json` | 每个模型的思考强度 |
| `theme.json` | 界面主题 |
| `user.md` | 个人偏好，全文注入，请勿包含密钥 |
| `sessions/` | 会话日志，可能含有敏感内容 |

## 项目指令

主运行时和进程内子 Agent 初始化时，会读取最近的 Git 根目录到当前工作目录沿途的 `AGENTS.md` 文件。非 Git 目录只读取工作目录中的文件。越靠近工作目录的规则优先，合计最多读取 16 KiB 正文，优先保留较近文件。指向当前仓库根内部的符号链接（如 `AGENTS.md -> CLAUDE.md`）会被跟随并去重，指向仓库外部或损坏的链接会被跳过并给出提示；读取不完整时提示模型补读。修改后重新启动会话进程即可加载。内容会随系统提示发送给模型服务，请先审查不熟悉的项目。

## 路径与提供商

| 变量 | 默认值 | 作用 |
|---|---|---|
| `GAP_HOME` | `~`（Windows：exe 所在目录） | 覆盖用户主目录；未单独覆盖时，下方文件均位于 `<GAP_HOME>/.gap-harness/` |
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

## 上下文与证据

| 变量 | 默认值 | 作用 |
|---|---|---|
| `GAP_AUTO_COMPACT` | 开启 | 只有去除首尾空白后等于 0 才关闭，false 仍为开启 |
| `GAP_AUTO_COMPACT_TOKENS` | 按窗口计算 | 大窗口默认按 80% 触发，不设固定上限。指定值不超过实际窗口；同轮再次压缩还要求实际窗口压力、足够的新增内容和可回收空间 |
| `GAP_COMPACTION_MODEL` | 当前模型 | 压缩使用的模型，可用 provider/model 指定 |
| `GAP_SUBAGENT_EFFORT` | 继承父级 | 子代理未显式指定档位时使用的默认值 |
| `PI_GAP_EVIDENCE` | 开启 | 证据跟踪 |
| `PI_GAP_TRACE` | 无 | 仅追加自动观察到的越界事件（JSONL） |

启动参数 `--effort` 对当前启动模型生效，适用于 TUI、ACP、无界面和监督运行，不改写已保存的设置。没有启动参数时，主模型各步沿用 `/effort` 配置。`GAP_ADAPTIVE_EFFORT` 不再生效；缺省档位由提供商决定。

### 凭据与工具环境

框架调用模型时仍可使用 `api_key_env`。工具进程默认移除所有端点配置的密钥变量，以及 `CODEBUDDY_API_KEY`、`OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`ANTHROPIC_AUTH_TOKEN`、`GEMINI_API_KEY`、`GOOGLE_API_KEY`、`DEEPSEEK_API_KEY`、`OPENROUTER_API_KEY`。前后台 Shell、内联验证和脚本均受此规则约束。MCP 服务显式配置的环境变量另行注入。

`GAP_TOOL_ENV_ALLOW` 接受逗号分隔的变量名，默认空。通过 Shell 启动依赖同一密钥的 CLI 时，可以临时设置 `GAP_TOOL_ENV_ALLOW=MYAPI_KEY`。这会把该变量放行给整个运行期间的工具子进程，请勿在不可信项目中使用。

`read` 拒绝直接读取当前认证和提供商配置文件。框架对工具文本、Shell 输出归档和后台任务日志中的已知密钥原值做脱敏。历史日志、用户输入、编码变形、图片和外部程序自行保存的文件不在保证范围内。同账户进程仍可能读取凭据文件，登录脚本也可能重新导出变量。运行不可信任务时应使用独立受限账户或容器。

### 工作区写入范围

默认以会话工作目录为边界。框架用内置词法扫描器识别 Bash 命令中的输出重定向和常见命令（如 tee、cp、mv、mkdir）的字面目标，每次调用最多记录一个边界事件。启用证据反馈时，模型会收到可能越界的提示，交付快照也会提醒复核。提示无法证明写入已经发生。变量、脚本内部操作、命令中切换目录和其他 Shell 语法可能漏报或误报。

需要强制限制时，在 Linux 上使用 `gap-harness --sandbox workspace-write`。根目录取启动工作目录或 `-C` 参数。也可设置 `GAP_SHELL_WRITE_ROOT` 指定已存在的绝对目录，例如 `GAP_SHELL_WRITE_ROOT="$PWD" gap-harness`。两者同时设置时目录必须一致。拒绝文件系统根目录，需要可用的 `/usr/bin/bwrap`、挂载命名空间及 `/proc`。启动隔离失败时命令不会回退到宿主执行。

**兼容性变化**  原先仅约束 Shell 的环境变量现在与 CLI 参数使用同一策略。

- 前台 Shell、后台任务、内联验证、脚本工具和本地 stdio MCP 进程只读挂载宿主文件系统，另行挂载可写目录并使用独立的 `/dev`。临时目录指向写入根目录，依赖外部缓存和固定 `/tmp` 的命令可能失败。
- 原生 `write`、`edit`（含批量和重试）和 `undo`（含强制撤销）检查解析后的目标路径。批量操作在写入前检查所有路径。进程内子 Agent 共享限制，监督模式和后台工作进程继承相同目录。此模式禁用外部 worktree 和脚本注册表修改。
- 框架自身的会话、日志、配置、插件及远程服务不受这项写入策略约束。它不隔离文件读取、网络和宿主服务。

### 命令状态与验证结论

`--json` 的 `tool_end` 和会话工具记录用 `process` 保存前台 Bash、`edit.verify` 和单个后台任务的执行结果。后台任务还在自己的状态 JSON 中保存同样的字段。读取运行中任务时可能还没有结果。

- `exit_code` 是外层进程的退出码。若没有正常退出码则为 `null`，有信号或中断原因时另附 `signal` 或 `interruption`。
- `pipelines` 依次记录观测到的 Bash 管道，每个数组按从左到右的顺序列出各段退出状态。没有采集到管道时省略。
- `verification` 对可识别的检查命令给出 `passed`、`failed`、`unknown`。非检查命令为 `null`。证据不足、超时、中断和检测到的空测试集都不能证明通过。后台结果是否适用于当前文件另行判断。

例如 `python3 -m unittest 2>&1 | tail -30` 可能返回以下数据。

```json
{"exit_code":0,"pipelines":[[1,0]],"verification":"failed"}
```

普通 Bash 保持自身退出规则，`tail` 成功时整条管道可以返回 0。工具正常返回也可以有失败的测试，调用方应分别检查 `isError`、`exit_code` 和 `verification`。`edit.verify` 在 Bash 下仍开启 `pipefail`。验证失败不撤销已应用的编辑。

Linux、macOS 的 Bash 和 Windows Git Bash 通过临时文件传递外层 Shell 的 `PIPESTATUS`，不从标准输出读取退出码。脚本覆盖 `DEBUG` 或 `EXIT` 钩子、使用 `exec`、嵌套 Shell、采集超过上限或临时文件不可用时，可能拿不到全部阶段。PowerShell 和 cmd 只报告可获得的进程状态。历史会话没有结构化记录时仍兼容原来的证据解析。

## 后台任务与界面

| 变量 | 默认值 | 作用 |
|---|---|---|
| `GAP_JOB_RETENTION_DAYS` | 7 | 后台任务日志保留天数 |
| `GAP_NOTIFY` | 开启 | 任务结束时响铃和桌面通知 |

`GAP_TOOL_CALL` 由程序自己设置，用来识别每条命令启动的进程，请勿手动设置。

## 单轮资源与恢复边界

下列三个 GAP_MAX_TURN 系列变量接受非负十进制整数，未设置或 0 表示不额外限制。空字符串、负数或溢出会报错。恢复时，已保存的预算与新限制取更严格的一项。命令行的工具和请求上限也只能收紧预算。恢复不会重置已消耗次数或推迟截止时间。


- `GAP_MAX_TURN_TOOL_CALLS` 按实际派发逐个预扣，含失败及被中断的调用。达到上限后只允许最终报告。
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

### 子代理模型的选择顺序

每个任务显式指定的 `model` 优先。否则按角色从左到右选择首个非空值，忽略首尾空白。

| 角色 | 运行时设置 | 环境变量（按优先级） | 回退 |
| --- | --- | --- | --- |
| Worker | `/worker-model` | `GAP_WORKER_MODEL` | 全局子代理设置 |
| Explore | `/fast-model` | `GAP_FAST_MODEL`、`GAP_EXPLORE_MODEL` | 全局子代理设置 |
| 全局子代理设置 | `/subagent-model` | `GAP_SUBAGENT_MODEL` | 当前父模型 |

Worker 专属设置中的 `parent`（不区分大小写）直接使用父模型，跳过全局设置。
通过 `/subagent-model status` 查看各角色的默认值及来源。自定义提供商会为未限定的模型名补上父模型的端点。

## 环境变量补充索引

前文各节为用户配置。下表按用途列出其余选项。除明确列出的回退链外，每个选项只影响对应模块。应用将环境传给子进程时，普通环境变量可能随之继承。请勿在日志或工单中粘贴密钥。

### 用户配置

| 变量 | 默认值 | 作用与优先级 |
| --- | --- | --- |
| `GAP_CONNECTIONS_PATH` | 应用目录下的 connections.json | 指定 MCP 连接文件，空白回退到默认路径 |
| `GAP_TOOLS_JSON_PATH` | 应用目录下的 tools.json | 指定脚本工具配置，空白回退到默认路径 |
| `GAP_MAX_CONCURRENT_SUBAGENTS` | 6 | 每批子任务并发数，正整数最高取 8，零或解析失败取默认值 |
| `GAP_LOGIN_SHELL` | 关闭 | 设为 1、true 或 yes 强制 Bash 使用登录模式，区分大小写 |
| `GAP_WEB_SEARCH_KEY` | 无 | 优先使用连接文件中启用的 Tavily 密钥，其次此变量，最后 TAVILY_API_KEY |
| `GAP_WINDOWS_TERMINAL` | 自动 | Windows 设为 0 禁用自动切换终端 |

### 高级配置

| 变量 | 默认值 | 作用 |
| --- | --- | --- |
| `GAP_BG_TASK_MAX_SECS` | 604800 | 后台任务硬时限上限，1 至 604800 秒，与任务指定的硬时限取较小值，非法值报错 |
| `GAP_DISABLE_SUBAGENTS` | 关闭 | 设为 1 禁用 subagent 工具 |
| `GAP_ALL_TOOLS_RESIDENT` | 关闭 | 1、true、yes 启用工具常驻，忽略大小写 |
| `GAP_FAST_CONNECT_RETRIES` | 3 | 快速连接失败重试限制，非负整数，仍受网络重试总数限制 |
| `GAP_WEB_SEARCH_URL` | https://api.tavily.com/search | 自定义搜索地址会接收密钥，只使用可信服务 |

### 提供商配置

| 变量 | 默认值 | 作用 |
| --- | --- | --- |
| `GAP_RAW_WRITE` | Codex 默认开启 | Codex 使用 custom grammar 传输 `write`：首行 `*** File: 路径` 后接 LF，余下为 UTF-8 正文，不解释指令、不补换行。设 `0` 改用普通 JSON `write(path, content)`，不禁用写入。其他 Provider 始终使用 JSON。两者均只写单文件，覆盖已有文件需完整且未过期的读取，并受大小限制；保留撤销。 |
| `GAP_VERBOSITY` | 跟随模型目录 | Codex 工具请求的 `text.verbosity`：`low`、`medium`、`high` 强制指定，`off` 不发送。默认按服务端和账号读取模型目录；缺失时仅对已核实的内置模型回退到 `low`。不影响压缩摘要。输出前明确拒绝该参数时去掉它重试一次，同一提供商实例为该账号和模型记住拒绝。 |
| `GAP_CODEX_TRANSPORT` | auto | sse 或 http 选择 SSE，ws、websocket 或 websocket-cached 选择 WebSocket，其他值自动选择 |
| `CODEX_BASE_URL` | https://chatgpt.com/backend-api | Codex 服务根地址，仅使用可信端点 |
| `GAP_OAUTH_CALLBACK_HOST` | 127.0.0.1 | Codex 登录回调主机，未设置时尝试 PI_OAUTH_CALLBACK_HOST |
| `CODEBUDDY_ENDPOINT` | 按网络选择 | 自定义服务地址优先于网络设置 |
| `CODEBUDDY_NETWORK` | internal | internal、ioa 选择内网，其他值选择公网 |
| `CODEBUDDY_AUTH` | auto | 可指定 api 或 oauth，其他值自动选择 |
| `CODEBUDDY_API_KEY` | 无 | api 模式必需，勿输出到诊断日志 |
| `CODEBUDDY_MODEL` | 提供商默认 | 指定 CodeBuddy 模型 |
| `CODEBUDDY_TENANT_ID` | 未指定 | 租户标识 |
| `CODEBUDDY_ENTERPRISE_ID` | 未指定 | 企业标识 |
| `CODEBUDDY_USER_ID` | 未指定 | 用户标识 |
| `CODEBUDDY_TRANSIENT_400_RETRIES` | 4 | 瞬时 400 重试次数，非负整数，受退避序列长度限制 |
| `CODEBUDDY_STABLE_CONVERSATION` | 开启 | 设为 0 禁用稳定会话标识 |
| `CODEBUDDY_CONVERSATION_MAP_MAX` | 1000 | 会话映射容量，正整数 |

### 诊断配置

`GAP_CACHE_TRACE`、`GAP_CODEX_TIMING`、`GAP_CODEX_PING` 默认关闭，分别设为 1 开启缓存跟踪、Codex 计时或连接探测。探测同时开启计时。证据跟踪文件见前文 `PI_GAP_TRACE`。

### 内部进程协议

以下名称由运行时按任务设置或清理，请勿写进全局启动配置。

- `GAP_SESSION_FILE`、`GAP_SESSION_DIR`、`GAP_SESSION_ID` 向命令传递会话位置和标识。
- `GAP_HARNESS_EXE`、`GAP_TOOL_CALL` 标记可执行文件及工具调用。
- `GAP_LINKED_CANCEL`、`GAP_SUBAGENT` 传递取消链和子代理标记。
- `GAP_WORKER_JOB` 用于 Windows 作业关联。
