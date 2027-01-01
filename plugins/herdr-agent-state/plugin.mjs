// Gap Harness Plugin v2 (stdio JSON-RPC 2.0) for Herdr agent state reporting.
// Zero-dependency Node.js ESM; mirrors Herdr's Pi integration protocol (v9).
// Works over Unix domain sockets (Linux/WSL/macOS) and named pipes (Windows).

import net from "node:net";
import path from "node:path";

const VERSION = "2.0.0";

let agentName = "gap-harness";
let sourceName = "herdr:gap-harness";
let resumeCommand = "gap-harness";
let herdrEnv = process.env.HERDR_ENV;
let socketPath = process.env.HERDR_SOCKET_PATH;
let paneId = process.env.HERDR_PANE_ID;

function socketEndpoint() {
  if (!socketPath) return undefined;
  if (process.platform === "win32") {
    return socketPath.startsWith("\\\\.\\pipe\\") ? socketPath : `\\\\.\\pipe\\${socketPath}`;
  }
  return socketPath;
}

function enabled() {
  return herdrEnv === "1" && Boolean(socketPath) && Boolean(paneId);
}

let reportSeq = Date.now() * 1000;
let currentAgentSessionId;
let currentAgentSessionPath;

function nextReportSeq() {
  reportSeq += 1;
  return reportSeq;
}

function updateSessionRef(params) {
  const file = params?.session_file;
  if (
    typeof file === "string" &&
    file.length > 0 &&
    (path.posix.isAbsolute(file) || path.win32.isAbsolute(file))
  ) {
    currentAgentSessionPath = file;
  }

  const id = params?.session_id;
  if (typeof id === "string" && id.length > 0) {
    currentAgentSessionId = id;
  }
}

function currentSessionRef() {
  if (currentAgentSessionPath) {
    return { agent_session_path: currentAgentSessionPath };
  }
  if (currentAgentSessionId) {
    return { agent_session_id: currentAgentSessionId };
  }
  return undefined;
}

function currentResumeArgv() {
  if (!resumeCommand || !currentAgentSessionId) {
    return undefined;
  }
  return [resumeCommand, "--session", currentAgentSessionId];
}

function withSessionRef(params) {
  const ref = currentSessionRef();
  const resumeArgv = currentResumeArgv();
  return {
    ...params,
    ...(ref ?? {}),
    ...(resumeArgv ? { resume_argv: resumeArgv } : {}),
  };
}

function sendRequestAttempt(request, timeoutMs) {
  const endpoint = socketEndpoint();
  if (!enabled() || !endpoint) {
    return Promise.resolve(true);
  }

  return new Promise((resolve) => {
    let done = false;
    let timeout;
    const finish = (delivered) => {
      if (done) return;
      done = true;
      if (timeout) clearTimeout(timeout);
      socket.destroy();
      resolve(delivered);
    };

    const socket = net.createConnection(endpoint);
    socket.on("error", () => finish(false));
    socket.on("connect", () => socket.write(`${JSON.stringify(request)}\n`));
    let response = "";
    socket.on("data", (chunk) => {
      response += chunk.toString("utf8");
      if (response.length > 1024 * 1024) return finish(false);
      const newline = response.indexOf("\n");
      if (newline === -1) return;
      try {
        const reply = JSON.parse(response.slice(0, newline));
        finish(reply !== null && reply.id === request.id && reply.error == null && reply.result !== undefined);
      } catch {
        finish(false);
      }
    });
    socket.on("end", () => finish(false));
    timeout = setTimeout(() => finish(false), timeoutMs);
    timeout.unref?.();
  });
}

async function sendRequest(request) {
  if (await sendRequestAttempt(request, 500)) {
    return true;
  }
  return sendRequestAttempt(request, 1500);
}

