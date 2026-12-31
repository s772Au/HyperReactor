#!/usr/bin/env node
// Fake device adapter for the kernel's adapter tests (kernel/tests/adapter.rs).
//
// Speaks the NDJSON device protocol on stdin/stdout. Besides answering every
// request of docs/ADAPTER-PROTOCOL.md it can delay, pause or stop its reads
// and exit, and it can emit arbitrary lines through `eval`, so the kernel
// side can be tested against stalls, priority and stream loss.
//
// Options:
//   --read-delay-ms N   wait N ms before reading each line after the first
//   --pause-after N     after reading N lines, stop reading for --pause-ms
//   --pause-ms N        length of that pause (default 0)
//   --stall-after N     stop reading for good after N lines
//   --exit-after-ms N   with --stall-after: exit with code 7 after N ms
//   --ignore-hello      read hello and never answer it
//   --refuse-hello      exit with code 3 when hello arrives
//   --ignore-bye        read bye and stay alive (the transport must time out)
//   --heartbeat <path>  rewrite this file every 20 ms while the process lives
//   --fail-start        report an estop, write one stderr line, exit with 1
//   --linger-file PATH  start a helper holding PATH and both output pipes before hello
import { parseArgs } from "node:util";
import { openSync, writeFileSync, writeSync } from "node:fs";
import { fork } from "node:child_process";
import { once } from "node:events";

const { values } = parseArgs({
  options: {
    "read-delay-ms": { type: "string" },
    "pause-after": { type: "string" },
    "pause-ms": { type: "string" },
    "stall-after": { type: "string" },
    "exit-after-ms": { type: "string" },
    "ignore-hello": { type: "boolean" },
    "refuse-hello": { type: "boolean" },
    "ignore-bye": { type: "boolean" },
    heartbeat: { type: "string" },
    "fail-start": { type: "boolean" },
    "linger-file": { type: "string" },
    "hold-file": { type: "string" },
  },
});

if (values["hold-file"]) {
  const marker = openSync(values["hold-file"], "wx");
  writeSync(marker, "ready");
  process.send("ready");
  process.disconnect();
  // Bound the fixture's lifetime even when the parent fails to clean up.
  await new Promise((resolve) => setTimeout(resolve, 10000));
  writeSync(marker, "-expired");
  process.exit(0);
}
if (values["linger-file"]) {
  const helper = fork(new URL(import.meta.url), ["--hold-file", values["linger-file"]], {
    stdio: ["ignore", "inherit", "inherit", "ipc"],
    // Model a helper with its own lifetime. The adapter itself must not
    // clean it up for us when it exits. On Unix it has to stay in the
    // adapter's process group, which is what the transport kills as a
    // whole; on Windows the Job Object owns it regardless of the flag, so
    // keep the detached flag there only.
    detached: process.platform === "win32",
    windowsHide: true,
  });
  await once(helper, "message");
  helper.unref();
}
const readDelayMs = Number(values["read-delay-ms"] ?? 0);
const pauseAfter = Number(values["pause-after"] ?? Infinity);
const pauseMs = Number(values["pause-ms"] ?? 0);
const stallAfter = Number(values["stall-after"] ?? Infinity);
const exitAfterMs =
  values["exit-after-ms"] === undefined ? null : Number(values["exit-after-ms"]);

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const now = () => Number(process.hrtime.bigint());
const write = (object) => process.stdout.write(JSON.stringify(object) + "\n");
const log = (level, msg) => write({ type: "log", level, msg });

let linesRead = 0;
let epoch = 1;
let revision = 1;
let stopped = false;
const acts = new Map();
const queue = [];
let pumping = false;

if (values.heartbeat) {
  setInterval(() => {
    try {
      writeFileSync(values.heartbeat, String(Date.now()));
    } catch (error) {
      /* the file is gone */
    }
  }, 20);
}
if (values["fail-start"]) {
  process.stderr.write("fatal: cannot open page\n");
  write({ type: "estop", reason: "startup failed: no page" });
  setTimeout(() => process.exit(1), 30);
}

