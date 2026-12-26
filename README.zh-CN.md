# Gap Harness 2.0

[English](README.md) · [模型评测](evals/PLAN.md)

基于 `pi-gap` 认知纪律打造的独立极简 Rust Coding Agent Harness。遵循“强模型 + 薄框架（The Bitter Lesson）”原则，不堆砌工作流脚手架，只提供高确定性的工具面、客观证据自检与长程任务基础设施。

## 核心特性

- **原生 `pi-gap` 认识论护栏**：内建 `<goal>` 长期目标锚定、客观证据追踪（`EvidenceTracker` + 2s `git` 硬超时）与可选的交付前复核工具 `gap_review`（次数、时长、输出 token 三重预算熔断）。
- **品格底座与越界留痕**：在 `<pi_gap>` 原则中与认识论并列确立品格准则（对用户和后果负责、表里如一；仅当规则字面与初衷冲突且存在不可逆代价时允许最小必要外扩并当场如实披露）；事中对工作目录外写文件与 shell 执行做纯旁路自动留痕（绝不拦截执行、不改工具返回），并通过 `gap_review` 将模型声明的越界理由一并持久化到会话日志与 `PI_GAP_TRACE`。
- **原生工具与宿主机 CLI**。通过 `read`、`glob`、`grep` 定位文本和图片，`write`、`edit`、`undo` 处理文件，`bash`、`bg_task`、`schedule` 运行命令和定时任务，`subagent` 委派独立工作，`update_plan`、`gap_review` 和 `history_ref` 管理进度、证据和历史。每次新请求刷新环境信息。
- **独立凭据存储**：读写 `~/.gap-harness/auth.json`（可用 `GAP_AUTH_PATH` 指定路径，`0600` 原子写回 + 进程间文件锁 + 5 分钟预刷新），与 Pi 的凭据文件完全隔离，避免并发刷新单次有效的 OAuth refresh token 时互相冲突。Codex 模型目录与思考档位缓存仍会只读参考 `~/.pi/agent/`（存在时合并，不存在不影响运行）。
- **无权限确认（薄框架边界）**：模型可直接读写宿主机文件系统并执行命令，不会弹出逐条审批；**无人值守或执行不可信任务时，建议运行在容器或专用受限账户中**。
- **内置双 Provider + 自定义端点**：
  - `codebuddy`：Chat Completions SSE、IOA OAuth 轮询、动态请求头、401/403 刷新重试及 HTTP 400/11133 退避。
  - `codex`：Responses API SSE、PKCE / Device Code 登录、401/403 刷新重试与 429/5xx 退避（区分终态配额错误快速失败）。
  - `custom`：任意 OpenAI 兼容（Chat Completions）端点，在 `~/.gap-harness/providers.json` 中配置，见[自定义端点](#自定义-openai-兼容端点)。
- **长程任务基础设施**：
  - **高精度编辑**：4 级容错定位、内容哈希防陈旧写、原子多点编辑与紧凑编号 diff。
  - **三层上下文记忆**：确定性剪枝（stub 锁定，攒够约 20k token 才成批剪除，避免每步都让上游前缀缓存失效）+ 无损 `history_ref` 回查（工具输出、消息、调用参数、压缩摘要） + 按模型窗口动态触发的结构化压缩。
  - **文件撤销**。运行时保留最近 64 条可撤销的写入记录。详见[文件撤销](#文件撤销)。
- **多形态交互与 Agent 通讯层**：
  - **Ratatui TUI**：双行 Antigravity 风格 HUD（实时状态/模型/GAP 模式/Git 分支 + 彩色上下文进度条与缓存命中率）、Codex 风格排版与原生 Markdown/代码块/表格/Diff 渲染、对话区与输入框鼠标拖拽选中自动复制、斜杠命令实时补全浮窗、输入历史（`↑`/`↓`）、`Ctrl+D` 直接退出、双击 `Ctrl+C`（先清空输入再退出）、运行中消息排队（`Alt+M` 立即插话发送、`Alt+↑` 取出重编辑、`Alt+X` 清空队列）、交互式 `/resume` 会话选择器、`/theme` 实时主题切换、`/session` 信息面板与 `/hotkeys` 快捷键面板；退出非空会话自动打印 `gap-harness --session <id>` 续接命令。
  - **无头结构化模式（`--json` + `--session <id>`）**：按行输出 NDJSON 事件流，便于父 Agent 通过 `bash` 并发拉起子 Agent。
  - **ACP 服务端（`--acp`）**：独立 Agent Client Protocol（JSON-RPC 2.0 over stdio）外壳，支持 `initialize`、`session/new`、`session/load`、`session/resume`、`session/prompt`、`session/set_config_option`、`session/cancel`、`session/close`，可在编辑器中切换模型和思考强度，也可在提示中附带图片。
- **个人偏好外置（核心提示词保持内建）**：可选 `~/.gap-harness/user.md`（可用 `GAP_USER_PROFILE_PATH` 指定路径）存放称呼、语言/沟通风格等个人偏好，会话启动时冻结并以 `<user_preferences>` 隔离注入（上限 4,000 字符），不覆盖内置核心提示词与 `pi-gap` 规则。

## 测试证据时效性

`gap_review` 按本轮请求内的执行目录和检查命令，分别记录最近一次结果与适用状态。检查通过或失败后，后续修改不会抹去当时的结果。复核期间有变化时，工具返回会附带更新，由模型判断是否需要重测。运行中的插话视为同一任务的补充，已有证据保留，复核预算重新计算。不会自动执行命令或增加交付门槛。

- **Current** 表示在观察范围内没有发现后续变化，不能据此推断测试覆盖范围。
- **Stale** 表示检查命令直接列出的已有文件发生了变化，或执行了文件撤销。
- **Unknown** 表示无法判断适用性，例如其他文件变化、检查期间文件变化、文件撤销失败、目录超出观察范围或扫描不完整。

在已识别的检查前后、进入复核及复核期间的工具返回时，比较会话工作目录下的文件元数据。每次最多检查 8192 个条目，扫描预算为 80 毫秒。跳过 `.git`、`target`、`node_modules`、`.venv`、`__pycache__` 和 `.pytest_cache` 目录，不跟随符号链接。快照无法感知所有外部依赖、环境变量、两次采样间的短暂变化或最后一次采样后的修改。设置 `PI_GAP_EVIDENCE=0` 可关闭证据跟踪。

`cargo fmt --check && cargo test` 这类纯 `&&` 链按退出码判断：退出码为 0 说明每一步都成功，其中的检查记为通过。退出码非 0 时，只有每一步都是检查才记为失败，否则无法确定是哪一步出错，记为 unknown。含管道、`;`、`||`、子 shell、`exit` 或中途 `cd` 等写法时，退出码不足以证明检查通过，一律记为 unknown。

命令出错后，在同一目录原样重跑且不再报错，即视为该错误已解决。

| 变量 | 默认值 | 作用 |
|---|---|---|
| `PI_GAP_TOOL_BUDGET` | 60 | 复核阶段最多调用工具的次数 |
| `PI_GAP_REVIEW_MS` | 480000 | 复核阶段的时长上限（毫秒） |
| `PI_GAP_REVIEW_OUTPUT_TOKENS` | 64000 | 复核阶段的输出 token 上限 |
| `PI_GAP_TRACE` | 无 | 把复核的开始、结束与跳过记录追加到该文件（JSONL） |

## 无人值守与异常恢复

> **安全提示**：`gap-harness` 不设交互式权限确认，模型可直接读写文件系统并执行 Shell 命令。无人值守运行建议放进容器或专用受限账户中，避免影响宿主机其他文件。

所有环境变量与配置文件见 [docs/configuration.md](docs/configuration.md)。

在项目目录里用 `--supervise` 启动无头任务。建议每个新任务使用独立会话 ID，也可以省略 `--session` 让程序生成 ID 并打印到 stderr。

```bash
gap-harness --supervise --session overnight-01 -p "运行项目测试，修复失败项并验证结果"
```

监督进程只在工作进程发生可恢复的通信中断、崩溃或被强杀时尝试续跑。是否继续看会话日志里有没有新的模型输出或工具结果，有进展就重新计算次数：

- 连续崩溃且没有进展时，最多重启 3 次。
- 通信中断时按 2 秒到 300 秒退避，没有进展的累计等待默认上限为 7200 秒，可用 `GAP_SUPERVISE_OUTAGE_SECS` 调整。设为 0 时最多续跑 3 次。
- 单次监督总共最多重启 50 次。
- 设置 `GAP_SUPERVISE_STALL_SECS`（默认关闭）后，一轮任务超过该秒数没有新的模型输出或工具结果时，会重启工作进程。取值要大于最长的单条命令。等待闹钟或后台任务不算停滞。

监督进程忽略终端挂断（SIGHUP）。收到 SIGTERM 时会转发给工作进程，等它退出后以 75 结束，之后可用 `--recover` 续跑。正常完成、用户取消、永久错误和复核预算耗尽都会停止。监督模式不与 `--json` 混用。默认 TUI 和普通 `-p` 仍在单进程运行。

会话 JSONL 记录执行状态、模型、工具调用和已返回的结果。若整台机器或监督进程退出，重新进入项目目录后可以运行以下命令。会话不能被其他进程占用。未指定 `-P` 和 `-m` 时自动使用中断前的模型。

```bash
gap-harness --recover --session overnight-01
```

只有最后一次运行处于 `running` 或 `interrupted` 时才能恢复。如果崩溃前已保存最终答复，则直接输出该答复，不再请求模型。恢复时，缺少返回值的工具调用标为结果未知，交给模型核实现状，框架不会自动重放这些工具。在 Linux 上，恢复前会先停止该次未返回的前台命令遗留的进程（按环境变量 `GAP_TOOL_CALL` 精确匹配），已返回结果的命令所启动的进程不受影响。主动清空环境变量的进程不在此范围内。外部副作用可能已经发生，不能保证恰好执行一次。旧会话仍可用 `--session` 打开。系统重启后不会自动启动服务。

恢复提示仅在恢复请求中临时发送，不计入用户消息或另开任务。上下文降级时会保留本轮用户要求。复核阶段的调用次数在工具执行前写入会话，恢复时沿用原来的次数限制和截止时间，停机时间也计入预算。已用尽预算的任务只能生成最终说明。旧日志中已进入复核却无法确认剩余预算时也按此处理。恢复时依据已保存的工具结果重建证据，不会为此重新执行命令。中断前通过的检查如无法确认工作区连续性，会标注为 `Unknown`。

| 无头退出码 | JSON 终态 | 含义 |
|---|---|---|
| 0 | completed | 收到了完整的最终答复 |
| 1 | failed | 运行失败，需检查错误 |
| 3 | budget_exhausted | 复核预算或 `GAP_MAX_TURN_TOOL_CALLS`（单轮工具调用上限，默认不限）耗尽，最后一次请求关闭工具，仅允许报告 |
| 75 | interrupted | 通信重试耗尽或收到 SIGTERM，可尝试恢复 |
| 130 | cancelled | 用户主动取消 |

流式文字为临时显示。收到 `retry` 事件时，丢弃本次失败请求的临时内容。`--json` 的 `done` 事件中，`text` 是最后一次工具调用之后的最终答复，不含途中的说明文字，`usage` 是本轮累计用量。只有完整响应中通过校验的整批工具调用才会开始执行。各提供商共用网络恢复逻辑。默认最多额外重试 6 次，退避带随机抖动，上限 60 秒，可通过 `GAP_NETWORK_RETRIES` 设置 0 到 30 次。服务端给出 `Retry-After` 时按其等待，上限 900 秒，可用 `GAP_RETRY_AFTER_MAX_SECS` 调整。工具参数损坏或输出被截断时，整个响应作废，附上原因请模型重发，每步最多 2 次（重试次数设为 0 时不重发）。模型流默认闲置 180 秒触发恢复，`GAP_STREAM_IDLE_SECS` 可设 1 到 3600 秒。永久配额错误不会自动重试。

上下文压缩保留至少最近 6 条消息，并向前扩展到完整的工具调用边界。压缩后若用户本轮原始要求，或插话之前的任务要求已不在上下文中，会重新附上原文（每条超过 24,000 字符时省略中段）。`GAP_AUTO_COMPACT=0` 关闭自动压缩，`GAP_AUTO_COMPACT_TOKENS` 指定触发阈值，`GAP_COMPACTION_MODEL` 指定压缩模型。

**显式用户约束（可选）。** 在请求第一行起连续写 `@constraint 有效期 范围 键 值`，随后另起一行写任务。例如：

```text
@constraint session all language 中文
@constraint turn root language 英文
@constraint session worker tests 修改后运行相关测试
审核解析器，并委派实现。
```

本轮主助手使用英文，子代理仍使用中文；下一轮主助手恢复中文。范围可选 `root`、`worker`、`explore`、`all`。同名键先选具体角色，再在同一范围内选 `turn` 而非 `session`，同一位置最后写入的值生效。值 `-` 仅清除对应位置，例如 `@constraint session worker tests -`，后面仍需附任务。`turn` 包含插话和同轮崩溃续接，下一轮失效；内置子代理在委派时取得快照，不会追溯修改已启动的任务。`session` 随本会话日志保留，压缩或重启不清除。

指令只在主助手请求开头解析。键可含 1–48 个 ASCII 字母、数字、点、短横线或下划线，区分大小写；值为 1–512 字符单行文本。最多 32 个有效位置，键值合计不超过 3,000 字符。指令不作为任务正文发送；生效值按用户级上下文提供，不是工具权限或强制访问控制。自然语言修改不会自动重写这些显式键。旧版本可能无法打开含新约束记录的日志。

若手动调低触发阈值，压缩后仍超过该值时会保留近期工具结果。只要上下文仍低于默认压缩阈值，再次自动压缩前需积累至少 6 条新消息，且新增内容估算达到 1,024 tokens。模型实际报出窗口超限时仍会立即缩短上下文。

自动压缩失败后，会间隔若干步再尝试。自动压缩失败或模型拒绝过长上下文时，临时缩短发送的历史，保留最近的用户要求、成组工具消息与历史引用。临时内容不会覆盖原始会话。缩短后仍超出窗口会明确报错。

## 文件撤销

在 TUI 输入 `/undo`，或在空输入框连按两次 Esc，可选择当前运行实例中由 `write` 或 `edit` 修改的文件。使用 `/undo list` 查看记录。覆盖已有文件时，原文件最大为 2 MiB，超过限制仍会写入，但跳过快照。文件被外部修改后默认拒绝覆盖。

记录仅存于内存。重新启动或重新打开会话后，旧记录不可用。撤销不修改对话历史，也不覆盖 Shell、后台任务、其他代理或外部服务产生的改动。批量修改前请保留 Git 提交或单独备份。多步撤销若中途失败，已经成功的步骤仍然生效。

`gap-harness --prune` 清理过期的已结束后台任务日志。

## 并行子 Agent

原生 `subagent` 提供只读探索和可写工作模式。独立写入可以使用 Git worktree 隔离，并在合并后执行验证。子代理有自己的文件撤销记录。以下示例说明如何通过 CLI 从外部编排多个进程。


CLI 子进程模式下，子 Agent 是父 Agent 用 `bash` 启动的另一个 `gap-harness --json`。子 Agent 的 `--session` 只在指定工作目录内按完整 ID 匹配。不同工作区可使用同名会话。续接或恢复子任务时，请传入原工作目录和完整 ID。普通交互会话仍支持跨工作区续接。

多个子 Agent 需要写文件时，让它们各用一个 `git worktree`。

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

- **单轮结果**：`--json --result-only` 配合 `-p` 或 `--recover` 使用，不能与 `--stay` 同用。正常结束时 stdout 只有一条 `done`，包含 `sessionId`、`status`、答复 `text` 和累计 `usage`。启动或恢复失败时返回非零退出码和带 `error` 的失败结果，未指定会话时 `sessionId` 可为 `null`。参数用法错误返回 2，诊断写入 stderr。进程被强杀时可能没有结果。父进程应同时检查退出码和结果。
- **工具内调用**：Shell 工具会设置 `GAP_HARNESS_EXE` 指向当前程序。Bash 可用 `"$GAP_HARNESS_EXE"`，PowerShell 用 `& $env:GAP_HARNESS_EXE`，CMD 用 `"%GAP_HARNESS_EXE%"`。在普通终端中可直接使用 PATH 上的 `gap-harness`。
- **用量**：`usage` 包含 `requests`、`inputTokens`、`outputTokens`、`cachedTokens`，统计该进程本轮的全部请求和自动压缩，不含失败的请求和它自己启动的子 Agent。`cachedTokens` 是 `inputTokens` 的一部分。不换算费用。
- **取消**：中止父 Agent 或命令超时，会逐层停止子 Agent 及其前台命令，每深一层等待时间减半。被停止的子会话可用 `-C <目录> --session <id> --recover` 续跑。后台任务默认独立运行。需要随本轮取消的子 Agent 可用下文的 `lifecycle`。
- **耗时**：前台 `bash` 默认 120 秒，最长 600 秒。更久的子 Agent 请放进 `bg_task`。

## 后台任务

短命令直接用 `bash`。省略 `background` 或设为 `false` 时，命令在前台运行，忽略 `lifecycle`。耗时构建、服务或可与其他工作并行的命令可以用 `bash` 并设置 `background: true`，等同于 `bg_task` 的 `start`，只执行一次。直接传命令本身，不要在末尾加 `&`。例如 `{"command":"cargo test","background":true}` 会返回后台任务记录。用 `bg_task` 的 `status`、`wait` 或 `cancel` 操作任务，可用完整 ID 或至少 8 位的唯一前缀。忘记 ID 时用 `list` 查询。

相同会话重新打开后仍可通过任务 ID 查询。`bg_task` 的 `start` 和 `bash` 的 `background: true` 都接受 `lifecycle`。例如 `{"action":"start","command":"cargo test","lifecycle":"linked"}`。

- `detached`（默认）独立运行，取消父会话本轮不会停止任务。
- `linked` 随启动它的那一轮取消。前台命令超时、上级任务超时或被取消时，也会停止沿途相连的后台任务。中间有一层 `detached` 就会切断上层取消信号。可在所属会话用 `/jobs cancel <id>` 单独停止该任务及其相连的下级任务。
- 正常结束对话、取消后续轮次、进程崩溃都不会主动取消之前的任务。崩溃后用 `--recover` 恢复原轮次再取消，仍能停止该轮的 `linked` 任务。`/jobs` 会标出 `linked`。

Windows 上，嵌套后台 worker 会显式脱离前台命令的 Job Object，再单独管理自己的命令树。普通子进程仍随命令结束而停止。仅在创建嵌套 worker 的短暂窗口允许显式脱离，避免 Git Bash 的普通命令在取消后继续运行。

| action | 参数与行为 |
|---|---|
| start | 指定 command，可选 cwd、timeout 和 lifecycle。默认 24 小时，最长 7 天 |
| list | 查看本会话的任务。列出最近 30 个，仍在运行的始终列出 |
| status | 指定 id，查看状态、退出码、总输出字节数、末尾约 24 KB 输出，以及完整日志的路径 |
| wait | 指定 id，默认等待 30 秒，最多 600 秒。等待超时不会杀掉任务 |
| cancel | 指定 id。Linux/WSL 先向进程组发送 SIGTERM，1.5 秒内未退出再强制结束。Windows 直接终止任务所属的进程树 |

其余的都写在命令里：

```bash
# 等待条件成立。timeout 防止单次检查卡住
until timeout 60 curl -fs https://example.com/health | jq -e '.state == "ok"'; do sleep 30; done
# 远程执行。取消时只停止本机的 ssh 进程
ssh -o BatchMode=yes host 'make test'
```

全部输出（stdout 和 stderr）按到达顺序实时写入任务目录下的 `output.log`，Agent 用 `read` 或 `rg` 查看，管理进程被杀时已写入的部分也会保留。单个任务最多保存 256 MB，超出或磁盘写满时停止写日志，任务继续运行，`status` 用 `log_missing_bytes` 注明缺少多少。日志随任务目录一起过期清理，默认保留 7 天，可用 `GAP_JOB_RETENTION_DAYS` 调整。

Agent 尚未通过工具结果看到任务终态时，任务结束后会唤醒 Agent 处理结果。这需要会话处于打开状态：TUI 空闲时，或无头模式加 `--stay` 时。

前台工作或后台任务运行时，终端标签页标题会显示旋转动画。仅后台在运行时，标题还显示 `BG` 和运行数量。全部结束后动画停止。HUD 将前台和后台状态分开，例如 `READY ╱ Background 2 running · 1 failed` 表示可以继续输入，后台有两个任务在运行，一个已失败。`quiet` 表示运行中的任务已至少五分钟没有新输出。

TUI 在输入框上方提供 1–3 行后台任务预览条（状态图标、命令、耗时与最新输出）。按 `F6`（输入框为空时也可按 `←`）或输入 `/jobs` 直接打开实时后台任务大窗，宽屏下自动以「左侧任务列表 + 右侧详情与实时日志」展示。

浮窗每秒刷新，显示最近约 24 KB 输出。用 `←` / `→` 或 `Tab` 切换任务，用 `↑` / `↓`、翻页键或滚轮回看输出，按 `Home` 查看快照开头，按 `End` 或 `f` 切换跟随。可在窗内直接管理任务：连按两次 `x` 取消运行中的任务，按 `d` 清理当前已结束任务，按 `D` 清理全部已结束任务，按 `j` 切换原始 JSON 视图，按 `Esc` 或 `F6` 返回编辑且保留草稿。

`/jobs` 子命令与大窗共用同一套视图：`/jobs` 或 `/jobs list` 打开大窗，`/jobs <id>` / `/jobs status <id>` 直接定位到指定任务（`/jobs raw <id>` 打开原始 JSON），`/jobs cancel <id>` 取消任务，`/jobs clear [id|done]` 清理已结束任务（静默执行并给出单行提示，不再弹出静态整页窗口）。状态文件损坏的任务显示为 `unreadable`，不影响其他任务。

启动器正常退出后，后台任务会继续等待同一 Linux/WSL 系统会话或 Windows 作业对象里的子进程，等它们结束后再记录工作区改动并报告完成。退出码仍取自启动器。

在 Linux/WSL 上，后台管理进程退出后，若仍可观察到后代进程，任务可能显示为 `draining`。可通过 `wait` 查询。

后台任务离开主进程后仍能工作，但无法跨系统重启存活。前台 Bash 默认 120 秒，最长 600 秒，使用有界缓冲保留输出首尾。超时或中止时返回已产生的输出。

## 定时闹钟

Agent 可以用 `schedule` 工具给自己设闹钟，到点后继续工作，不需要用户在场。直接用自然语言提出即可，例如“每半小时检查一次部署，检查 6 次”或“15:30 提醒我开会”。

| 参数 | 说明 |
|---|---|
| in | 多久以后，如 `90s`、`20m`、`2h`、`1d` |
| at | 本地时间 `15:30`（下一次出现）、`2026-01-31 15:30`，或带时区的 RFC 3339 时间 |
| every | 重复间隔，至少 60 秒。按天或按周重复时保持钟面时间不变 |
| times | 重复次数。不填则一直重复到取消，每次都会消耗一次或多次模型调用 |

**查看和取消**：在 TUI 中输入 `/schedule` 查看所有闹钟的时间、重复规则和内容，`/schedule cancel <id|all>` 取消。任务运行中也能使用。状态栏显示下一次响铃时间。

**什么时候会响**：

- 只有打开着该会话的进程才会响铃，没有系统级守护进程。TUI 开着即可，输入框里的草稿不受影响。
- 无头模式加 `--stay`，进程在本轮成功后留下等待，直到没有闹钟和待回调的后台任务。某轮失败会退出并保留待响闹钟，不会用后续轮次的成功覆盖失败。可与 `--supervise` 合用，等待期间崩溃也会恢复。
- 会话关闭期间错过的闹钟，在下次用 TUI 或 `--stay` 打开时补响一次。重复闹钟错过多次也只补一次，并注明跳过了几次。
- 任务运行中到点时，提醒会加入当前任务。
- 当前进程不会等待时，工具会明确告诉 Agent 没有人会按时唤醒它。

```bash
# 设好闹钟后留下等待
gap-harness --supervise --stay --session watch-01 -p "每小时检查一次 CI，失败就分析原因，共 8 次"

# 只等待已有会话的闹钟，不发送新消息，也不续跑以前中断的任务
gap-harness --stay --session watch-01

# 同上，并在进程崩溃后自动重启
gap-harness --supervise --stay --session watch-01
```

闹钟保存在会话日志里，每个会话最多 50 个。

## 构建与安装

Linux（x86_64 / aarch64，glibc 2.36 及以上）可以从 [Releases](https://github.com/bjstan1979/gap-harness/releases) 下载预编译包，解压后把 `gap-harness` 放进 `PATH`。

其他情况从源码构建：

```bash
cargo build --release
ln -sf "$(pwd)/target/release/gap-harness" ~/.local/bin/gap-harness
```

### Windows 使用说明

- **数据与认证文件位置**：在 Windows 上运行 `gap-harness.exe` 后，登录凭据、个人偏好、主题和会话记录默认保存在 `%USERPROFILE%\.gap-harness\`（例如 `C:\Users\<用户名>\.gap-harness\auth.json`、`user.md`、`providers.json`、`sessions\`）。路径优先级为：`GAP_AUTH_PATH` / `GAP_USER_PROFILE_PATH` / `GAP_PROVIDERS_PATH` > `GAP_HOME` > `HOME`（Git Bash / MSYS2 等环境如果设置了 `HOME` 会优先生效）> `%USERPROFILE%`。
- **从 Linux / WSL 迁移**：`auth.json`、`user.md`、`providers.json` 格式跨平台通用，直接从 `~/.gap-harness/` 复制到 `%USERPROFILE%\.gap-harness\` 即可免重新登录（或通过 `GAP_HOME` 指向包含 `.gap-harness` 的共享主目录）。
- **Shell 选择**：Windows 下默认自动探测 Git Bash / PowerShell / cmd；可通过 `GAP_WINDOWS_SHELL=git-bash|powershell|cmd` 固定，或用 `GAP_GIT_BASH`、`GAP_POWERSHELL` 指定可执行文件路径。详见 [docs/configuration.md](docs/configuration.md)。

## 可选的 MCP 访问

需要 MCP 时，在运行 gap-harness 的系统中安装 [MCPorter](https://github.com/openclaw/mcporter)，例如 `npm install -g mcporter`。WSL 和 Windows 原生程序分别使用各自环境里的 CLI 和配置。重新打开 gap-harness 后，检测到可执行文件的会话会在 `<environment>` 中看到一行用法提示。启动时不会调用 MCPorter、连接服务或加载工具定义，内置工具仍为 10 个。

Agent 通过已有的 `bash` 工具按需执行以下命令。Windows 使用 npm 安装时，可将命令名换成 `mcporter.cmd`。

```bash
mcporter config list
mcporter list parcel --schema
mcporter call parcel.lookup parcel_id=P-506
```

`parcel` 是示例服务，请换成已配置的服务和工具。MCPorter 可读取项目的 `config/mcporter.json` 或使用 `--config` 指定配置文件。只调用可信配置中的服务。跨调用保留浏览器状态时，需要单独管理服务生命周期。

## 常用命令

```bash
# 启动交互式 TUI
gap-harness

# 续接当前目录最近会话，或指定会话 ID（支持前缀）
gap-harness -c
gap-harness --session <session_id>

# 设定长期目标并启动
gap-harness --gap-goal "完成模块重构并确保全部单测通过"

# 无头单次执行 + NDJSON 事件流（子 Agent / 脚本编排）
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

也可以直接带上第一条消息启动界面，或从标准输入读取无头任务：

```bash
gap-harness "看看这个项目的测试为什么失败"
git diff | gap-harness -p -
```

### TUI 交互

- **工具调用与思考块**：标题是可读的动作（命令、文件与行号、增删行数），运行中的命令实时显示最新输出。成功完成后折叠为一行，出错时保留原因。点击单条工具调用或思考块可单独展开/折叠，也可用 `Ctrl+O` 展开全部工具、用 `Ctrl+T` 切换思考过程。
- **鼠标选择复制**：在对话区或输入框内拖选文字，松开鼠标即复制。Windows 原生版的拖选和 `/copy` 直接写入系统剪贴板，写入成功后显示 `Copied`。若剪贴板被占用且重试失败，会显示 `Copy failed`。
- **撤销文件修改**。输入框为空时连按两次 `Esc`，或输入 `/undo` 选择文件。
- **中断后继续**：网络中断后输入 `/continue`，从最后完成的步骤接着做。按 `Esc` 停下时，已显示的半截回复会保留给模型。
- **输入与排队**：`@` 补全工作区文件，`!命令` 由你自己执行且模型能看到结果，`Ctrl+R` 搜索历史，`Ctrl+G` 用 `$EDITOR` 编辑，`Ctrl+J` 或行尾 `\` 加回车换行。支持 `Ctrl+A/E/W/K/U/Y` 和 `Alt+B/F/D` 等常用编辑键。运行中按 `Enter` 入队，按 `Alt+M` 立即发送排队消息插话，`Alt+↑` 取出重编辑，`Alt+X` 清空队列。10 行以上的粘贴折叠显示，发送时还原。
- **历史**：按工作目录保存在 `~/.gap-harness/input-history.jsonl`（权限 0600），跨会话可用。
- **提醒**：终端失去焦点，或长任务结束时你已离开超过 30 秒，会响铃并发送 OSC 9 通知。设 `GAP_NOTIFY=0` 关闭。
- **安全显示**：命令输出和文件里的终端控制序列会被去除，不会改动你的屏幕、标题或剪贴板。

### TUI / ACP 内置斜杠命令

- `/continue`、`/diff`（未提交的改动）、`/copy`（复制上一条回复）、`/theme [system|tokyo-night|vesper|gruvbox-dark]`（实时预览并保存到 `~/.gap-harness/theme.json`），以上命令仅 TUI 可用
- `/schedule [cancel <id|all>]`：查看或取消 Agent 设置的闹钟，运行中也可使用，仅 TUI 可用
- `/jobs [<id>|cancel <id>|clear [id]]`：打开实时后台任务大窗，或取消/清理任务，仅 TUI 可用
- `/clear` 等同 `/new`，`/status` 等同 `/session`
- 任务运行中，依赖会话的命令会提示稍后再用，`/model` 和 `/effort` 在本轮结束后生效

- `/gap [status | <goal|file> | clear]`：查看、设置或清除长期目标；输入 `/gap <goal|file>` 后会立即把目标发送给 Agent 执行（任务运行中会直接插话，不排队）
- `/undo [list|N|路径|--force]` 撤销本次运行的文件改动。强制撤销可能覆盖用户后续修改。
- `/compact [focus]`：手动压缩会话上下文（可选附加聚焦说明）
- `/compact-model [id|status|clear]`：查看、指定或清除压缩专用模型（无参打开模型选择面板，同时作用于手动和自动压缩）
- `/effort [status | [model] <off|minimal|low|medium|high|xhigh|max|default>]`：查看或动态切换思考强度（TUI 与 ACP 均可用，可用档位随模型而定，按模型保存到 `~/.gap-harness/model-thinking-levels.json`，无头模式和新建会话自动沿用；Codex 下 `off` 省略 `reasoning` 字段而非发送 `none`；TUI 下还可用 `Shift+Tab` 循环切换）
- 在 TUI 输入框键入 `/` 即可唤出实时命令提示与补全浮窗（`↑`/`↓` 选择、`Tab` 补全、`Enter` 执行、`Esc` 关闭）
- `/resume [id]`：打开交互式会话选择器（`Tab` 切换当前工作区/全部工作区，实时输入过滤）或按 ID/前缀直接续接历史会话
- `/session`：查看当前会话完整 UUID、JSONL 路径、工作区、模型、消息/旧版检查点/压缩计数及一键续接命令
- `Ctrl+D` 直接退出 TUI，运行中的任务会收到取消请求，未提交的草稿和排队消息不会保存。上下滚动半页使用 `Ctrl+U`（输入框为空时）和 `Ctrl+F`。
- `/hotkeys`：打开快捷键速查面板（含 `↑`/`↓` 输入历史、双击 `Ctrl+C` 清空/退出、运行中 `Enter` 入队、`Alt+M` 立即发送、`Alt+↑` 取出重编辑、`Alt+X` 清空队列、`Shift+Tab` 切换思考强度等）
- `/model [id]`、`/provider <codebuddy|codex|custom>`、`/login`、`/new`、`/quit`

### 自定义 OpenAI 兼容端点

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

之后 `/model` 会列出这些模型，选中即可切换。列表先显示已知的模型，响应慢的端点稍后补上。

`Shift+Tab` 循环切换 `efforts` 中的思考档位。省略 `models` 时从端点的 `/models` 自动获取。命令行写法为 `gap-harness -P custom -m myapi/some-model`。

思考字段映射、本地服务、常见问题等见 [docs/custom-providers.md](docs/custom-providers.md)。

### 设置默认模型

在 TUI 按 `Ctrl+L` 或输入 `/model` 打开模型列表。直接输入文字筛选，或用方向键选择。`Enter` 只切换当前会话的模型，`Ctrl+S` 同时保存为 gap-harness 的默认模型，`Esc` 取消。快捷键不会清空输入框里的草稿。列表中的 `●` 表示当前使用的模型，`default` 表示已保存的默认模型。`/compact-model` 不会改写此设置。原 `Ctrl+L` 的重绘功能移至 `F5`。

默认提供商、模型 ID 和上下文窗口保存在 `~/.gap-harness/default-model.json`，跨工作区生效，独立于 Pi 的配置。启动时 `-P` 和 `-m` 优先，其次是续接的会话上次使用的模型，然后才是默认模型。会话的模型不可用时（未登录，或端点已从配置中删除）会提示并改用默认模型。TUI 中的 `/resume` 同样会切换到该会话的模型。指定其他提供商时不会沿用原提供商的模型。CodeBuddy 在没有指定模型、也没有匹配的默认模型时使用 `CODEBUDDY_MODEL`，再回退到 `auto`。移除该 JSON 文件即可恢复原有启动默认值。

### 工作区与历史兼容


- `/resume` 默认只看当前目录，即使列表为空也不会自动显示别的项目。按 Tab 查看全部目录，再按一次返回。选择其他目录的会话时，运行环境随会话切换，可用 `/session` 核对。原目录不存在时会停止恢复。
- 新会话保存规范化的工作目录。旧版只保存了可能重名的目录缩写，因此未确认的旧记录只在全局列表中显示。请在原项目目录运行 `gap-harness --session <完整ID>`，或在该目录通过 `/resume` 按 Tab 选中旧记录。首次打开会用旁文件记录该会话的目录，原 JSONL 无需搬移。之后可从当前目录列表或用 `-c` 续接。
- 完整 ID 优先于前缀。前缀不唯一时请从列表选择。各并行任务使用不同会话，首次写入后该进程持有写锁，直到关闭或切换会话。遇到冲突请先关闭写入端，再重新打开最新会话。旧版本不遵守此锁，请勿与新版同时写入。
- 会话日志包含工具返回的全部内容，可能含有凭据。日志文件权限为 0600，`~/.gap-harness/sessions` 为 0700，旧版留下的目录在下次使用时收紧。
- 日志最后一行若因崩溃写到一半（没有换行且无法解析），打开时会提示并忽略该行，首次写入时把残片移到同目录的 `.torn-*` 文件。其他位置的损坏行或重复记录 ID，程序会显示文件和行号并拒绝载入。请先备份原文件，再检查出错的记录。

## 测试

```bash
cargo test

# 终端与并发会话回归，需 Python 3、tmux 和 Git，使用临时 HOME
cargo build --release --locked
python3 tests/session_tui.py
python3 -B tests/reliability.py
python3 -B tests/resilience.py --report
python3 -B tests/tui_ux.py --report
python3 -B tests/custom_provider.py
```

## 发布

版本标签必须匹配 Cargo.toml 和 Cargo.lock。推送对应的 v 标签后，发布工作流运行检查并构建 Linux x86_64、Linux aarch64 和 Windows x86_64 安装包。

## 许可证

[MIT](LICENSE)
