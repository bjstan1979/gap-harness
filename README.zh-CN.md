# Gap Harness 2.1

[English](README.md) · [更新日志](CHANGELOG.md) · [Releases](https://github.com/bjstan1979/gap-harness/releases) · [目录指南](docs/repository.md) · [配置参考](docs/configuration.md) · [证据模型](docs/evidence.zh-CN.md) · [模型评测](evals/PLAN.md)

为高效、准确完成真实工程任务而设计的纯 Rust Coding Agent Harness（Linux / Windows 单二进制约 **16 MB**，零 C 解析器依赖），适用于终端交互（TUI）、脚本与无人值守自动化，以及 ACP 编辑器接入。

> **第一用户是 Agent 本身**：只有做出真正服务好 Agent 的 Harness，Agent 才能为人类提供更好的服务。

## 设计理念与目标

`gap-harness` 不靠死板工作流管住模型，而是把复杂性留在确定性的基础设施里，把**更锋利的工具、更真实的反馈和更稳固的执行底座**交给模型，让强模型更快、更准地把任务做完。

- **为 Agent 速度与命中率而生的原生工具链（高效）**
  - **自研 `gap-search` 检索引擎与高信噪比 `grep`**：纯 Rust 零 fork，标准正则走线性时间自动机、前后瞻走线性 NFA、反向引用 / 原子组 / 占有量词带步数预算防 ReDoS，支持显式跨行匹配（`\n` / `(?s)`，兼容 CRLF）与逗号 / `!` 排除 `glob`。输出专为 Agent 省回合设计：命中行附带 `path:N=` 外层定义头（不读文件也能知道落在哪个函数/类）、超限时按文件公平配额并汇总定义、未命中时返回 `variants` 候选写法并明确区分“未搜索”与“无匹配”。
  - **精准编辑与低噪音执行**：两层工具面（9 常驻 + 12 按需延迟加载，稳住首轮 KV-cache）；支持内联 `verify` 与草稿 `retry` 的精准 `edit`（出错只改字段，免重传整段代码）；无冲突并行工具波次、长命令自动转后台（`yield_ms`）、Codex WebSocket 复用与增量续传，以及带 `ContextBroker` 预热的进程内并发 / DAG `subagent`（子代理首轮即可直接编辑预加载文件）。
- **同步、客观、可回溯的现实反馈（准确）**
  - 每次检查与管道命令同步返回结构化 `ProcessStatus` + `PIPESTATUS`（直接暴露管道吞错与退出码/输出矛盾）；
  - 基于内容哈希的防陈旧写、原子多文件预检与内存级本地 `undo`；
  - 静默低打扰的证据时效追踪（仅在先前通过的检查失效、状态矛盾或陷入重复循环时提示），以及 JSONL 持久化日志、归档回查与 `--supervise` / `--recover` 断点无损续跑。
- **不替模型瞎做决定，核心稳固、外围开放（克制且可扩展）**
  - **判断权归模型**：不堆砌刚性工作流状态机、不用高频提醒打断模型、不擅自降级思考档位、正常回合不对活动历史做局部剪枝，也不塞入脆弱的异步外部 linter（零 `tree-sitter` 依赖）。
  - **稳固内核 + Plugin v2 扩展层**：单二进制覆盖 TUI / Headless / ACP 与多厂商协议（Codex / CodeBuddy / OpenAI / Anthropic）；特定工作流与外部集成通过进程外 stdio JSON-RPC 2.0 插件（工具、钩子、斜杠命令、声明式 UI、会话持久化、异步唤醒）自由扩展，不动本体即可持续演进。

## 核心特性

- **原生 `pi-gap` 认识论纪律**：内建 `<goal>` 长期目标锚定、同步确定性进程事实与低噪音证据追踪，只在先前通过的检查失效、退出状态与输出矛盾或陷入重复循环时提示。
- **越界留痕**：基于轻量词法扫描自动记录工作目录外的写文件与字面量 Shell 写操作，仅记录不拦截、不篡改工具输出。
- **两层原生工具面（9 常驻 + 12 按需）**：
  - **常驻工具（Turn 1 即在 wire 上）**：`read`、`grep`、`repo_map`、`write`、`edit`、`bash`、`bg_task`、`tool_search`、`subagent`。
  - **按需延迟工具（通过 `tool_search` 挂载，关联成对工具自动同载）**：`glob`、`history_ref`、`web_fetch`、`web_search`、`skill`、`mcp_search`、`mcp_call`、`tool_register`、`script_call`、`update_plan`、`undo`、`schedule`（设 `GAP_ALL_TOOLS_RESIDENT=1` 可首轮全量挂载）。
- **独立凭据存储**：读写 `~/.gap-harness/auth.json`（可用 `GAP_AUTH_PATH` 指定路径，`0600` 原子写回 + 进程间文件锁 + 5 分钟预刷新），与 Pi 凭据完全隔离，避免单次有效 OAuth refresh token 并发冲突。Codex 模型目录与思考档位缓存仍会只读合并 `~/.pi/agent/`（存在时合并，不存在不影响运行）。
- **无交互式权限确认（显式信任边界）**：模型可直接读写宿主机文件系统并执行命令，不会弹出逐条审批；**无人值守或执行不可信任务时，请运行在容器、专用受限账户或 `--sandbox workspace-write` 中**。
- **内置双 Provider + 自定义端点**：
  - `codebuddy`：Chat Completions SSE、IOA OAuth 轮询、动态请求头、401/403 刷新重试及 HTTP 400/11133 退避。
  - `codex`：Responses API WebSocket（连接复用 + `previous_response_id` 增量续传 + 取消安全槽位释放）与 SSE 回退、PKCE / Device Code 登录、401/403 刷新重试与 429/5xx 退避（区分终态配额错误快速失败）。
  - `custom`：支持 OpenAI Chat Completions 和 Anthropic Messages 协议，在 `~/.gap-harness/providers.json` 中配置，见[自定义端点](#自定义端点)。
- **长程任务基础设施**：
  - **高精度编辑**：精确定位优先、有限空白容错、内容哈希防陈旧写、原子多文件预检、草稿 `retry` 与紧凑编号 diff。
  - **上下文与无损回查**：正常请求不对活动历史做局部剪枝。压缩输入按摘要模型窗口分配，优先保留用户原文和上一份摘要；放不下的可恢复记录整条省略并附 `history_ref`。必要内容放不下时保留原上下文。
  - **工具输出与归档**：`grep` 区分未搜索和搜索未命中并报告跳过原因；前台 `bash` 的截断预览标明归档范围。每会话命令输出和编辑报告共用 32 个归档槽位（每份最多前 8 MiB），`bash-output:` 和 `edit-output:` 支持按字节偏移或正则模式翻页回查。
  - **文件撤销**：运行时保留最近 64 条可撤销的 `write` / `edit` 记录，详见[文件撤销](#文件撤销)。
- **多形态交互与 Agent 通讯层**：
  - **Ratatui TUI**：双行 HUD（状态 / 模型 / GAP 模式 / Git 分支 + 上下文进度条与缓存命中率）、原生 Markdown / 代码块 / 表格 / Diff 渲染、鼠标拖拽选中自动复制、斜杠命令实时补全浮窗、输入历史（`↑`/`↓`）、`Ctrl+D` 退出、双击 `Ctrl+C`（先清输入再退出）、运行中消息排队（`Alt+M` 立即插话、`Alt+↑` 取出重编辑、`Alt+X` 清空队列）、`/resume` 交互式会话选择器、`/theme` 实时主题切换、`/tools` 工具面板、`/plugin` 可选插件、`/session` 与 `/hotkeys` 面板；退出非空会话自动打印 `gap-harness --session <id>` 续接命令。
  - **无头结构化模式（`--json` + `--session <id>`）**：按行输出 NDJSON 事件流，便于脚本或父 Agent 编排。
  - **纯文本回答（`--no-tools -p`）**：禁止模型调用工具，仅用于单次无头请求。
  - **ACP 服务端（`--acp`）**：独立 Agent Client Protocol（JSON-RPC 2.0 over stdio）外壳，支持 `initialize`、`session/new`、`session/load`、`session/resume`、`session/prompt`、`session/set_config_option`、`session/cancel`、`session/close`，可在编辑器中切换模型/思考强度并在提示中附带图片。编辑器随会话传入的 `mcpServers`（stdio 与 HTTP）与 `connections.json` 合并使用，同名时以编辑器为准，仅在该会话及其子代理内有效，会话关闭时结束。
- **个人偏好外置（核心提示词保持内建）**：可选 `~/.gap-harness/user.md`（可用 `GAP_USER_PROFILE_PATH` 指定）存放称呼、语言/沟通风格等个人偏好，会话启动时冻结并以 `<user_preferences>` 隔离注入（全文发送，请勿放入密钥），不覆盖内置核心提示词与 `pi-gap` 规则。

主模型每步沿用所选思考档位；未设置时交由提供商决定，不因工具出错自动切换档位。子代理默认继承父级档位（受目标模型支持列表限制）。

启动时会把 Git 根目录到工作目录沿途的 [AGENTS.md 项目指令](docs/configuration.md#项目指令) 加入系统提示。合计最多读取 16 KiB，较近文件优先。打开陌生项目时请先检查这些文件。

### 限制工作区写入和凭据传递

Linux 安装 bubblewrap 后可用 `gap-harness --sandbox workspace-write` 将 Shell、后台任务和原生文件工具的写入限制在工作目录（含 `-C` 指定的目录）。原有 `GAP_SHELL_WRITE_ROOT` 现在也约束 `write`、`edit` 和 `undo`。读取和网络访问仍然可用，详见[配置参考](docs/configuration.md#工作区写入范围)。

工具子进程默认不继承模型服务的密钥变量。通过 Bash 启动另一个 CLI 时，如确有需要可设置 `GAP_TOOL_ENV_ALLOW=MYAPI_KEY`。该变量会放行给本次运行的所有工具进程，优先使用进程内子 Agent。

## 测试证据时效性

详细设计见 [docs/evidence.zh-CN.md](docs/evidence.zh-CN.md)。跟踪器按本轮请求内的执行目录和检查命令，分别记录最近一次结果与适用状态，后续修改不会抹去原始结果；插话保留已有证据，无需单独调用工具复核。

- 普通检查结果随工具回复同步返回（附结构化 `[process ...]` 元数据，包含退出码、信号、`PIPESTATUS` 管道明细与验证结论）。
- 仅在先前通过的检查被外部改动失效、退出状态与输出矛盾，或连续三轮出现相同前台 Bash 调用及结果（每轮 1 至 4 次调用）时，才在下一次请求中补充一句提示；模型始终自主决定是否继续或重跑。
- 直接使用 `edit` 修改文件时，工具回复本身已告知改动，不再重复刷屏失效提醒；上下文压缩或子任务交接时可附带最近检查摘要。
- 状态语义：
  - **Current**：在观察范围内没有发现后续变化（不代表测试覆盖率）。
  - **Stale**：检查命令直接列出的已有文件发生了变化，或执行了文件撤销。
  - **Unknown**：无法判断适用性（如其他文件变化、检查期间文件变化、目录超出观察范围、后台运行或扫描不完整）。

在已识别的检查前后比较会话工作目录文件元数据：每次最多检查 8192 个条目，扫描预算 80 毫秒，跳过 `.git`、`target`、`node_modules`、`.venv`、`__pycache__` 和 `.pytest_cache`，不跟随符号链接。设置 `PI_GAP_EVIDENCE=0` 可关闭证据跟踪。

`cargo fmt --check && cargo test` 这类纯 `&&` 链按退出码判断：退出码为 0 说明每一步均成功，其中检查记为通过；退出码非 0 时只有每一步都是检查才记为失败，否则记为 unknown。含管道、`;`、`||`、子 shell、`exit` 或中途 `cd` 时，结合 Bash `PIPESTATUS` 准确识别被管道掩盖的失败步骤，无明确结论时保守记为 unknown。

## 无人值守与异常恢复

> **安全提示**：`gap-harness` 不设交互式权限确认，模型可直接读写文件系统并执行 Shell 命令。无人值守运行建议放进容器或专用受限账户中，避免影响宿主机其他文件。

所有环境变量与配置文件见 [docs/configuration.md](docs/configuration.md)。

在项目目录里用 `--supervise` 启动无头任务。建议每个新任务使用独立会话 ID，也可以省略 `--session` 让程序生成 ID 并打印到 stderr。

```bash
gap-harness --supervise --session overnight-01 -p "运行项目测试，修复失败项并验证结果"
```

监督模式下，`--timeout` 覆盖整个任务，包含重启和退避等待。`--max-requests` 限制单轮逻辑请求数，恢复时沿用已消耗的额度。一次逻辑请求中的网络重试不另占该额度，实际 HTTP 请求数可能更高。

监督进程只在工作进程发生可恢复的通信中断、崩溃或被强杀时尝试续跑。是否继续看会话日志里有没有新的模型输出或工具结果，有进展就重新计算次数：

- 连续崩溃且没有进展时，最多重启 3 次。
- 通信中断时按 2 秒到 300 秒退避，没有进展的累计等待默认上限为 7200 秒，可用 `GAP_SUPERVISE_OUTAGE_SECS` 调整。设为 0 时最多续跑 3 次。
- 单次监督总共最多重启 50 次。
- 设置 `GAP_SUPERVISE_STALL_SECS`（默认关闭）后，一轮任务超过该秒数没有新的模型输出或工具结果时，会重启工作进程。取值要大于最长的单条命令。等待闹钟或后台任务不算停滞。

监督进程忽略终端挂断（SIGHUP）。收到 SIGTERM 时会转发给工作进程，等它退出后以 75 结束，之后可用 `--recover` 续跑。正常完成、用户取消、永久错误和单轮预算耗尽都会停止。默认 TUI 和普通 `-p` 仍在单进程运行。

自动化实验可以直接记录监督模式的事件流。每行一个 JSON 对象，诊断日志走 stderr。

```bash
gap-harness --supervise --json --session overnight-02 -p "修复测试并验证" > events.jsonl
```

- `session` 只输出一次。保留每次请求的 `usage`、`compaction_usage`、`execution_timing` 和工具事件。网络错误可能先产生 `error`，请以最终 `done` 和退出码判断结果。
- 工作进程需要恢复时，发送带 `source: "supervisor"`、`attempt` 和 `delayMs` 的 `retry`。丢弃当前未提交的临时文本，保留历史指标。无需重新提交提示词。
- 单轮任务只输出一次 `done`。恢复后的 `usage` 汇总本次启动以来各工作进程已上报的用量，`telemetry.wall_s` 包含退避时间。若工作进程崩溃导致统计可能不完整，`done.supervisor.metricsIncomplete` 为 true。未上报的用量无法补算。
- 只要最终结果可加 `--result-only`。`--stay` 每个完成的回合单独输出 `done`，不能与 `--result-only` 合用。

会话 JSONL 记录执行状态、模型、工具调用和已返回的结果。若整台机器或监督进程退出，重新进入项目目录后可以运行以下命令。会话不能被其他进程占用。未指定 `-P` 和 `-m` 时自动使用中断前的模型。

```bash
gap-harness --recover --session overnight-01
```

只有最后一次运行处于 `running` 或 `interrupted` 时才能恢复。如果崩溃前已保存最终答复，则直接输出该答复，不再请求模型。恢复时，缺少返回值的工具调用标为结果未知，交给模型核实现状，框架不会自动重放这些工具。在 Linux 上，恢复前会先停止该次未返回的前台命令遗留的进程（按环境变量 `GAP_TOOL_CALL` 精确匹配），已返回结果的命令所启动的进程不受影响。主动清空环境变量的进程不在此范围内。外部副作用可能已经发生，不能保证恰好执行一次。旧会话仍可用 `--session` 打开。系统重启后不会自动启动服务。

恢复提示仅在恢复请求中临时发送，不计入用户消息或另开任务。上下文降级时会保留本轮用户要求。恢复时依据已保存的工具结果重建证据，不会为此重新执行命令。中断前通过的检查如无法确认工作区连续性，会标注为 `Unknown`。

| 无头退出码 | JSON 终态 | 含义 |
|---|---|---|
| 0 | completed | 收到了完整的最终答复 |
| 1 | failed | 运行失败，需检查错误 |
| 3 | budget_exhausted | `GAP_MAX_TURN_TOOL_CALLS`（单轮工具调用上限，默认不限）耗尽，最后一次请求关闭工具，仅允许报告 |
| 75 | interrupted | 通信重试耗尽或收到 SIGTERM，可尝试恢复 |
| 130 | cancelled | 用户主动取消 |

同一模型步骤连续出现同类建连失败，且每次耗时不超过 2 秒（Windows 连接被拒绝时为 3 秒）时，默认额外重试 3 次，第四次失败后中断。用 `GAP_FAST_CONNECT_RETRIES` 调整，设为与 `GAP_NETWORK_RETRIES` 相同即可恢复原有预算。超时、HTTP 限流和流式中断沿用原策略。

`done.telemetry.request_spans` 和会话运行记录按完成顺序保存主代理和子代理的逻辑请求。每条记录含进程本轮内的起始偏移、耗时和首个文本、思考或工具参数片段的等待时间（`ttft_ms`，含重试等待，无片段时可用工具就绪事件）。`reasoning_tokens` 取自服务端用量，缺失为 `null`。`transport` 记录最后使用的 `ws` 或 `sse`。`ws_delta` 表示最后的 WebSocket 请求是否携带 `previous_response_id` 发送增量，其他传输为 `null`。它与输入缓存命中率分别统计。

每个完成的模型请求默认在 `request_spans[].network` 中记录以下毫秒数（详见 [docs/execution-timing.zh-CN.md](docs/execution-timing.zh-CN.md)）：

| 字段 | 计时范围 |
|---|---|
| `failed_attempt_ms` | 所有失败尝试的耗时之和，不含退避 |
| `backoff_ms` | 已实际完成的重试等待之和 |
| `success_ttft_ms` | 从最后一次成功尝试开始到首个文本、思考或工具事件，包含该次建连和服务端等待 |
| `generation_ms` | 从成功尝试的首事件到流结束并通过校验，包含传输和客户端处理 |
| `connect_ms` | 各次新连接在 TLS 前的耗时之和，含 DNS、TCP 和可能的代理隧道建立 |
| `tls_ms` | 从构造首个 ClientHello 到连接器返回或中止的耗时之和，含未完成的握手 |

`attempts[]` 按顺序记录每次尝试的 `duration_ms`、`first_event_ms`、`error`、`backoff_ms` 和 `connections[]`。Codex 事件级详细计时默认关闭，设 `GAP_CODEX_TIMING=1` 开启详细计时，设 `GAP_CODEX_PING=1` 同时开启 WebSocket Ping 采样。

流式文字为临时显示。收到 `retry` 事件时丢弃本次失败请求的临时内容。`--json` 的 `done` 事件中，`text` 是最后一次工具调用之后的最终答复，`usage` 是本轮累计用量。只有完整响应中通过校验的整批工具调用才会开始执行。各提供商共用网络恢复逻辑：默认最多额外重试 6 次（`GAP_NETWORK_RETRIES`，0–30），退避带随机抖动（上限 60 秒），尊重服务端 `Retry-After`（上限 900 秒，可用 `GAP_RETRY_AFTER_MAX_SECS` 调整）；模型流默认闲置 180 秒触发恢复（`GAP_STREAM_IDLE_SECS`，1–3600 秒）；永久配额错误不会自动重试。

正常请求完整保留活动历史中的工具结果和图片，不做局部裁剪。达到压缩阈值时，每轮至多主动生成一次摘要，之后只有窗口承压且新增内容和可移出前缀均足够大时才再次生成摘要；仅当服务端因上下文过长拒绝请求时才临时缩减重试内容，不修改会话日志。压缩保留至少最近 6 条消息并对齐到完整的工具调用边界，同时从本轮日志恢复最近的实际读取行范围及原文引用，保留未完成的 `update_plan` 并在必要时补全可解引用的 `history_ref`。`GAP_AUTO_COMPACT=0` 关闭自动压缩，`GAP_AUTO_COMPACT_TOKENS` 指定触发阈值，`GAP_COMPACTION_MODEL` 指定压缩模型。

**缓存观测（可选，默认关闭）**。在项目根目录执行以下命令，第二步仅用 Python 标准库读取本地文件：

```bash
GAP_CACHE_TRACE=1 gap-harness --supervise --json -p "检查项目并运行测试" > events.jsonl
python3 evals/cache_report.py events.jsonl
```

开启后，`done.telemetry.cache_trace` 和会话 JSONL 的运行记录按逻辑请求保存前缀稳定性（`stable_request_pct`）、缓存覆盖率（`stable_previous_input_coverage_pct`）与变更归因（`changes`），不写入消息正文或指纹内容。

**显式用户约束（可选）**。在请求第一行起连续写 `@constraint 有效期 范围 键 值`，随后另起一行写任务。例如：

```text
@constraint session all language 中文
@constraint turn root language 英文
@constraint session worker tests 修改后运行相关测试
审核解析器，并委派实现。
```

本轮主助手使用英文，子代理仍使用中文；下一轮主助手恢复中文。范围可选 `root`、`worker`、`explore`、`all`。同名键先选具体角色，再在同一范围内选 `turn` 而非 `session`，同一位置最后写入的值生效。值 `-` 仅清除对应位置，后面仍需附任务。`turn` 覆盖插话和同轮崩溃续接，下一轮失效；内置子代理在委派时取得快照；`session` 随本会话日志保留，压缩或重启不清除。键长 1–48 ASCII 字符，值为 1–512 字符单行文本，最多 32 个有效位置、合计不超过 3,000 字符。生效值仅作为用户级上下文，不替代工具权限控制。

## 文件撤销

在 TUI 输入 `/undo`，或在空输入框连按两次 `Esc`，可选择当前运行实例中由 `write` / `edit` 修改的文件。使用 `/undo list` 查看记录。覆盖已有文件时，原文件最大为 2 MiB，超过限制仍会写入但跳过快照。文件被外部修改后默认拒绝覆盖（除非传 `--force` / `force: true`）。

记录仅存于内存：重启或重新打开会话后旧记录不可用；撤销不修改对话历史，也不覆盖 Shell、后台任务、其他代理或外部服务产生的改动。批量修改前请保留 Git 提交或单独备份。

`gap-harness --prune` 清理过期的已结束后台任务日志。

## 减少工具往返

大型前台 Bash 输出包含大量重复行时，模型会收到带省略提示的样例。同一轮中再次出现完全相同的大段输出时，模型会收到历史引用。命令照常执行，终端和会话日志保留原有输出。被省略行的数值可能不同，需核对全部数据时用 `history_ref` 按模式检索，或调用 Bash 时传 `fullOutput:true` 跳过采样。原有截断和归档上限仍适用。执行失败、识别为验证的命令、带标准错误的输出和统一差异补丁沿用原有展示方式。

`write` 每次新建或重写一个 UTF-8 文件。Codex 默认使用 Raw Write，设 `GAP_RAW_WRITE=0` 可切换到其他 Provider 使用的 JSON 格式（`path`、`content`）。确需整份重写小文件（原文件不超过 120 行且不超过 16 KiB，或本会话新建且不超过 400 行 / 16 KiB）时，先用 `read` 一次完整读取当前版本（子代理通过 `ContextBroker` 预加载的完整小文件首轮即满足条件），再提供非空白正文。写入后需要验证时另用 `bash`。`write` 和 `edit` 分开执行，不提供跨工具的原子性。

脚本批量生成修改时，可在本地保存 UTF-8 JSON 数组，例如 `[{"path":"a","before":"旧全文","after":"新全文"}]`，再调用 `edit({"patchFile":"changes.json"})` 直接处理清单中的 1 至 20 个工作区文件。可加 `"files":[{"path":"a"}]` 选取子集。整批核对原文后保留原有 BOM 和统一的 LF 或 CRLF。混合换行请用普通编辑。

加 `dryRun:true` 可预览分组样例和只出现一次的改动。分组时忽略连续数字的具体取值，核对费率等精确值时请用 `history_ref` 查看详情。用预览 ID 和 `dryRun:false` 重试即可应用，清单或目标文件变化后需重新预览。大批量编辑成功后，模型收到摘要。即使验证状态为 `unknown`，仍保留该状态及验证输出。

生成的报告可用 `write({"path":"report.json","sourceFile":"out.json"})` 直接导入新文件。Codex Raw Write 首行写 `*** Import: report.json`，第二行写源路径。导入不会授予行号编辑所需的阅读记录。

`edit` 可用 `edits` 局部修改已有文件，顶层和批量条目均不接受 `content`。一次可用 `files` 处理最多 20 个不同文件，整批先校验再逐个落盘。顶层 `verify` 可在全部写入成功后执行一次前台命令，超时秒数用 `verify_timeout_sec` 指定；验证失败保留改动。使用 Bash 时，内联验证默认启用 `pipefail`（为避免 `head` 提前关闭管道导致上游收到 SIGPIPE，可用 `sed -n '1,22p'` 限制显示行数）。`dryRun` 不能和验证同时使用。设置 `GAP_DISABLE_SUBAGENTS=1` 可禁用子代理。

预览或操作校验失败时，`edit` 可返回草稿 ID。同一次用户请求内，若提示已定位单个失败操作，直接调用 `edit`，例如 `{"retry":"<id>","oldText":"正确原文"}`，其余字段自动复用。也可重新提交完整编辑。多处修正仍可使用 `{"retry":"<id>","fixes":[{"file":2,"op":3,"endLine":42}]}`，不要与直接修正字段混用。文件和操作编号从 1 开始，下一个操作编号可追加新操作，其余参数从会话记录复用。若草稿中多了拼错的字段，可用 `{"file":2,"op":3,"removeField":".newText"}` 只删除该字段并保留原 `newText`。正式应用预览要显式传 `dryRun:false`，整批重新校验后落盘；预览后若文件发生变化需重新提交编辑。普通编辑重试需要单独提交，后续编辑或 shell 调用会使普通草稿失效。多个独立的 `patchFile` 预览可以在写入报告后一起提交，每个重试分别传原预览 ID 和 `dryRun:false`。各份清单依次执行并独立核对原文，后续清单失败时保留已完成的修改。

`edits` 每项必须传入字符串 `newText`（空字符串表示删除）。`oldText`（可配 `nearLine`）和行号定位二选一，同一批操作均针对原始文件定位。默认优先精确整行；指定 `nearLine` 时按起始行距离选取唯一最近字面匹配；容错仅限行尾空白与统一缩进前缀并会标明调整；`replaceAll` 从左到右无重叠字面替换。

单行扩展为多行时，建议 `oldText` 和 `newText` 都写全原始缩进，尤其是新增嵌套层级时。若单行 `oldText` 只省略了行首缩进、`newText` 首行顶格且其余非空行都已带有该缩进，工具只给首行补齐缩进；否则仍按整个块统一调整。大段 diff 和错误提示归档后可通过 `history_ref` 分页回查。

查看模块布局时直接调用 `repo_map`，传入文件或目录的 `path` 可查看声明与行号。内置词法扫描器支持 Rust、Python、TS、JS、Go、Java、C、C++、Ruby、PHP 和 Markdown 标题。查引用时用 `grep` 做文本搜索。

模型收到的工具定义中，`read` 只列出 `path`、`offset` 和 `limit`，可读取文本、图片或目录摘要。`grep` 的 `mode` 只列出 `matches`（默认）、`files` 和 `count`。

为兼容旧调用，运行时仍接受以下两种用法，模型收到的工具定义中已省略它们。

- `read(mode="outline")` 提取文件或目录中的声明与行号。单文件超过 512 KiB 或语言不受支持时，回退到逐行提取。
- `grep(mode="symbols", pattern="^run$")` 按声明名称查找并跳过调用点。单文件上限为 512 KiB，累计上限为 32 MiB。

`grep` 的引擎在 [`crates/gap-search`](crates/gap-search/README.md)：

- **语法**：支持环视、反向引用、原子组和占有量词。环视按线性时间执行，反向引用和原子组有步数上限，未能判定的行会注明。完全不是正则的文本（如 `foo(`）按字面搜索并注明。
- **跨行**：模式中写明 `\n`、`[\s\S]` 或 `(?s)` 时跨行匹配，兼容 CRLF。
- **超出 `limit`**：名额在文件之间轮流分配，并报告总命中数、未显示完的文件和标识符的定义位置。
- **归属**：命中不超过 20 处时，`path:N= 签名` 标出所在的定义，无法确定时省略。长行截取命中附近的内容。
- **未命中**：附带其他读法的结果，例如 `\|` 当作“或”、忽略大小写、代码被折行。
- **`glob`**：可用逗号分隔多个模式，`!` 开头表示排除，含目录的模式也可以从工作目录写起。

`grep` 可传 `after: 15` 直接查看命中行后的 15 行（每处最多 40 行，与 `context` 取较大值，整次搜索最多额外展示 120 行）。按行编辑仍需用 `read` 获取最新内容。

比较同等验收标准下成功任务的 `telemetry.parent_requests`；用 `parent_solo_requests / parent_tool_requests` 看单工具轮次占比，用 `parent_tool_calls` 看工具调用总量。

## 并行子 Agent

原生 `subagent` 支持 1–12 个并发或带依赖关系（`depends_on`）的进程内子代理，提供只读探索（`explore`）和可写工作（`worker`）两种模式，以及同步（`run`）和异步后台（`start`/`status`/`wait`/`cancel`）调用。传 `auto_context: false` 可关闭自动选取文件，仍可用 `context_files` 显式提供；预加载的完整小文件会同步写入子代理视图，首轮可直接整文件编辑。独立写入可使用 Git worktree 隔离并在 `auto_merge` 后执行 `verify`。子代理不启用父级 `GapGate` 门控并拥有独立的文件撤销栈。

默认开启的 `auto_context` 还会按子任务关键词，从本轮主代理近期成功的 Bash 输出中选取数字统计（最多 16 条，共 1,600 字节）。每条附来源 ID，使用前应核实。独立 worktree 或不同工作目录不会继承这些统计。传 `auto_context: false` 可同时关闭统计继承和自动文件选择，显式 `context_files` 仍有效。

以下示例说明如何通过 CLI 从外部编排多个独立进程（多个子 Agent 需要写文件时，让它们各用一个 `git worktree`）：

```bash
(
out=$(mktemp -d) || exit 1
echo "结果与诊断保存在 $out" >&2
git worktree add -q ../wt-a -b task-a || exit 1
git worktree add -q ../wt-b -b task-b || exit 1
gap-harness -C ../wt-a --session task-a --json --result-only -p "完成任务 A，验证后提交到当前分支" 2>"$out/a.err" >"$out/a" &
a=$!
gap-harness -C ../wt-b --session task-b --json --result-only -p "完成任务 B，验证后提交到当前分支" 2>"$out/b.err" >"$out/b" &
b=$!
ra=0 rb=0
wait "$a" || ra=$?
wait "$b" || rb=$?
echo "task-a=$ra task-b=$rb" >&2
jq -en --slurpfile a "$out/a" --slurpfile b "$out/b" '
  def result($id):
    if length == 1 and .[0].type == "done" and .[0].sessionId == $id
    then .[0] | {sessionId, status, text, usage, error}
    else error("Missing or invalid result for " + $id) end;
  [($a | result("task-a")), ($b | result("task-b"))] as $results
  | $results, (if all($results[]; .status == "completed") then empty else error("Task failed") end)
' || exit 1
(( ra == 0 && rb == 0 ))
)
```

```bash
# 检查结果并合并后清理
git worktree remove ../wt-a && git worktree remove ../wt-b
```

- **单轮结果**：`--json --result-only` 配合 `-p` 或 `--recover` 使用，不能与 `--stay` 同用。正常结束时 stdout 只有一条 `done`，包含 `sessionId`、`status`、答复 `text` 和累计 `usage`。启动或恢复失败时返回非零退出码和带 `error` 的失败结果，参数用法错误返回 2。父进程应同时检查退出码和结果。
- **工具内调用**：Shell 工具会设置 `GAP_HARNESS_EXE` 指向当前程序。Bash 可用 `"$GAP_HARNESS_EXE"`，PowerShell 用 `& $env:GAP_HARNESS_EXE`，CMD 用 `"%GAP_HARNESS_EXE%"`。
- **用量**：`done.usage` 包含 `requests`、`inputTokens`、`outputTokens`、`cachedTokens`，统计本轮主代理、自动压缩与进程内子代理的总用量（不含失败请求和外部独立子进程）；当本轮调用了子代理时，还会附带 `parent` 与 `subagents` 拆分字段。逐请求的 JSON `usage` 事件还包含 `cachedTokensReported`，为 `false` 时表示服务端未回报缓存量。
- **取消**：中止父 Agent 或命令超时，会逐层停止子 Agent 及其前台命令，每深一层等待时间减半。被停止的子会话可用 `-C <目录> --session <id> --recover` 续跑。需要随本轮取消的后台子 Agent 可配合下文的 `lifecycle: "linked"`。
- **耗时**：前台 `bash` 默认 120 秒（依赖安装默认 600 秒、下载/克隆默认 1200 秒），单条最长 1200 秒；更长的子任务请放进 `bg_task`。

## 后台任务

短命令直接用 `bash`。省略 `background` 或设为 `false` 时命令在前台等待，忽略 `lifecycle`。耗时构建、服务或可与其他工作并行的命令可以用 `bash` 并设 `background: true`（等同于 `bg_task` 的 `start`，直接传命令本身，不要在末尾加 `&`）。用 `bg_task` 的 `status`、`wait`、`extend` 或 `cancel` 操作任务，可用完整 ID 或至少 8 位唯一前缀，忘记 ID 时用 `list` 查询。

主代理一批调用中的最后一条 `bash` 如果是能识别的检查、构建、安装、下载、`curl` 或 `gh` 命令，默认等待 10 秒。仍在运行时会返回关联任务 ID 和已有输出，可用 `bg_task` 查询、等待或取消，不要重复启动。自动转交的检查合并标准输出和错误流，保留原超时上限。设置 `yield_ms: 0` 可保持同步等待。超时不超过 10 秒的检查和 `edit.verify` 始终同步执行。

相同会话重新打开后仍可通过任务 ID 查询。`bg_task` 的 `start` 和 `bash` 的 `background: true` 都接受 `lifecycle`：

- `detached`（默认）独立运行，取消父会话本轮不会停止任务。
- `linked` 随启动它的那一轮取消。前台命令超时、上级任务超时或被取消时，也会停止沿途相连的后台任务；中间有一层 `detached` 就会切断上层取消信号。可在所属会话用 `/jobs cancel <id>` 单独停止。
- 正常结束对话、取消后续轮次、进程崩溃都不会主动取消之前的任务；崩溃后用 `--recover` 恢复原轮次再取消，仍能停止该轮的 `linked` 任务。

Windows 上，嵌套后台 worker 会显式脱离前台命令的 Job Object，再单独管理自己的命令树，确保普通命令取消时不会残留。

| action | 参数与行为 |
|---|---|
| start | 指定 command，可选 cwd、timeout、hard_timeout 和 lifecycle。默认 24 小时，最长 7 天，受硬上限约束 |
| list | 查看本会话的任务。列出最近 30 个，仍在运行的始终列出 |
| status | 指定 id，查看状态、退出码、总输出字节数、末尾约 24 KB 输出，以及完整日志的路径 |
| extend | 指定 id 和更大的 timeout（从原启动时刻算起的总秒数）。仅可在运行期间、到期前延长，不重启进程 |
| wait | 指定 id，默认等待 30 秒，最多 600 秒。等待超时不会杀掉任务 |
| cancel | 指定 id。Linux/WSL 先向进程组发送 SIGTERM，1.5 秒内未退出再强制结束。Windows 直接终止任务所属的进程树 |

启动时用 `hard_timeout` 指定用户要求的秒数上限，也可以在启动 Gap 前设置 `GAP_BG_TASK_MAX_SECS` 限制新建后台任务，两者取较小值（1–604800 秒）。`status` 对运行中的任务按需采样约 200 毫秒，返回 `elapsed_seconds`、`quiet_seconds` 和 `activity`（CPU 以单核 100% 计；连续五分钟无新输出标为 `quiet`）。面板刷新、`list` 和 `wait` 不做此采样。

其余等待条件或远程执行直接写在命令里即可：

```bash
# 等待条件成立。timeout 防止单次检查卡住
until timeout 60 curl -fs https://example.com/health | jq -e '.state == "ok"'; do sleep 30; done
# 远程执行。取消时只停止本机的 ssh 进程
ssh -o BatchMode=yes host 'make test'
```

全部输出实时写入任务目录的 `output.log`（单任务上限 256 MB，默认保留 7 天，可用 `GAP_JOB_RETENTION_DAYS` 调整）。Agent 尚未看到任务终态时，任务结束会在 TUI 空闲或无头 `--stay` 模式下自动唤醒。

TUI 默认在输入框上方显示后台任务预览条，逐次按 `F2` 在「打开详情 → 隐藏全部 → 显示预览条 → 隐藏预览条」之间切换；输入 `/jobs`（空输入框按 `←`）也可直接打开详情。宽屏采用「左侧任务列表 + 右侧详情与实时日志」布局，支持 `←`/`→`/`Tab` 切任务、`↑`/`↓`/滚轮翻看、`f` 跟随、双击 `x` 取消、`d`/`D` 清理已结束任务、`j` 切原始 JSON、`Esc` 关闭保留草稿。

前台 Bash 默认 120 秒（安装 600 秒、下载/克隆 1200 秒），最长 1200 秒，有界缓冲保留首尾输出，超时或中止时返回已产生的输出。

## 定时闹钟

Agent 可用 `schedule` 工具给自己设闹钟，到点后继续工作，不需要用户在场（例如“每半小时检查一次部署，检查 6 次”或“15:30 提醒我开会”）。

| 参数 | 说明 |
|---|---|
| in | 多久以后，如 `90s`、`20m`、`2h`、`1d` |
| at | 本地时间 `15:30`（下一次出现）、`2026-01-31 15:30`，或带时区的 RFC 3339 时间 |
| every | 重复间隔，至少 60 秒。按天或按周重复时保持钟面时间不变 |
| times | 重复次数。不填则一直重复到取消，每次都会消耗一次或多次模型调用 |

- 在 TUI 中输入 `/schedule` 查看闹钟，`/schedule cancel <id|all>` 取消（运行中也可使用）。
- 仅打开着该会话的进程会响铃（TUI 或无头 `--stay`），无系统级守护进程；关闭期间错过的闹钟在下次打开时补响一次；每会话最多 50 个闹钟。

```bash
# 设好闹钟后留下等待
gap-harness --supervise --stay --session watch-01 -p "每小时检查一次 CI，失败就分析原因，共 8 次"

# 只等待已有会话的闹钟，不发送新消息，也不续跑以前中断的任务
gap-harness --stay --session watch-01
```

## 构建与安装

源码构建要求 Rust 1.91.0 或更高版本。CI 检查声明的最低版本，在 macOS 上编译并运行测试，并使用 `cargo audit` 审计 Cargo.lock。发布包目前覆盖 Linux 和 Windows。

Linux（x86_64 / aarch64，glibc 2.36 及以上）可直接从 [Releases](https://github.com/bjstan1979/gap-harness/releases) 下载预编译单二进制，放进 `PATH` 即可运行。

从源码构建（纯 Rust 依赖，无需 C 语法解析器编译）：

```bash
cargo build --release --locked
ln -sf "$(pwd)/target/release/gap-harness" ~/.local/bin/gap-harness
```

### Windows 使用说明

GNU 和 MSVC 版均可单文件分发（约 15–16 MB）。将 `.exe` 放在可写目录中运行，程序会在 `.exe` 旁创建 `.gap-harness`，从其他项目目录启动或使用 `-C` 也不会改变配置位置。

- 首次使用可输入 `/login codex` 或 `/login codebuddy`，也可参考 `providers.example.json` 编辑 `providers.json`。个人偏好写进 `user.md`，未修改的示例不会发送给模型。
- 更新时替换 `.exe`，自己迁移时移动整个文件夹；发给同事时只发 `.exe`，避免带上凭据和会话。
- 随身携带的技能放入 `.exe` 旁的 `.gap-harness\skills\<技能目录>\SKILL.md`，用 `/tools` 查看。系统提示词仅列出目录和名称，正文按需通过 `skill` 加载，项目同名技能优先。
- 旧版 `%USERPROFILE%\.gap-harness` 保留在原处不自动复制；如需沿用，可在 PowerShell 中设置 `$env:GAP_HOME = $env:USERPROFILE` 后启动。
- **Shell 选择**：Windows 默认自动探测 Git Bash / PowerShell / cmd；可通过 `GAP_WINDOWS_SHELL=git-bash|powershell|cmd` 固定，或用 `GAP_GIT_BASH`、`GAP_POWERSHELL` 指定可执行文件路径。详见 [docs/configuration.md](docs/configuration.md)。

## 可选的 MCP 访问

Gap 内置 MCP 客户端，支持 stdio 和 HTTP，默认读取 `~/.gap-harness/connections.json`（可用 `GAP_CONNECTIONS_PATH` 指定），仅配置可信服务。Agent 用 `tool_search` 加载 `mcp_search` 和 `mcp_call`（成对自动挂载），默认匹配不超过 6 项展示完整 schema，支持单次最多 8 个顺序批量调用。配置文件修改后下次调用即生效；个别条目写错时只跳过该条，并在工具结果中说明。取消进行中的 stdio 调用会结束该服务进程，下次调用自动重新启动。

也可以单独安装 [MCPorter](https://github.com/openclaw/mcporter)（`npm install -g mcporter`），检测到可执行文件时 `<environment>` 会提示用法，Agent 通过 `bash` 按需调用。

## 常用命令

```bash
# 启动交互式 TUI
gap-harness

# 续接当前目录最近会话，或指定会话 ID（支持前缀）
gap-harness -c
gap-harness --session <session_id>

# 设定长期目标并启动
gap-harness --gap-goal "完成模块重构并确保全部单测通过"

# 无头单次执行 + NDJSON 事件流
gap-harness -P codebuddy -m hy4flash-free --session worker-1 --json -p "检查当前目录并运行测试"

# 作为 ACP JSON-RPC 2.0 stdio 服务端运行
gap-harness --acp

# 登录（独立写入 ~/.gap-harness/auth.json）或查看模型列表
gap-harness --login codex
gap-harness --login codex-device
gap-harness --login codebuddy
gap-harness -P codex --list-models
gap-harness -P codebuddy --list-models
```

也可以直接带首条消息启动界面，或从标准输入读取无头任务：

```bash
gap-harness "看看这个项目的测试为什么失败"
git diff | gap-harness -p -
```

### TUI 交互

- **工具调用与思考块**：标题展示可读动作（命令、文件与行号、增删行数），运行中实时显示输出，完成后自动折叠为一行，出错保留原因。点击单条可展开/折叠，`Ctrl+O` 展开全部工具，`Ctrl+T` 切换思考过程。
- **鼠标选择复制**：对话区或输入框内拖选即自动复制（Windows 原生版直接写入系统剪贴板）。
- **撤销文件修改**：空输入框连按两次 `Esc`，或输入 `/undo`。
- **中断后继续**：网络中断后输入 `/continue` 从最后完成步骤继续；按 `Esc` 停下时已显示的半截回复会保留给模型。
- **输入与排队**：`@` 补全工作区文件，`!命令` 本地执行并把结果给模型，`Ctrl+R` 搜历史，`Ctrl+G` 用 `$EDITOR` 编辑，`Ctrl+J` 或行尾 `\` 加回车换行；支持常用 Readline 编辑键；运行中 `Enter` 入队、`Alt+M` 立即插话、`Alt+↑` 取出重编辑、`Alt+X` 清空队列；10 行以上粘贴自动折叠并在发送时还原。
- **历史与提醒**：输入历史按工作目录存于 `~/.gap-harness/input-history.jsonl`（权限 `0600`）；终端失焦或长任务结束离开超过 30 秒时发送提示音与 OSC 9 通知（设 `GAP_NOTIFY=0` 关闭）。
- **可选插件**：交互式主会话支持 `turn.completed` 外部进程与可选输出过滤，默认关闭，见 [plugins/README.md](plugins/README.md)。
- **安全显示**：命令输出和文件中的终端控制序列会被剥离，避免干扰终端状态。

### TUI / ACP 内置斜杠命令

- `/continue`、`/diff`（未提交改动）、`/copy`（复制上一条回复）、`/theme [system|tokyo-night|vesper|gruvbox-dark]`（实时预览并保存到 `~/.gap-harness/theme.json`），以上仅 TUI 可用
- `/tools`（查看两层工具面实时状态、MCP/脚本/本地技能）、`/plugin`（管理交互式插件）、`/subagent-model`（配置 explore / worker / fast 子代理模型）、`/schedule [cancel <id|all>]`、`/jobs [<id>|cancel <id>|clear [id]]`，仅 TUI 可用
- `/clear` 等同 `/new`，`/status` 等同 `/session`
- `/gap [status | <goal|file> | clear]`：查看、设置或清除长期目标；设置长期目标后，主 Agent 在准备交付时会对照目标与最新证据做一次复核，可继续调用工具、修订答复或原样批准完整草稿
- `/undo [list|N|路径|--force]`：撤销当前运行实例的 `write` / `edit` 文件改动
- `/compact [focus]` 与 `/compact-model [id|status|clear]`：手动压缩或配置独立压缩模型（失败自动回退当前主模型）
- `/effort status` / `/effort [模型] 档位` / `Shift+Tab`：切换并保存思考档位（`~/.gap-harness/model-thinking-levels.json`，TUI/ACP/无头共用；Codex `default` 省略 `reasoning`，支持账号目录中的 `ultra`/`persistent`）
- `/resume [id]`：交互式会话选择器（`Tab` 切当前/全部工作区，连续两次 `Delete` 永久删除）或按 ID/前缀续接
- `/session`、`/hotkeys`、`F2`（后台任务视图循环）、`F3`（切换 Subagents 面板）、`Ctrl+D`（直接退出）、`Ctrl+U`/`Ctrl+F`（半页滚动）
- `/model [id]`（`Ctrl+L` 打开）、`/provider <codebuddy|codex|custom>`、`/login`、`/new`、`/quit`

### 自定义端点

在 `~/.gap-harness/providers.json`（可用 `GAP_PROVIDERS_PATH` 指定路径）中添加端点：

```json
{
  "providers": {
    "myapi": {
      "base_url": "https://api.example.com/v1",
      "api_key_env": "MYAPI_KEY",
      "models": [
        { "id": "some-model", "context_window": 128000, "efforts": ["off", "low", "high"] }
      ]
    }
  }
}
```

默认使用 OpenAI Chat Completions。接入 Anthropic Messages 时，在端点的 `base_url` 同级添加 `"protocol": "anthropic"`，地址可填写服务根地址或以 `/v1` 结尾。官方端点默认开启自动提示词缓存，第三方端点可用 `prompt_caching` 开启。使用模型别名时可通过 `thinking_mode` 指定思考模式。

之后 `/model` 会列出这些模型，选中即可切换；`Shift+Tab` 循环切换 `efforts` 档位；省略 `models` 时从端点的 `/models` 自动发现。命令行用法为 `gap-harness -P custom -m myapi/some-model`。详见 [docs/custom-providers.md](docs/custom-providers.md)。

### 设置默认模型

在 TUI 按 `Ctrl+L` 或输入 `/model` 打开模型列表：`Enter` 仅切换当前会话，`Ctrl+S` 同时保存为全局默认模型（`~/.gap-harness/default-model.json`），`Esc` 取消且保留草稿。启动优先级：`-P`/`-m` > 续接会话上次模型 > 默认模型 > 供应商默认回退。原 `Ctrl+L` 重绘移至 `F5`。

### 工作区与历史兼容

- `/resume` 默认只看当前目录，按 `Tab` 切换全部目录；删除只移除会话日志不删工作区文件，当前/占用中/有活跃后台任务的会话受保护不可删除。
- 完整 ID 优先于前缀；各并行任务使用独立会话并持有写锁；会话日志权限 `0600`（目录 `0700`）。
- 崩溃导致的尾部残行打开时会提示忽略并在首次写入时移至 `.torn-*` 备份；其他位置损坏行会拒绝载入并标出行号。

## 测试

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace

# 端到端与终端回归（需 Python 3、tmux 和 Git，使用临时 HOME）
cargo build --release --locked
python3 -B tests/smoke.py
python3 -B tests/evidence_live.py
python3 -B tests/cache_trace.py
python3 -B tests/session_tui.py
python3 -B tests/reliability.py
python3 -B tests/resilience.py --report
python3 -B tests/tui_ux.py --report
python3 -B tests/custom_provider.py
```

## 发布

用户可感知的改动随代码一起写入 [CHANGELOG.md](CHANGELOG.md) 的 `## [Unreleased]`，按新增、变更、修复、安全分类。**每次发布升一次版本，不是每个提交升一次**。纯文档调整通常无需记录或升版。

| 改动范围 | 升版参数 | 从 2.2.0 举例 |
|---|---|---|
| 兼容性修复 | `patch` | 2.2.1 |
| 向后兼容的新功能 | `minor` | 2.3.0 |
| 不兼容变更 | `major` | 3.0.0 |

1. 发布前用 Python 3.11+ 运行 `python3 scripts/release.py bump patch`（按上表选择参数，混合变更取最高级别）。脚本同步根包版本、`Cargo.lock` 和带日期的变更日志，保留空的 `Unreleased`。不会自动提交、打标签或推送。
2. 检查差异并运行上面的测试，用 `python3 scripts/release.py check vX.Y.Z` 校验，`python3 scripts/release.py notes vX.Y.Z` 预览发布说明。把 `X.Y.Z` 换成目标版本。提交并推送升版改动。
3. CI 通过后，在该提交执行 `git tag -a vX.Y.Z -m "vX.Y.Z"`，再执行 `git push origin vX.Y.Z`。发布工作流校验标签、版本和日志，构建 Linux x86_64、Linux aarch64 和 Windows x86_64 安装包，附带更新日志，并用该版本的条目生成 GitHub Release 说明。

## 许可证

[MIT](LICENSE)
