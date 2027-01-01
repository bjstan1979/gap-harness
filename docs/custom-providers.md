# 自定义 OpenAI / Anthropic 兼容端点

`custom` 提供商可以接入实现 OpenAI Chat Completions 协议（`POST /chat/completions`，默认）或 Anthropic Messages 协议（`POST /v1/messages`，设置 `"protocol": "anthropic"`）的服务，包括云端 API、聚合网关和本地推理服务。可以同时配置多个端点。

## 快速开始

新建 `~/.gap-harness/providers.json`（可用 `GAP_PROVIDERS_PATH` 指定其他路径）：

```json
{
  "providers": {
    "myapi": {
      "base_url": "https://api.example.com/v1",
      "api_key_env": "MYAPI_KEY",
      "models": [
        { "id": "some-model", "context_window": 128000 }
      ]
    }
  }
}
```

```bash
export MYAPI_KEY=sk-...
gap-harness
```

在 TUI 中：

1. 输入 `/model`。列表先显示当前提供商的模型，接着是所有自定义端点的模型，以及其他已登录的提供商。输入文字过滤，`Enter` 切换，`Ctrl+S` 切换并设为默认。跨提供商也可以直接切换。
2. 按 `Shift+Tab` 循环切换思考强度。当前档位显示在底部状态栏的模型名后面，按模型保存到 `~/.gap-harness/model-thinking-levels.json`，下次自动沿用。

模型的完整写法是 `<端点名>/<模型 ID>`，例如 `myapi/some-model`。模型 ID 自身可以含 `/`，例如 `router/vendor/model`。界面上会再加上提供商名，显示为 `custom/myapi/some-model`。

```bash
gap-harness -P custom --list-models
gap-harness -P custom -m myapi/some-model -p "检查当前目录并运行测试"
```

没有默认模型，也没有登录 CodeBuddy 和 Codex 时，会自动使用 `custom`。未指定模型时，取端点名按字母排序后第一个写明的模型。

配置文件每次请求都会重新读取，修改后立即生效，无需重启。没有这个文件时，`/model` 的行为与之前完全相同。

## 端点字段

| 字段 | 必填 | 说明 |
|---|---|---|
| `base_url` | 是 | OpenAI 协议直接拼接 `/chat/completions`；Anthropic 协议按是否以 `/v1` 结尾拼接 `/messages` 或 `/v1/messages`（误填完整路径也能识别） |
| `protocol` | 否 | 协议类型：`openai`（默认，兼容 `openai-completions`）或 `anthropic`（兼容 `anthropic-messages`，默认使用 `x-api-key` 与 `anthropic-version: 2023-06-01` 请求头） |
| `api_key_env` | 否 | 存放密钥的环境变量名，推荐使用 |
| `api_key` | 否 | 直接写密钥，与 `api_key_env` 二选一。使用时请执行 `chmod 600 ~/.gap-harness/providers.json` |
| `headers` | 否 | 附加请求头。可覆盖 `Authorization`，用于不使用 Bearer 的服务 |
| `models` | 否 | 模型列表，每项是 ID 字符串或下表的对象。省略时通过 `GET {base_url}/models` 自动获取 |
| `defaults` | 否 | 该端点所有模型的默认值，字段同下表（不含 `id` 和 `name`） |

两个密钥字段都不填时不发送 `Authorization`，适合本地服务。端点名不能含 `/` 或空格，也不能叫 `custom`、`codex`、`codebuddy`。

## 模型字段

| 字段 | 默认值 | 说明 |
|---|---|---|
| `id` | 必填 | 发给服务端的模型名 |
| `name` | 同 `id` | 列表中的显示名 |
| `context_window` | 128000 | 上下文窗口，决定自动压缩时机，请按实际填写。自动获取模型时，会采用服务端返回的 `context_length`、`context_window`、`max_model_len` 或 `max_context_length` |
| `max_output_tokens` | 不发送 | 单次输出上限。服务端默认值较小、回复常被截断时设置 |
| `max_tokens_field` | `max_tokens` | 输出上限的字段名，可改为 `max_completion_tokens` |
| `efforts` | 由服务端决定 | 显式选择的标准档位会原样发送；已配置列表或映射时以配置为准 |
| `vision` | `true` | 设为 `false` 时，图片替换成一句文字说明。纯文本模型请务必设置，否则读过一次图片后，该会话的后续请求都会被服务端拒绝 |
| `replay_reasoning` | `false` | 是否把模型之前的思考内容以 `reasoning_content` 回传，见“思考内容回传” |
| `extra_body` | 无 | 合并到请求体的附加字段。嵌套对象逐层合并，值为 `null` 表示删除该字段。不能覆盖 `model`、`messages`、`stream`、`tools` |

写错的字段名会报错并指出位置，不会被静默忽略。

## 思考强度

可用档位名：`off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`。各家控制思考的字段不同，`efforts` 有三种写法。