const scene = () => ({
  url: "http://fixture.invalid/",
  title: "Echo fixture",
  foreground: true,
  visible: true,
  viewport: { w: 1280, h: 720, dpr: 1 },
  epoch,
  revision,
});

function writeAct(id, status, code, detail, started, finished) {
  const receipt = {
    id,
    type: "act",
    status,
    detail,
    started_ns: started,
    finished_ns: finished,
  };
  if (code) receipt.code = code;
  write(receipt);
}

async function runAct(job) {
  const { id, msg } = job;
  const decided = now();
  if (stopped) {
    return writeAct(id, "rejected", "estop", "the device is stopped", decided, decided);
  }
  if (Number.isInteger(msg.ttl_ms) && decided - job.received > msg.ttl_ms * 1e6) {
    return writeAct(id, "rejected", "expired", "the request waited too long", decided, decided);
  }
  if (msg.epoch !== epoch) {
    return writeAct(
      id,
      "rejected",
      "epoch_mismatch",
      `the scene epoch is ${epoch}`,
      decided,
      decided,
    );
  }
  log("info", `act ${id} started`);
  const started = now();
  await sleep(Number(msg.hold_ms) || 0);
  const detail = JSON.stringify({
    window: msg.window ?? null,
    restore: msg.restore ?? false,
    // A drag also reports the origin it was given, as the device read it:
    // `from` is absent (or null) for an object drag.
    ...(msg.op === "drag" ? { from: msg.from ?? null, object_id: msg.object_id ?? null } : {}),
  });
  writeAct(id, "applied", null, detail, started, now());
}

async function pump() {
  if (pumping) return;
  pumping = true;
  while (queue.length) {
    const job = queue.shift();
    if (job.state !== "queued") continue;
    job.state = "running";
    await runAct(job);
    job.state = "done";
    acts.delete(job.id);
  }
  pumping = false;
}

function estop(reason) {
  if (!stopped) log("warn", `estop after ${linesRead} lines: ${reason}`);
  stopped = true;
  const decided = now();
  for (const job of queue.splice(0)) {
    if (job.state !== "queued") continue;
    job.state = "done";
    acts.delete(job.id);
    writeAct(job.id, "rejected", "estop", `estop: ${reason}`, decided, decided);
  }
}

function cancel(id, msg) {
  const cancelled = [];
  const decided = now();
  for (const target of Array.isArray(msg.ids) ? msg.ids : []) {
    const job = acts.get(target);
    if (!job || job.state !== "queued") continue;
    job.state = "done";
    acts.delete(target);
    const index = queue.indexOf(job);
    if (index >= 0) queue.splice(index, 1);
    cancelled.push(target);
    writeAct(target, "rejected", "cancelled", "cancelled before start", decided, decided);
  }
  write({ id, type: "cancel", cancelled });
}

async function evaluate(id, msg) {
  const args = Array.isArray(msg.args) ? msg.args : [];
  switch (msg.expr) {
    case "sleep":
      await sleep(Number(args[0]) || 0);
      break;
    case "sleep-emit":
      await sleep(Number(args[0]) || 0);
      write({ type: "event", ...args[1] });
      break;
    case "emit":
      write({ type: "event", ...args[0] });
      break;
    case "stderr":
      // Raw bytes per line, so tests can send any encoding.
      for (const line of args[0] ?? []) {
        process.stderr.write(Buffer.concat([Buffer.from(line), Buffer.from("\n")]));
      }
      break;
    case "raw":
      process.stdout.write(String(args[0]) + "\n");
      break;
    case "estop":
      write({ type: "estop", reason: String(args[0] ?? "") });
      break;
    case "bump-epoch":
      epoch += 1;
      revision += 1;
      write({ type: "event", kind: "scene", ...scene() });
      break;
    case "echo":
      write({ id, type: "eval", value: args });
      return;
    case "exit":
      process.exit(Number(args[0]) || 0);
      return;
    case "exit-after-flush":
      // The last scene response must be in the pipe before the device exits.
      process.stdout.write("", () => process.exit(7));
      return;
    default:
      break;
  }
  write({ id, type: "eval", value: null });
}

