#!/usr/bin/env node
// Wave2 process-level acceptance extension of the W9 synthetic stdio adapter: adds deterministic raw RGBA captures gated by control.change_file so real hr-host frame_change watchers can be exercised. Original W9 JPEG behaviour follows.
// docs/ADAPTER-PROTOCOL.md. It never opens a browser or a network socket.
//
// The control file is named by the --url argument:
//   w9-synthetic://device?ctl=<percent-encoded absolute path>
// Control fields (all optional):
//   journal            absolute path of the JSONL journal this adapter appends
//   viewport           {w,h,dpr} (default 64x48, dpr 1)
//   hold               {ops:[...], count:N, until:"<gate file>"} acts held until
//                      the gate exists, or an estop arrives
//   no_ack             {ops:[...], count:N} acts that are never answered
//   scene_change_file  when this file appears the epoch bumps and the adapter
//                      emits an active scene event
//   estop_reply        false keeps a held act unanswered on estop (default true
//                      for held acts; no-ack acts are never answered)
//   drop_after_act     follow the first answered act by closing stdout (device lost)
import { parseArgs } from "node:util";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const { values } = parseArgs({
  options: {
    url: { type: "string" },
    headless: { type: "boolean" },
  },
  allowPositionals: true,
});
const now = () => Number(process.hrtime.bigint());
function write(object) {
  process.stdout.write(JSON.stringify(object) + "\n");
}
const url = values.url ?? "";
let control = {};
try {
  const parsed = new URL(url);
  const ctl = parsed.searchParams.get("ctl");
  if (ctl) control = JSON.parse(readFileSync(ctl, "utf8"));
} catch (error) {
  process.stderr.write("w9-device: cannot read control: " + error.message + "\n");
}
const viewport = control.viewport ?? { w: 64, h: 48, dpr: 1 };
const framesDir = join(dirname(fileURLToPath(import.meta.url)), "w9-frames");
const changeFile = control.change_file ?? null;
const changeFrames = {
  static: "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQH/2wBDAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQH/wAARCAAwAEADAREAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD+R+v2g/HwoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKACgAoAKAP/Z",
  changed: "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQH/2wBDAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQH/wAARCAAwAEADAREAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD+R+v2g/HwoAKACgAoAKACgAoAKAP2Qr/G8/70D43/AGtf+af/APc1/wDut1/ZH0Sv+bgf92p/78h/gv8Atuv+cZP+80f/AAJz43r+yD/BcKACgAoAKACgD7I/4a1/6p//AOXX/wDg3X8b/wDEpX/VwP8AzVP/AMZD/ej/AIrdf9Yyf+do/wDyTnjfxb+Lf/C0v+Ef/wCKf/sL+wv7V/5iv9p/av7T/s3/AKhun+R5H9n/APTbzfO/5Z+X8/7J4SeEn/ELf9YP+Mg/t3+3f7K/5lX9mfVf7M/tL/qZZh7f2/8AaH/Tn2Xsf+XntPc/gv6bv03f+JyP+IY/8ax/4hz/AMQ5/wBdP+a0/wBb/wC2f9b/APVP/qk+F/7O/s7/AFX/AOo7639e/wCYb6t/tHjdfsh/BYUAFABQAUAFABQAUAFABQAUAFABQAUAFABQAUAFABQAUAFABQAUAFABQAUAFABQAUAf/9k=",
};

let rawSeq = 0;
function journal(event, fields = {}) {
  if (!control.journal) return;
  try {
    appendFileSync(
      control.journal,
      JSON.stringify({ t_ns: String(now()), wall_ms: Date.now(), event, ...fields }) + "\n",
    );
  } catch {
    /* the journal is diagnostic only */
  }
}
journal("adapter_start", { pid: process.pid, viewport });

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
async function waitForFile(path, limitMs = 120000) {
  const deadline = Date.now() + limitMs;
  while (Date.now() < deadline) {
    if (existsSync(path)) return true;
    await sleep(5);
  }
  return false;
}