**列表**：档位名作为 `reasoning_effort` 发送，`off` 表示不发送该字段。

```json
"efforts": ["off", "low", "high"]
```

**对象**：逐档指定发送内容。字符串是另一个 `reasoning_effort` 值，对象是要合并进请求体的字段，`null` 等同列表写法。

```json
"efforts": {
  "off":  { "chat_template_kwargs": { "enable_thinking": false } },
  "high": { "chat_template_kwargs": { "enable_thinking": true } },
  "max":  "xhigh"
}
```

**空列表 `[]`**：模型没有可调的思考强度，`Shift+Tab` 会提示 `Thinking fixed: off`。

注意：

- 从未按过 `Shift+Tab` 或设置过 `/effort` 时，不发送任何思考字段，由服务端决定。用 `/effort default` 可以回到这个状态。
- 列表写法里的 `off` 只是不发送字段。若模型默认开启思考，它仍会思考。要真正关闭，请用对象写法给出该服务的关闭字段。
- 也可以用 `/effort high`，或 `/effort myapi/other-model high` 设置其他模型。

## 思考内容回传

默认不回传历史思考内容。服务端返回的思考仍会显示并保存在本地会话中，恢复会话时也遵循当前模型的回传设置。

如果接口明确要求工具调用后带回 `reasoning_content`，请在该模型或服务的 `defaults` 中设置 `"replay_reasoning": true`。启用后，缺失思考内容的助手消息会使用占位文字。模型级设置优先。

## 配置示例

示例中的模型名和参数可能变化，请以服务商文档为准。

DeepSeek（字段依据其[思考模式文档](https://api-docs.deepseek.com/guides/thinking_mode)，思考默认开启）。请按所用模型补上 `context_window`：

```json
"deepseek": {
  "base_url": "https://api.deepseek.com",
  "api_key_env": "DEEPSEEK_API_KEY",
  "defaults": {
    "vision": false,
    "efforts": {
      "off": { "thinking": { "type": "disabled" } },
      "low": null, "high": null, "max": null
    }
  },
  "models": ["deepseek-v4-pro", "deepseek-flash"]
}
```

OpenAI 官方 API：

```json
"openai": {
  "base_url": "https://api.openai.com/v1",
  "api_key_env": "OPENAI_API_KEY",
  "defaults": { "max_tokens_field": "max_completion_tokens" },
  "models": [{ "id": "<模型 ID>", "context_window": 272000, "efforts": ["low", "medium", "high"] }]
}
```

本地 Ollama，自动获取模型列表：

```json
"ollama": {
  "base_url": "http://localhost:11434/v1",
  "defaults": { "context_window": 32000 }
}
```

`context_window` 应与服务端实际加载的上下文长度一致。本地模型处理长提示较慢，超过 180 秒没有输出会触发重试，可调大 `GAP_STREAM_IDLE_SECS`。

vLLM / SGLang 上通过模板参数开关思考的模型：

```json
"vllm": {
  "base_url": "http://127.0.0.1:8000/v1",
  "models": [{
    "id": "<启动时的模型名>",
    "efforts": {
      "off":  { "chat_template_kwargs": { "enable_thinking": false } },
      "high": { "chat_template_kwargs": { "enable_thinking": true } }
    }
  }]
}
```

vLLM 需要在启动时开启工具调用解析，否则模型无法使用工具。

## 常见问题

| 现象 | 处理 |
|---|---|
| `environment variable X is not set` | 在启动 gap-harness 的同一个 shell 中导出该变量 |
| `did not answer with an event stream. Check base_url` | 地址指向了网页或返回了 JSON 错误，常见原因是缺少 `/v1` |
| `HTTP 301/302/307` | 不跟随重定向，避免密钥发往其他主机。请直接填写最终地址 |
| `HTTP 400` 提示不支持 `stream_options` | `"extra_body": { "stream_options": null }`。之后状态栏没有 token 用量 |
| `HTTP 400` 提示不支持 `reasoning_effort` | `"efforts": []`，或用对象写法改成该服务的字段 |
| `/model` 中缺少某个端点 | 列表标有 `loading more…` 时仍在等待，慢的端点最多等 8 秒。之后看消息区的 `Failed to list models: <端点>: ...`。服务没有 `/models` 接口时请写明 `models` |
| 反复提示输出被截断 | 调大 `max_output_tokens` |

## 已知限制

- 支持 OpenAI Chat Completions 和 Anthropic Messages 协议，不支持自定义端点的 OpenAI Responses API。
- 不支持需要在工具调用中回传额外签名的服务，例如要求 `thought_signature` 的 Gemini 兼容接口。
- `/compact-model` 只列当前提供商的模型。切换提供商时，单独指定的压缩模型会清除。
- 旧版本程序无法读取使用过 `custom` 的会话，也会忽略保存为 `custom` 的默认模型。
