# Custom OpenAI and Anthropic endpoints

[中文](custom-providers.md)

The `custom` provider connects to cloud services, gateways and local servers. Configure multiple endpoints using OpenAI Chat Completions (default) or Anthropic Messages.

## Quick start

Create `~/.gap-harness/providers.json` or choose a path with `GAP_PROVIDERS_PATH`.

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

Open `/model` to see the current provider, custom models and other signed-in providers. Type to filter, press Enter to switch or Ctrl+S to switch and save the default. Shift+Tab cycles effort. The status bar shows the selection and `model-thinking-levels.json` saves it per model.

Use `endpoint/model-id` on the CLI. IDs can contain slashes such as `router/vendor/model`. The UI adds the provider prefix, for example `custom/myapi/some-model`.

```sh
gap-harness -P custom --list-models
gap-harness -P custom -m myapi/some-model -p "Inspect the working directory and run tests"
```

Without a saved default or a CodeBuddy or Codex login, Gap selects custom and uses the first explicitly listed model in endpoint name order. Each request reloads the file. Removing it restores normal provider selection.

## Endpoint fields

Names cannot contain spaces or slashes. The names custom, codex and codebuddy are reserved. Only `base_url` is required.

| Field | Meaning |
|---|---|
| `base_url` | OpenAI appends /chat/completions. Messages appends /v1/messages, accepting a trailing /v1 or complete path |
| `protocol` | openai (alias openai-completions) or anthropic (alias anthropic-messages). Messages uses x-api-key and anthropic-version 2023-06-01 by default |
| `api_key_env` | Recommended environment variable name. See [tool credential handling](configuration.en.md#tool-credentials) |
| `api_key` | Literal key, mutually exclusive with api_key_env. Restrict permissions with `chmod 600 ~/.gap-harness/providers.json` |
| `headers` | Additional headers including Authorization overrides |
| `models` | Array of ID strings or model objects. Omit to discover via GET {base_url}/models |
| `defaults` | Endpoint-wide model fields except id and name |

For a keyless local server omit both key fields. Gap adds no automatic Authorization header in that case.

## Model fields

Unknown fields generate an error with their location. Model settings take precedence over endpoint defaults.

| Field | Meaning |
|---|---|
| `id` | Required wire model ID |
| `name` | Display name, defaults to id |
| `context_window` | Normally 128000, used for compaction. Discovery uses context_length, context_window, max_context_length or max_model_len where available |
| `max_output_tokens` | Cap per request including thinking. OpenAI normally omits the cap. Messages defaults are below |
| `max_tokens_field` | OpenAI uses max_tokens or optionally max_completion_tokens |
| `prompt_caching` | Automatic Messages cache control |
| `thinking_mode` | Override Messages model detection with adaptive or budget |
| `efforts` | Available levels and their mappings |
| `vision` | Defaults to true. For text-only models use false to replace images with a note on subsequent requests |
| `replay_reasoning` | Include prior turns' reasoning, default false |
| `extra_body` | Recursive merge patch. Null removes a field. Cannot override model, messages, stream or tools |

## Anthropic Messages

Set `"protocol": "anthropic"` on the endpoint. HTTPS requests to api.anthropic.com default to top-level `"cache_control": {"type":"ephemeral"}`. Other gateways must opt in. Set `prompt_caching` false to disable automatic insertion. Explicit extra_body.cache_control takes precedence. Hits depend on provider thresholds and prefix stability. JSON usage includes `cachedTokens` and `cacheCreationInputTokens`. See `done.telemetry.total_cache_creation_input_tokens` for the turn total.

| Model | Explicit thinking | Initial output cap |
|---|---|---:|
| Claude Opus and Sonnet 4.6, Claude 4.7 or later | adaptive with output_config.effort | 32768 |
| Other recognized Claude 4 models | enabled with budget_tokens | 16384 |
| Other models and unknown aliases | budget mode | 8192 |

Without an explicit cap, Gap may raise max_tokens to leave space for the answer. With a cap it reduces the budget as needed. Budget thinking requires more than 1024 total tokens. Adaptive maps minimal to low and omits xhigh from the default 4.6 list. An alias can set its own behavior.

```json
{"id":"gateway-alias","thinking_mode":"adaptive","prompt_caching":true,"max_output_tokens":32768,"efforts":["off","low","medium","high"]}
```

## Effort and replay

Use `/effort high` or `/effort myapi/other-model high`. Until explicitly selected, effort is left to the service. Use `/effort default` to reset. Supported names are off, minimal, low, medium, high, xhigh and max.

- A list such as `"efforts": ["off","low","high"]` converts names to the selected protocol. OpenAI sends reasoning_effort and omits it for off. Messages sends disabled for off.
- An object maps levels to other names, null for the standard mapping, or a request patch. Use an explicit patch to disable thinking that the server enables by default.
- An empty array fixes effort. Shift+Tab reports `Thinking fixed: off`.

Thinking text is displayed and saved locally. On the same Messages route, active tool loops automatically replay ordered signed blocks, including empty and redacted blocks. Older turns follow `replay_reasoning` on resume. Old text-only logs cannot supply missing signatures. Protect session files.

For Chat Completions services requiring reasoning_content after tool calls, enable replay_reasoning on the model or defaults. A placeholder represents missing reasoning.

## Examples

Insert these entries inside providers. Verify model names, window sizes and options with your service. DeepSeek's [thinking mode](https://api-docs.deepseek.com/guides/thinking_mode) can be explicitly disabled.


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

OpenAI API

```json
"openai": {
  "base_url": "https://api.openai.com/v1",
  "api_key_env": "OPENAI_API_KEY",
  "defaults": { "max_tokens_field": "max_completion_tokens" },
  "models": [{ "id": "<model ID>", "context_window": 272000, "efforts": ["low", "medium", "high"] }]
}
```

Local Ollama with discovery

```json
"ollama": {
  "base_url": "http://localhost:11434/v1",
  "defaults": { "context_window": 32000 }
}
```

Match context_window to the loaded server window. Increase GAP_STREAM_IDLE_SECS if local prompts routinely exceed the 180-second idle timeout.

vLLM or SGLang with template switches

```json
"vllm": {
  "base_url": "http://127.0.0.1:8000/v1",
  "models": [{
    "id": "<served model name>",
    "efforts": {
      "off":  { "chat_template_kwargs": { "enable_thinking": false } },
      "high": { "chat_template_kwargs": { "enable_thinking": true } }
    }
  }]
}
```

Enable tool parsing at vLLM startup.


## Troubleshooting

| Symptom | Action |
|---|---|
| Missing environment variable | Export it in the shell that launches Gap |
| No event stream | Check for HTML, JSON errors or a missing /v1 |
| HTTP 301, 302 or 307 | Supply the final URL to avoid sending credentials to other hosts |
| Unsupported stream_options | Use `"extra_body":{"stream_options":null}`. Usage may disappear |
| Unsupported reasoning_effort | Set efforts to [] or provide a field mapping |
| Missing endpoint in /model | Wait up to eight seconds while loading more, then check the message area. List models explicitly if discovery is unavailable |
| Repeated truncation | Increase max_output_tokens |

## Limitations

Custom endpoints do not support OpenAI Responses or Gemini-style extra tool signatures such as thought_signature. The compaction picker lists the current provider only. Switching providers clears an explicit compaction model. Older versions may fail to read custom sessions and ignore custom defaults.