let epoch = 1;
let revision = 1;
let stopped = false;
let linesRead = 0;
let holdLeft = control.hold ? Number(control.hold.count ?? 1) : 0;
let noAckLeft = control.no_ack ? Number(control.no_ack.count ?? 1) : 0;
let sceneChanged = false;
let dropped = false;
const queue = [];
let pumping = false;
const current = new Map();
const held = new Set();

let sceneState = {
  url: control.scene?.url ?? "https://safe.w9.test/page",
  title: control.scene?.title ?? "W9 synthetic device",
};
const scene = () => ({
  url: sceneState.url,
  title: sceneState.title,
  foreground: true,
  visible: true,
  viewport: { w: viewport.w, h: viewport.h, dpr: viewport.dpr },
  epoch,
  revision,
});

function replyAct(id, op, status, code, detail, started) {
  const receipt = {
    id,
    type: "act",
    status,
    detail,
    started_ns: started,
    finished_ns: now(),
  };
  if (code) receipt.code = code;
  journal("act_reply", { id, op, status, code: code ?? null, detail });
  write(receipt);
}

async function runAct(job) {
  const { id, msg, op } = job;
  const started = now();
  job.state = "running";
  journal("act_started", { id, op, at: msg.at ?? null, from: msg.from ?? null });
  if (job.neverAck) {
    // No receipt at all: the host has an effect in flight with no deadline.
    journal("act_no_ack", { id, op });
    await new Promise(() => {});
  }
  // The epoch is checked when this act starts, before any hold below. An act
  // that already started keeps its own result across a later scene change;
  // acts queued behind it start afterwards and see the new epoch.
  if (stopped) {
    return replyAct(id, op, "rejected", "estop", "the device is stopped", started);
  }
  if (Number.isInteger(msg.ttl_ms) && started - job.received > msg.ttl_ms * 1e6) {
    return replyAct(id, op, "rejected", "expired", "the request waited too long", started);
  }
  if (msg.epoch !== epoch) {
    journal("act_rejected", { id, op, code: "epoch_mismatch", epochAtSend: msg.epoch, epochNow: epoch });
    return replyAct(
      id,
      op,
      "rejected",
      "epoch_mismatch",
      "the scene epoch changed while the act waited",
      started,
    );
  }
  if (job.holdUntil) {
    journal("act_held", { id, op, until: job.holdUntil });
    const gate = await Promise.race([
      waitForFile(job.holdUntil).then(() => "gate"),
      job.interrupted.then(() => "interrupted"),
    ]);
    if (stopped || gate === "interrupted") {
      if (control.estop_reply === false) {
        journal("act_uncertain_unanswered", { id, op });
        await new Promise(() => {});
      }
      held.delete(id);
      return replyAct(id, op, "uncertain", "estop", "estop interrupted the held act", started);
    }
    held.delete(id);
  }
  if (Number(msg.hold_ms) > 0) await sleep(Number(msg.hold_ms));
  journal("act_applied", { id, op, at: msg.at ?? null, from: msg.from ?? null, text: msg.text ?? null });
  replyAct(id, op, "applied", null, JSON.stringify({ at: msg.at ?? null, op }), started);
  if (control.drop_after_act && !dropped) {
    dropped = true;
    journal("adapter_lost", { after: id });
    process.stdout.end();
    setTimeout(() => process.exit(9), 20);
  }
}

async function pump() {
  if (pumping) return;
  pumping = true;
  while (queue.length) {
    const job = queue.shift();
    if (job.state !== "queued") continue;
    current.set(job.id, job);
    try {
      await runAct(job);
    } finally {
      current.delete(job.id);
      job.state = "done";
    }
  }
  pumping = false;
}

function onEstop(reason) {
  journal("estop_received", { reason, stoppedBefore: stopped });
  if (!stopped) {
    stopped = true;
    const decided = now();
    for (const job of queue.splice(0)) {
      if (job.state !== "queued") continue;
      job.state = "done";
      journal("act_reply", { id: job.id, op: job.op, status: "rejected", code: "estop", detail: "queued at estop" });
      write({
        id: job.id,
        type: "act",
        status: "rejected",
        code: "estop",
        detail: "estop: " + reason,
        started_ns: decided,
        finished_ns: decided,
      });
    }
    for (const job of current.values()) {
      if (job.holdUntil) job.interruptedResolve?.();
    }
  }
  // The protocol keeps release requests served after estop. We report no
  // held input: this synthetic device never presses anything physically.
}

