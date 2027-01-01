// Zero-dependency single-file Node.js ESM SDK for Gap Harness Plugin v2 (stdio JSON-RPC 2.0).
// Splits framing strictly on LF (0x0A), never Unicode line separators.

export class GapPlugin {
  constructor({ name = "", version = "0.1.0" } = {}) {
    this.name = name;
    this.version = version;
    this.initContext = {};
    this._events = new Map();
    this._tools = new Map();
    this._commands = new Map();
    this._pending = new Map();
    this._reqSeq = 0;
  }

  on(event, handler) {
    const method = event.startsWith("event/") ? event : `event/${event.replaceAll(".", "_")}`;
    this._events.set(method, handler);
    return this;
  }

  tool(spec, handler) {
    const normalized = {
      name: spec.name,
      description: spec.description ?? "Plugin tool",
      parameters: spec.parameters ?? { type: "object", properties: {} },
      tier: spec.tier ?? "deferred",
      concurrency: spec.concurrency ?? "parallel",
      ...(spec.prompt_snippet ? { prompt_snippet: spec.prompt_snippet } : {}),
      ...(spec.prompt_guidelines ? { prompt_guidelines: spec.prompt_guidelines } : {}),
    };
    this._tools.set(normalized.name, { spec: normalized, handler });
    return this;
  }

  command(spec, handler) {
    const name = String(spec.name).replace(/^\/+/, "");
    const normalized = {
      name,
      description: spec.description ?? "Plugin command",
      usage: spec.usage ?? "",
      requires_arg: Boolean(spec.requires_arg),
      ...(spec.takes_arg !== undefined ? { takes_arg: Boolean(spec.takes_arg) } : {}),
      ...(spec.subcommands ? { subcommands: spec.subcommands } : {}),
    };
    this._commands.set(name, { spec: normalized, handler });
    return this;
  }

  _send(obj) {
    process.stdout.write(`${JSON.stringify(obj)}\n`);
  }

  _callHost(method, params) {
    const id = `js-${++this._reqSeq}`;
    return new Promise((resolve, reject) => {
      this._pending.set(id, { resolve, reject });
      this._send({ jsonrpc: "2.0", id, method, params });
    });
  }

  notify(message, level = "info") {
    this._send({ jsonrpc: "2.0", method: "ui/notify", params: { level, message } });
  }

  setStatus(key, text) {
    this._send({ jsonrpc: "2.0", method: "ui/status", params: { key, text } });
  }

  setWidget(key, lines) {
    this._send({ jsonrpc: "2.0", method: "ui/widget", params: { key, lines } });
  }

  progress(toolCallId, text) {
    this._send({ jsonrpc: "2.0", method: "tool/progress", params: { tool_call_id: toolCallId, text } });
  }

  confirm(title, message, timeoutMs) {
    return this._callHost("ui/confirm", { title, message, ...(timeoutMs ? { timeout_ms: timeoutMs } : {}) });
  }

  select(title, items, timeoutMs) {
    return this._callHost("ui/select", { title, items, ...(timeoutMs ? { timeout_ms: timeoutMs } : {}) });
  }

  input(title, { placeholder = "", initial = "", timeoutMs } = {}) {
    return this._callHost("ui/input", {
      title,
      placeholder,
      initial,
      ...(timeoutMs ? { timeout_ms: timeoutMs } : {}),
    });
  }

  appendEntry(kind, data) {
    return this._callHost("session/append_entry", { kind, data });
  }

  async getEntries({ kind, limit = 200 } = {}) {
    const res = await this._callHost("session/get_entries", { ...(kind ? { kind } : {}), limit });
    return res?.entries ?? [];
  }

  sendMessage(content, { deliverAs = "follow_up", triggerTurn = true } = {}) {
    return this._callHost("agent/send_message", {
      content,
      deliver_as: deliverAs,
      trigger_turn: triggerTurn,
    });
  }

  async _dispatch(msg) {
    if (!("method" in msg) && "id" in msg) {
      const waiter = this._pending.get(String(msg.id));
      if (waiter) {
        this._pending.delete(String(msg.id));
        if (msg.error) waiter.reject(new Error(msg.error.message ?? "host error"));
        else waiter.resolve(msg.result ?? {});
      }
      return;
    }

    const reqId = msg.id;
    const method = msg.method ?? "";
    const params = msg.params ?? {};
    try {
      if (method === "initialize") {
        this.initContext = params;
        const result = {
          ok: true,
          name: this.name || params.plugin_id || "plugin",
          version: this.version,
          ...(this._tools.size ? { tools: [...this._tools.values()].map((t) => t.spec) } : {}),
          ...(this._commands.size ? { commands: [...this._commands.values()].map((c) => c.spec) } : {}),
        };
        if (reqId !== undefined) this._send({ jsonrpc: "2.0", id: reqId, result });
      } else if (method === "shutdown") {
        if (reqId !== undefined) this._send({ jsonrpc: "2.0", id: reqId, result: { ok: true } });
        process.exit(0);
      } else if (method === "tool/execute") {
        const entry = this._tools.get(params.name);
        if (!entry) throw new Error(`Unknown tool: ${params.name}`);
        let out = await entry.handler(params.arguments ?? {}, params.tool_call_id ?? "");
        if (typeof out === "string") out = { content: out };
        if (reqId !== undefined) this._send({ jsonrpc: "2.0", id: reqId, result: out ?? { content: "" } });
      } else if (method === "command/execute") {
        const entry = this._commands.get(params.name);
        if (!entry) throw new Error(`Unknown command: ${params.name}`);
        let out = await entry.handler(params.args ?? "", params);
        if (typeof out === "string") out = { notice: out };
        if (reqId !== undefined) this._send({ jsonrpc: "2.0", id: reqId, result: out ?? {} });
      } else if (this._events.has(method)) {
        const out = await this._events.get(method)(params);
        if (reqId !== undefined) this._send({ jsonrpc: "2.0", id: reqId, result: out ?? {} });
      } else if (reqId !== undefined) {
        this._send({ jsonrpc: "2.0", id: reqId, result: {} });
      }
    } catch (err) {
      if (reqId !== undefined) {
        this._send({
          jsonrpc: "2.0",
          id: reqId,
          error: { code: -32000, message: err instanceof Error ? err.message : String(err) },
        });
      }
    }
  }

  run() {
    let buffer = Buffer.alloc(0);
    process.stdin.on("data", (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      let idx;
      while ((idx = buffer.indexOf(0x0a)) !== -1) {
        const line = buffer.subarray(0, idx).toString("utf8").replace(/\r$/, "").trim();
        buffer = buffer.subarray(idx + 1);
        if (!line) continue;
        let msg;
        try {
          msg = JSON.parse(line);
        } catch {
          continue;
        }
        void this._dispatch(msg);
      }
    });
    process.stdin.on("end", () => process.exit(0));
  }
}
