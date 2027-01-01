# Gap Harness 便携版

把 exe 放在自己可写的文件夹中运行。此目录跟随 exe，与打开的项目无关。
更新时只替换 exe。给其他人分发时只发送 exe，目录内可能有个人凭据和会话记录。

## 首次使用

1. 在程序中输入 `/login codex` 或 `/login codebuddy` 并完成登录。
   使用兼容 OpenAI Chat Completions 或 Anthropic Messages 的服务时，可跳过登录。参考 `providers.example.json` 编辑
   `providers.json`，填入真实地址、模型 ID 和上下文长度，启动前设置环境变量
   `MYAPI_KEY`。示例文件不会被加载。接入 Anthropic Messages 时，在 `base_url` 同级添加 `"protocol": "anthropic"`。
2. 输入 `/model` 选择模型，按 Ctrl+S 保存默认模型。
3. 可选：将 `user.md` 替换为个人偏好，重启后生效。未修改的示例不发送给模型。
4. 可选：用 `/compact-model` 保存压缩模型，失败时会自动使用当前主模型。

`connections.json` 配置 MCP 服务，`tools.json` 保存注册的脚本工具。
每个技能放在 `skills/<技能目录>/SKILL.md`，输入 `/tools` 查看识别结果。
`bin/` 和 `skills/<技能目录>/bin/` 会自动前置到 `PATH`，随包携带的程序搬移目录即可直接运行，无需外部转发脚本。
登录后凭据存入 `auth.json`，模型选择和会话文件会按需生成。
