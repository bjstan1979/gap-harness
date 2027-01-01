import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { mkdtemp, rm } from "node:fs/promises";
import { fileURLToPath } from "node:url";

const plugin = fileURLToPath(new URL("./plugin.mjs", import.meta.url));
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(predicate, description, timeout = 5000) {
  const end = Date.now() + timeout;
  while (Date.now() < end) {
    if (predicate()) return;
    await sleep(20);
  }
  assert.fail(`timed out waiting for ${description}`);
}

async function fixture(t, handler) {
  if (process.platform === "win32") {
    t.skip("test uses Unix domain sockets");
    return;
  }
  const dir = await mkdtemp(path.join(os.tmpdir(), "herdr-state-"));
  const socketPath = path.join(dir, "herdr.sock");
  const requests = [];
  const server = net.createServer((socket) => {
    let data = "";
    socket.on("error", () => {});
    socket.on("data", (chunk) => {
      data += chunk;
      if (!data.includes("\n")) return;
      const request = JSON.parse(data.slice(0, data.indexOf("\n")));
      requests.push(request);
      handler(socket, request);
    });
  });
  const listen = () => new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(socketPath, () => {
      server.off("error", reject);
      resolve();
    });
  });
  const child = spawn(process.execPath, [plugin], { stdio: ["pipe", "pipe", "pipe"] });
  let output = "";
  child.stdout.on("data", (chunk) => { output += chunk; });
  const send = (method, params = {}, id = undefined) => {
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params, id })}\n`);
  };
  t.after(async () => {
    child.kill();
    await new Promise((resolve) => child.once("exit", resolve));
    if (server.listening) await new Promise((resolve) => server.close(resolve));
    await rm(dir, { recursive: true, force: true });
  });
  send("initialize", { config: { herdr_env: "1", socket_path: socketPath, pane_id: "p" } }, 1);
  await waitFor(() => output.includes('"id":1'), "initialize");
  return { send, listen, requests };
}

const acknowledge = (socket, request) => {
  socket.end(`${JSON.stringify({ id: request.id, result: { ok: true } })}\n`);
};
const states = (requests) => requests.filter((r) => r.method === "pane.report_agent");

test("retries the same desired state after the socket becomes available", async (t) => {
  const f = await fixture(t, acknowledge);
  if (!f) return;
  f.send("event/session_start");
  // The first two attempts fail before the server is started.
  await sleep(150);
  await f.listen();
  await waitFor(() => states(f.requests).some((r) => r.params.state === "idle"), "retried idle");
  const count = states(f.requests).length;
  f.send("event/agent_settled");
  await sleep(400);
  assert.equal(states(f.requests).length, count, "delivered state is deduplicated");
});

test("new state supersedes failed state and is retried without another event", async (t) => {
  const f = await fixture(t, acknowledge);
  if (!f) return;
  f.send("event/session_start");
  await sleep(100);
  f.send("event/before_turn");
  f.send("event/ui_prompt_start", { title: "Approve?" });
  await sleep(100);
  await f.listen();
  await waitFor(() => states(f.requests).some((r) => r.params.state === "blocked"), "retried blocked");
  const reports = states(f.requests);
  assert.equal(reports.at(-1).params.message, "Approve?");
  assert.ok(!reports.some((r) => r.params.state === "working"));
});

test("error responses do not mark a state delivered and shutdown cancels retry", async (t) => {
  let rejectState = true;
  const f = await fixture(t, (socket, request) => {
    if (request.method === "pane.report_agent" && rejectState) {
      socket.end(`${JSON.stringify({ id: request.id, error: { message: "unavailable" } })}\n`);
    } else {
      acknowledge(socket, request);
    }
  });
  if (!f) return;
  await f.listen();
  f.send("event/session_start");
  await waitFor(() => states(f.requests).length >= 2, "failed attempts");
  rejectState = false;
  await waitFor(() => states(f.requests).length >= 3, "retry after error");
  f.send("event/before_turn");
  await waitFor(() => states(f.requests).some((r) => r.params.state === "working"), "working");
  rejectState = true;
  f.send("event/agent_settled");
  await waitFor(() => states(f.requests).filter((r) => r.params.state === "idle").length >= 4, "failed idle");
  f.send("event/session_shutdown");
  await sleep(700);
  const count = states(f.requests).length;
  await sleep(600);
  assert.equal(states(f.requests).length, count, "shutdown stops retries");
});

test("returning to the last delivered state supersedes an in-flight state", async (t) => {
  let releaseWorking;
  const f = await fixture(t, (socket, request) => {
    if (request.method === "pane.report_agent" && request.params.state === "working") {
      releaseWorking = () => acknowledge(socket, request);
    } else {
      acknowledge(socket, request);
    }
  });
  if (!f) return;
  await f.listen();
  f.send("event/session_start");
  await waitFor(() => states(f.requests).some((r) => r.params.state === "idle"), "initial idle");
  f.send("event/before_turn");
  await waitFor(() => releaseWorking, "in-flight working");
  f.send("event/agent_settled");
  await sleep(50);
  releaseWorking();
  await waitFor(() => states(f.requests).length >= 3, "final idle");
  assert.deepEqual(states(f.requests).map((r) => r.params.state), ["idle", "working", "idle"]);
});