function reportSession(sessionStartSource) {
  const sessionRef = currentSessionRef();
  if (!enabled() || !sessionRef) {
    return Promise.resolve();
  }

  const resumeArgv = currentResumeArgv();
  return sendRequest({
    id: `${sourceName}:session:${Date.now()}:${Math.random().toString(36).slice(2)}`,
    method: "pane.report_agent_session",
    params: {
      pane_id: paneId,
      source: sourceName,
      agent: agentName,
      seq: nextReportSeq(),
      ...(sessionStartSource ? { session_start_source: sessionStartSource } : {}),
      ...(resumeArgv ? { resume_argv: resumeArgv } : {}),
      ...sessionRef,
    },
  });
}

function sendState(state, message, seq = nextReportSeq()) {
  return sendRequest({
    id: `${sourceName}:${Date.now()}:${Math.random().toString(36).slice(2)}`,
    method: "pane.report_agent",
    params: withSessionRef({
      pane_id: paneId,
      source: sourceName,
      agent: agentName,
      state,
      ...(message ? { message } : {}),
      seq,
    }),
  });
}

let sendInFlight = false;
let inFlightState;
let queuedState;
let retryTimer;
let retryDelay = 250;
let stateGeneration = 0;

function resetStateQueue() {
  stateGeneration += 1;
  queuedState = undefined;
  clearTimeout(retryTimer);
  retryTimer = undefined;
  retryDelay = 250;
  lastState = undefined;
  lastMessage = undefined;
}

function queueState(state, message) {
  queuedState = { state, message, seq: nextReportSeq(), generation: stateGeneration };
  // A new desired state supersedes a retry and should not wait for its backoff.
  clearTimeout(retryTimer);
  retryTimer = undefined;
  retryDelay = 250;
  if (!sendInFlight) {
    void drainStateQueue();
  }
}

async function drainStateQueue() {
  if (sendInFlight || retryTimer) return;
  sendInFlight = true;
  try {
    while (queuedState) {
      const next = queuedState;
      queuedState = undefined;
      inFlightState = next;
      const delivered = await sendState(next.state, next.message, next.seq);
      inFlightState = undefined;
      if (next.generation !== stateGeneration) continue;
      if (delivered) {
        lastState = next.state;
        lastMessage = next.message;
        retryDelay = 250;
      } else if (!queuedState) {
        // Keep only the newest desired state; retry without requiring another event.
        queuedState = next;
        retryTimer = setTimeout(() => {
          retryTimer = undefined;
          void drainStateQueue();
        }, retryDelay);
        retryTimer.unref?.();
        retryDelay = Math.min(retryDelay * 2, 5000);
        break;
      }
    }
  } finally {
    inFlightState = undefined;
    sendInFlight = false;
    if (queuedState && !retryTimer) {
      void drainStateQueue();
    }
  }
}

let rootSession = false;
let agentActive = false;
let blockedCount = 0;
let blockedMessage;
let lastState;
let lastMessage;

function desiredState() {
  if (blockedCount > 0) {
    return { state: "blocked", message: blockedMessage };
  }
  if (agentActive) {
    return { state: "working", message: undefined };
  }
  return { state: "idle", message: undefined };
}

function publishState(force = false) {
  if (!rootSession || !enabled()) return;
  const next = desiredState();
  // Compare against the latest pending state first: an older in-flight update
  // may still overwrite a previously delivered state.
  const pending = queuedState ?? (inFlightState?.generation === stateGeneration ? inFlightState : undefined);
  if (!force && next.state === (pending?.state ?? lastState) && next.message === (pending ? pending.message : lastMessage)) {
    return;
  }
  queueState(next.state, next.message);
}

function sendJson(obj, cb) {
  process.stdout.write(`${JSON.stringify(obj)}\n`, cb);
}