async function handle(line) {
  const text = line.trim();
  if (!text) return;
  let msg;
  try {
    msg = JSON.parse(text);
  } catch {
    return log("warn", `malformed request: ${text.slice(0, 80)}`);
  }
  if (!msg || typeof msg !== "object" || Array.isArray(msg)) {
    return log("warn", "request is not an object");
  }
  if (msg.type === "estop") return estop(String(msg.reason ?? ""));
  if (!Number.isInteger(msg.id)) {
    return log("warn", `request without integer id: ${msg.type}`);
  }
  const { id } = msg;
  switch (msg.type) {
    case "hello":
      if (values["refuse-hello"]) process.exit(3);
      if (values["ignore-hello"]) return;
      return write({
        id,
        type: "hello",
        caps: {
          device: "echo",
          version: "1.0.0",
          ops: [
            "click",
            "dblclick",
            "fill",
            "press",
            "key_down",
            "key_up",
            "hold_key",
            "hold_button",
            "move",
            "drag",
            "scroll",
            "hover",
            "focus",
            "virtual_click",
          ],
          formats: ["jpeg"],
          scales: ["css", "device"],
          events: ["scene", "dialog", "console", "user_input", "navigation"],
          max_candidates: 128,
        },
        clock_ns: now(),
      });
    case "scene":
      return write({ id, type: "scene", ...scene(), future_field: { ignored: true } });
    case "capture": {
      const roi = msg.roi ?? null;
      const format = msg.format ?? "jpeg";
      const payload = Buffer.from(
        JSON.stringify({
          roi,
          scale: msg.scale ?? "css",
          format,
          quality: msg.quality ?? 90,
        }),
      );
      const started = now();
      await sleep(1);
      return write({
        id,
        type: "capture",
        frame: {
          w: roi?.width ?? 1280,
          h: roi?.height ?? 720,
          format,
          bytes: payload.toString("base64"),
        },
        started_ns: started,
        finished_ns: now(),
      });
    }
    case "candidates":
      return write({
        id,
        type: "candidates",
        items: [
          { object_id: 1, kind: "button", label: "One", x: 10, y: 20, w: 30, h: 40, selected: false, generation: epoch },
          { object_id: 2, kind: "field", label: "Two", x: 50, y: 60, w: 70, h: 80, selected: true, generation: epoch },
        ],
      });
    case "act": {
      const job = { id, msg, state: "queued", received: now() };
      acts.set(id, job);
      queue.push(job);
      return pump();
    }
    case "release":
      return write({ id, type: "release", released: [] });
    case "eval":
      return evaluate(id, msg);
    case "cancel":
      return cancel(id, msg);
    case "bye":
      log("info", "bye");
      if (values["ignore-bye"]) {
        // A device that does not honour the goodbye. Only the transport's
        // shutdown timeout ends it, and it must take the helper with it.
        setTimeout(() => process.exit(9), 60_000);
        return;
      }
      return process.stdout.write(JSON.stringify({ id, type: "bye" }) + "\n", () => process.exit(0));
    default:
      return write({
        id,
        type: msg.type,
        error: { code: "unknown_type", message: `unknown request type ${msg.type}` },
      });
  }
}

async function* lines() {
  let buffer = "";
  for await (const chunk of process.stdin) {
    buffer += chunk;
    let index;
    while ((index = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, index);
      buffer = buffer.slice(index + 1);
      linesRead += 1;
      yield line;
      if (linesRead >= stallAfter) {
        log("warn", `stalled after ${linesRead} lines`);
        if (exitAfterMs !== null) {
          setTimeout(() => {
            log("warn", `exiting after ${linesRead} lines`);
            setTimeout(() => process.exit(7), 30);
          }, exitAfterMs);
        }
        return;
      }
      if (linesRead === pauseAfter) {
        log("info", `paused reading after ${linesRead} lines`);
        await sleep(pauseMs);
      }
      if (readDelayMs > 0) await sleep(readDelayMs);
    }
  }
}

// A device that fails to start never serves a request.
if (!values["fail-start"]) {
  for await (const line of lines()) {
    handle(line).catch((error) => log("warn", `handler failed: ${error.message}`));
  }
}
