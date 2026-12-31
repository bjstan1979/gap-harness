# Gap Harness 插件 v1

仅交互式主会话支持。每回合开始时读取用户数据目录的 `plugins.json`（无 BOM UTF-8 数组）。缺省或 `[]` 不启用插件。仅加载列出的 `plugins/<id>/plugin.json`，不扫描项目。清单无效时当回合禁用所有插件并提示。插件以你的账户权限运行，继承环境变量，**没有沙箱**；仅安装信任的代码，保护好配置目录。

## 安装 Agent Speech Bridge 示例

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

在 TUI 输入 `/plugin` 或 `/plugin list`，输入文字筛选，方向键选择，回车启用或停用，Esc 退出。也可直接输入 `/plugin enable agent-speech-bridge` 或 `/plugin disable agent-speech-bridge`。设置保存到当前平台的数据目录，下一回合生效。

也可以手工在上述 `$root/plugins.json` 中加入插件 ID，保留其他已启用项：

```json
["agent-speech-bridge"]
```

移除 ID 即停用。语音摘要可能经在线 TTS 发送，敏感会话请关闭；提示词不是脱敏保证。只在模型给出有效摘要时提交，不朗读整篇回复，不重试、不打断播放。成功只表示已接收。

- Linux 使用 `/usr/bin/python3`。WSL 再调用 `/mnt/c/Users/Administrator/AppData/Local/Programs/Python/Python311/python.exe`；其他用户名设置 `GAP_SPEECH_WINDOWS_USER`。
- Windows 使用用户目录下的 Python 3.11。解释器位置不同可修改已安装清单中的 `command` 或 `windows_command`。两端均调用 Windows 用户目录下的 `Tools/listen-hotkey/dist/listen_cli.py`。
- 独立 Linux 无法直接访问 Windows 命名管道。可设置 `GAP_SPEECH_BRIDGE` 为本机兼容程序的绝对路径，支持 `speak --stdin --title gap-harness --client gap-harness`，读取 UTF-8，成功退出并返回 `{"ok":true}`。

## 开发插件

参考 [plugin.json](agent-speech-bridge/plugin.json)。`id` 与目录同名，字段名全局唯一，均限 1–64 个小写 ASCII 字母、数字或连字符。`api_version` 为 1，`event` 为 `turn.completed`。命令是参数数组，首项必须是绝对路径；Windows 可用 `windows_command` 覆盖，支持 `${USERPROFILE}/` 前缀。工作目录为插件目录，不经过 shell。`timeout_ms` 为 1–30000。

省略 `output` 时不注入指令，每次成功结束收到空 `output`。声明 `output` 时，`instruction`（最多 2048 字节）会加入模型提示，模型可在正文末尾另起一行输出 `<gap-name>内容</gap-name>`（将 name 替换为字段名）。每个字段一行，连续放在末尾，内容不含 `<`。识别出的尾行不显示、不写入助手正文。空值、缺失、超过 `max_chars`（1–4096）的值不触发该插件。不要依赖此机制传递机密或授权操作。

成功结束后，按启用顺序异步执行，每个插件只接收自己的字段。标准输入为一个 UTF-8 JSON 对象，以 EOF 结束：

```json
{"api_version":1,"event":"turn.completed","turn_id":"uuid","output":{"speech":"任务完成。"}}
```

标准输出仅写 `{"ok":true}`（最多 8192 字节），退出码 0；其他结果或超时显示提示，不重试。标准错误被丢弃。提交为尽力而为，退出 TUI 可能中断投递。