function onCancel(id, msg) {
  const cancelled = [];
  const decided = now();
  for (const target of Array.isArray(msg.ids) ? msg.ids : []) {
    const job = queue.find((entry) => entry.id === target && entry.state === "queued");
    if (!job) continue;
    job.state = "done";
    queue.splice(queue.indexOf(job), 1);
    cancelled.push(target);
    journal("act_reply", { id: target, op: job.op, status: "rejected", code: "cancelled", detail: "cancelled before start" });
    write({
      id: target,
      type: "act",
      status: "rejected",
      code: "cancelled",
      detail: "cancelled before start",
      started_ns: decided,
      finished_ns: decided,
    });
  }
  journal("cancel", { ids: msg.ids ?? [], cancelled });
  write({ id, type: "cancel", cancelled });
}

function frameFor(w, h) {
  const path = join(framesDir, "frame-" + w + "x" + h + ".jpg");
  if (!existsSync(path)) return null;
  return readFileSync(path);
}

function handleLine(line) {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch {
    return;
  }
  if (!msg || typeof msg !== "object" || Array.isArray(msg)) return;
  if (msg.type === "estop") {
    onEstop(String(msg.reason ?? ""));
    return;
  }
  if (!Number.isInteger(msg.id)) return;
  const { id } = msg;
  switch (msg.type) {
    case "hello":
      return write({
        id,
        type: "hello",
        caps: {
          device: "w9-synthetic",
          version: "1.0.0",
          protocol: "hyperreactor-adapter/1",
          ops: ["click", "dblclick", "fill", "press", "key_down", "key_up", "hold_key", "hold_button", "move", "drag", "scroll", "hover", "focus", "virtual_click"],
          formats: ["jpeg", "raw"],
          scales: ["css", "device"],
          events: ["scene"],
          eval_props: [],
          limits: { candidates: 128, eval_matches: 0 },
        },
        clock_ns: now(),
      });
    case "scene":
      journal("scene_read", { epoch, revision });
      return write({ id, type: "scene", ...scene() });
    case "capture": {
      const dpr = viewport.dpr;
      const scale = msg.scale ?? "css";
      const roi = msg.roi ?? { x: 0, y: 0, width: viewport.w, height: viewport.h };
      const w = roi.width;
      const h = roi.height;
      const started = now();
      if ((msg.format ?? "jpeg") === "raw") {
        rawSeq += 1;
        const changed = changeFile ? existsSync(changeFile) : false;
        const pixels = Buffer.alloc(w * h * 4);
        for (let y = 0; y < h; y++) {
          for (let x = 0; x < w; x++) {
            const i = (y * w + x) * 4;
            let r = 20, g = 40, b = 60;
            if (changed && x >= 8 && x < 20 && y >= 8 && y < 20) {
              r = 240; g = 20; b = 20;
            }
            pixels[i] = r; pixels[i + 1] = g; pixels[i + 2] = b; pixels[i + 3] = 255;
          }
        }
        journal("raw_capture", { seq: rawSeq, w, h, format: "raw", changed, scale, roi });
        return write({
          id,
          type: "capture",
          frame: { w, h, format: "raw", bytes: pixels.toString("base64") },
          geometry: {
            roi,
            origin_dev: { x: roi.x * (scale === "device" ? dpr : 1), y: roi.y * (scale === "device" ? dpr : 1) },
            scale,
            dpr,
            width: w,
            height: h,
            viewport: { w: viewport.w, h: viewport.h },
          },
          started_ns: started,
          finished_ns: now(),
        });
      }
      if (control.change_file && w === 64 && h === 48) {
        const changed = existsSync(changeFile);
        const seq = ++rawSeq;
        journal("change_capture", { seq, w, h, format: "jpeg", changed, scale, roi });
        return write({
          id,
          type: "capture",
          frame: { w, h, format: "jpeg", bytes: changed ? changeFrames.changed : changeFrames.static },
          geometry: {
            roi,
            origin_dev: { x: roi.x * (scale === "device" ? dpr : 1), y: roi.y * (scale === "device" ? dpr : 1) },
            scale,
            dpr,
            width: w,
            height: h,
            viewport: { w: viewport.w, h: viewport.h },
          },
          started_ns: started,
          finished_ns: now(),
        });
      }
            const bytes = frameFor(w, h);
      if (!bytes) {
        journal("capture_failed", { roi, code: "unsupported_size" });
        return write({ id, type: "capture", error: { code: "capture_failed", message: "no synthetic frame for " + w + "x" + h } });
      }
      journal("capture", { roi: msg.roi ?? null, scale, format: msg.format ?? "jpeg", w, h });
      return write({
        id,
        type: "capture",
        frame: { w, h, format: "jpeg", bytes: bytes.toString("base64") },
        geometry: {
          roi,
          origin_dev: { x: roi.x * (scale === "device" ? dpr : 1), y: roi.y * (scale === "device" ? dpr : 1) },
          scale,
          dpr,
          width: w,
          height: h,
          viewport: { w: viewport.w, h: viewport.h },
        },
        started_ns: started,
        finished_ns: now(),
      });
    }
    case "candidates":
      return write({ id, type: "candidates", items: [] });
    case "act": {
      const op = String(msg.op ?? "");
      const job = { id, msg, op, state: "queued", received: now() };
      const holdSpec = control.hold;
      const noAckSpec = control.no_ack;
      if (holdSpec && holdSpec.ops?.includes(op) && holdLeft > 0) {
        holdLeft -= 1;
        job.holdUntil = holdSpec.until;
        job.interrupted = new Promise((resolve) => {
          job.interruptedResolve = resolve;
        });
      }
      if (noAckSpec && noAckSpec.ops?.includes(op) && noAckLeft > 0) {
        noAckLeft -= 1;
        job.neverAck = true;
      }
      if (job.holdUntil) held.add(id);
      journal("act_received", {
        id,
        op,
        at: msg.at ?? null,
        from: msg.from ?? null,
        text: msg.text ?? null,
        epoch: msg.epoch ?? null,
        ttl_ms: msg.ttl_ms ?? null,
        count: msg.count ?? null,
        heldForGate: Boolean(job.holdUntil),
        neverAck: Boolean(job.neverAck),
      });
      queue.push(job);
      return pump().catch((error) => journal("pump_error", { message: String(error) }));
    }
    case "release": {
      journal("release", { keys: msg.keys ?? null, buttons: msg.buttons ?? null });
      return write({ id, type: "release", released: [] });
    }
    case "eval":
      return write({ id, type: "eval", value: null });
    case "cancel":
      return onCancel(id, msg);
    case "bye":
      journal("bye", { acts: linesRead });
      return process.stdout.write(JSON.stringify({ id, type: "bye" }) + "\n", () => process.exit(0));
    default:
      return write({ id, type: msg.type, error: { code: "unknown_type", message: "unknown request type " + msg.type } });
  }
}

if (control.scene_change_file) {
  setInterval(() => {
    if (!sceneChanged && existsSync(control.scene_change_file)) {
      sceneChanged = true;
      epoch += 1;
      revision += 1;
      if (control.scene_change) Object.assign(sceneState, control.scene_change);
      journal("scene_changed", { epoch, revision, url: sceneState.url, title: sceneState.title });
      write({ type: "event", kind: "scene", ...scene() });
    }
  }, 5);
}

let buffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let index;
  while ((index = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, index);
    buffer = buffer.slice(index + 1);
    linesRead += 1;
    try {
      handleLine(line);
    } catch (error) {
      journal("handler_error", { message: String(error) });
    }
  }
});
process.stdin.on("end", () => {
  // The parent closed stdin; give queued writes a moment, then leave.
  setTimeout(() => process.exit(0), 50);
});