async function dispatch(msg) {
  if (!msg || typeof msg !== "object" || typeof msg.method !== "string") {
    return;
  }

  const reqId = msg.id;
  const method = msg.method;
  const params = msg.params ?? {};

  try {
    if (method === "initialize") {
      const cfg = params.config ?? {};
      if (typeof cfg.agent === "string" && cfg.agent.trim()) {
        agentName = cfg.agent.trim();
      }
      if (typeof cfg.source === "string" && cfg.source.trim()) {
        sourceName = cfg.source.trim();
      }
      if (typeof cfg.resume_command === "string") {
        const trimmed = cfg.resume_command.trim();
        if (!trimmed) {
          resumeCommand = "";
        } else if (!trimmed.includes("/") && !trimmed.includes("\\")) {
          resumeCommand = trimmed;
        }
      }
      if (typeof cfg.herdr_env === "string") {
        herdrEnv = cfg.herdr_env;
      }
      if (typeof cfg.socket_path === "string" && cfg.socket_path.trim()) {
        socketPath = cfg.socket_path.trim();
      }
      if (typeof cfg.pane_id === "string" && cfg.pane_id.trim()) {
        paneId = cfg.pane_id.trim();
      }
      updateSessionRef(params);

      if (reqId !== undefined) {
        sendJson({
          jsonrpc: "2.0",
          id: reqId,
          result: {
            ok: true,
            name: "herdr-agent-state",
            version: VERSION,
          },
        });
      }
      return;
    }

    if (method === "shutdown") {
      rootSession = false;
      resetStateQueue();
      if (reqId !== undefined) {
        sendJson({ jsonrpc: "2.0", id: reqId, result: { ok: true } }, () => process.exit(0));
      } else {
        process.exit(0);
      }
      return;
    }

    if (method === "event/session_start") {
      resetStateQueue();
      rootSession = params.mode === undefined || params.mode === "tui";
      blockedCount = 0;
      blockedMessage = undefined;
      agentActive = false;
      updateSessionRef(params);
      if (rootSession && enabled()) {
        await reportSession(typeof params.reason === "string" ? params.reason : undefined);
        publishState(true);
      }
      if (reqId !== undefined) {
        sendJson({ jsonrpc: "2.0", id: reqId, result: { ok: true } });
      }
      return;
    }

    if (method === "event/before_turn") {
      if (rootSession && enabled()) {
        updateSessionRef(params);
        void reportSession();
        agentActive = true;
        publishState();
      }
      if (reqId !== undefined) {
        sendJson({ jsonrpc: "2.0", id: reqId, result: {} });
      }
      return;
    }

    if (method === "event/ui_prompt_start") {
      if (rootSession && enabled()) {
        blockedCount += 1;
        const label =
          (typeof params.title === "string" && params.title.trim()) ||
          (typeof params.kind === "string" && params.kind.trim()) ||
          undefined;
        blockedMessage = label;
        publishState();
      }
      if (reqId !== undefined) {
        sendJson({ jsonrpc: "2.0", id: reqId, result: { ok: true } });
      }
      return;
    }

    if (method === "event/ui_prompt_end") {
      if (rootSession && enabled()) {
        blockedCount = Math.max(0, blockedCount - 1);
        blockedMessage = undefined;
        publishState();
      }
      if (reqId !== undefined) {
        sendJson({ jsonrpc: "2.0", id: reqId, result: { ok: true } });
      }
      return;
    }

    if (method === "event/agent_settled") {
      if (rootSession && enabled()) {
        agentActive = false;
        publishState();
      }
      if (reqId !== undefined) {
        sendJson({ jsonrpc: "2.0", id: reqId, result: { ok: true } });
      }
      return;
    }

    if (method === "event/session_shutdown") {
      rootSession = false;
      resetStateQueue();
      agentActive = false;
      blockedCount = 0;
      blockedMessage = undefined;
      if (reqId !== undefined) {
        sendJson({ jsonrpc: "2.0", id: reqId, result: { ok: true } });
      }
      return;
    }

    if (reqId !== undefined) {
      sendJson({ jsonrpc: "2.0", id: reqId, result: {} });
    }
  } catch (err) {
    process.stderr.write(
      `[herdr-agent-state] error handling ${method}: ${err instanceof Error ? err.message : String(err)}\n`
    );
    if (reqId !== undefined) {
      sendJson({
        jsonrpc: "2.0",
        id: reqId,
        error: { code: -32000, message: err instanceof Error ? err.message : String(err) },
      });
    }
  }
}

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
      process.stderr.write("[herdr-agent-state] ignored malformed JSON-RPC line\n");
      continue;
    }
    void dispatch(msg);
  }
});

process.stdin.on("end", () => process.exit(0));
