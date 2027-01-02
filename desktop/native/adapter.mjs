// Real Windows desktop stdio adapter (hyperreactor-adapter/1).
// The Node process implements the Host wire protocol; a persistent Windows
// PowerShell Add-Type helper owns the configured window handle, samples its
// state, injects real input with SendInput and captures the client area with
// GDI. The target is fixed at launch and never accepted from the wire.
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const PROTOCOL = "hyperreactor-adapter/1";
export const DEVICE = "native-win32-desktop";
export const TARGET_ID = 1;
export const TARGET_URL = "native://window/1";
export const BUTTONS = Object.freeze(["left", "middle", "right"]);
export const FORMATS = Object.freeze(["jpeg", "png"]);
export const SCALES = Object.freeze(["css", "device"]);
export const OPS = Object.freeze([
  "click", "press", "key_down", "key_up", "hold_key", "hold_button",
  "move", "drag", "scroll", "focus",
]);
export const KEYS = Object.freeze([
  "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M",
  "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
  "0", "1", "2", "3", "4", "5", "6", "7", "8", "9",
  "Backspace", "Tab", "Enter", "Shift", "Control", "Alt", "CapsLock",
  "Escape", "Space", "PageUp", "PageDown", "End", "Home", "Insert",
  "Delete", "Meta", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
  "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
]);
const KEY_SET = new Set(KEYS);
export const CAPS = Object.freeze({
  protocol: PROTOCOL,
  device: DEVICE,
  version: "1",
  engine: { channel: "win32-native", product: "SendInput + GDI desktop helper", version: "1" },
  ops: [...OPS],
  formats: [...FORMATS],
  scales: [...SCALES],
  events: ["scene"],
  eval_props: [],
  limits: { candidates: 0, eval_matches: 0 },
});

export const USAGE = [
  "Usage:",
  "  node desktop/native/adapter.mjs --title \"<exact unique window title>\"",
  "  node desktop/native/adapter.mjs --process <unique process name>",
  "  node desktop/native/adapter.mjs --owned-fixture [--fixture-log <abs path>] [--fixture-trigger <abs path>] [--fixture-step-delay-ms <0..2000>]",
  "The target is fixed at launch. No window title, process name, HWND or other selector is accepted on the wire.",
].join("\n");

export function parseConfig(argv) {
  if (!Array.isArray(argv)) throw new Error("arguments must be an array");
  const config = { mode: null, title: null, processName: null, fixtureLog: null, fixtureTrigger: null, stepDelayMs: 0 };
  let fixtureOptionUsed = false;
  const setMode = (mode, value) => {
    if (config.mode) throw new Error("choose exactly one of --owned-fixture, --title or --process");
    config.mode = mode;
    if (mode === "title") config.title = value;
    if (mode === "process") config.processName = value;
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const value = () => {
      if (i + 1 >= argv.length) throw new Error(arg + " needs a value");
      return argv[++i];
    };
    if (arg === "--owned-fixture") setMode("owned");
    else if (arg === "--title") {
      const v = value();
      if (typeof v !== "string" || v.trim().length === 0) throw new Error("--title must not be empty");
      setMode("title", v);
    } else if (arg === "--process") {
      const v = value();
      if (typeof v !== "string" || v.trim().length === 0) throw new Error("--process must not be empty");
      setMode("process", v);
    } else if (arg === "--fixture-log") {
      const v = value();
      if (typeof v !== "string" || v.length === 0) throw new Error("--fixture-log must not be empty");
      config.fixtureLog = v;
      fixtureOptionUsed = true;
    } else if (arg === "--fixture-trigger") {
      const v = value();
      if (typeof v !== "string" || v.length === 0) throw new Error("--fixture-trigger must not be empty");
      config.fixtureTrigger = v;
      fixtureOptionUsed = true;
    } else if (arg === "--fixture-step-delay-ms") {
      const raw = value();
      const n = Number(raw);
      if (!Number.isSafeInteger(n) || n < 0 || n > 2000) throw new Error("--fixture-step-delay-ms must be an integer from 0 to 2000");
      config.stepDelayMs = n;
      fixtureOptionUsed = true;
    } else {
      throw new Error("unknown argument: " + arg);
    }
  }
  if (!config.mode) throw new Error("one of --owned-fixture, --title or --process is required");
  if (config.mode !== "owned" && fixtureOptionUsed) throw new Error("fixture options require --owned-fixture");
  return config;
}

const defaultOrigin = process.hrtime.bigint();
const defaultNow = () => Number(process.hrtime.bigint() - defaultOrigin);

class BackendTimeout extends Error {
  constructor(cmd) {
    super("native helper command timed out: " + String(cmd && cmd.cmd));
    this.code = "internal";
  }
}
class Refused extends Error {
  constructor(code, detail) {
    super(detail || code);
    this.code = code;
    this.detail = detail || code;
    this.ambiguous = false;
  }
}
class StepFailure extends Error {
  constructor(code, detail, options) {
    super(detail || code);
    this.code = code;
    this.detail = detail || code;
    this.ambiguous = !!(options && options.ambiguous);
  }
}
class ActAbort extends Error {
  constructor(info) {
    super("act aborted: " + String(info && info.kind));
    this.info = info || { kind: "internal" };
  }
}

const TARGET_OPS = new Set(["move", "click", "scroll", "drag"]);
const PRE_INJECTION_CODES = new Set([
  "epoch_mismatch", "not_foreground", "target_hidden", "target_detached",
  "estop", "already_pressed", "not_pressed", "invalid_request", "out_of_viewport",
]);

function isFiniteNumber(value) {
  return typeof value === "number" && Number.isFinite(value);
}

function normalizeState(st) {
  const width = isFiniteNumber(st && st.width) ? st.width : 0;
  const height = isFiniteNumber(st && st.height) ? st.height : 0;
  const dpi = isFiniteNumber(st && st.dpi) ? st.dpi : 0;
  const exists = !!(st && st.exists === true);
  const hasGeometry = exists && width > 0 && height > 0 && dpi > 0;
  const dpr = hasGeometry ? dpi / 96 : 0;
  const viewport = hasGeometry ? { w: Math.ceil(width / dpr), h: Math.ceil(height / dpr), dpr } : null;
  const visible = !!(exists && st.visible === true && hasGeometry);
  const foreground = visible && st.foreground === true;
  return {
    exists,
    visible,
    foreground,
    minimized: !!(st && st.minimized === true),
    title: st && typeof st.title === "string" ? st.title : "",
    width,
    height,
    dpi,
    originX: isFiniteNumber(st && st.originX) ? st.originX : 0,
    originY: isFiniteNumber(st && st.originY) ? st.originY : 0,
    viewport,
  };
}

function statesEqual(a, b) {
  if (!a || !b) return false;
  return a.exists === b.exists && a.visible === b.visible && a.foreground === b.foreground
    && a.minimized === b.minimized && a.title === b.title
    && a.width === b.width && a.height === b.height && a.dpi === b.dpi
    && a.originX === b.originX && a.originY === b.originY;
}

function initialState() {
  return {
    exists: false, visible: false, foreground: false, minimized: false, title: "",
    width: 0, height: 0, dpi: 0, originX: 0, originY: 0, viewport: null,
  };
}

export function isValidByeMessage(message) {
  return Boolean(
    message &&
      typeof message === "object" &&
      !Array.isArray(message) &&
      message.type === "bye" &&
      Number.isSafeInteger(message.id) &&
      message.id >= 1,
  );
}

export function createNativeAdapter({ backend, write, now = defaultNow, options = {} } = {}) {
  if (!backend || typeof backend.call !== "function" || typeof backend.onEvent !== "function") {
    throw new TypeError("a native backend with call() and onEvent() is required");
  }
  if (typeof write !== "function") throw new TypeError("a write function is required");
  const callTimeoutMs = isFiniteNumber(options.callTimeoutMs) && options.callTimeoutMs > 0 ? options.callTimeoutMs : 5000;
  const stepDelayMs = isFiniteNumber(options.stepDelayMs) && options.stepDelayMs >= 0 ? options.stepDelayMs : 0;

  let ready = false;
  let closing = false;
  let closed = false;
  let closedResolve;
  const closedPromise = new Promise((resolve) => { closedResolve = resolve; });
  let stopped = false;
  let stopReason = "";
  let detached = false;
  let helperGone = false;
  let epoch = 0;
  let revision = 0;
  let scene = initialState();
  let cursor = null;
  const held = { keys: new Set(), buttons: new Set() };
  const jobs = new Map();
  let activeJob = null;
  let runningJobPromise = null;
  let deviceChain = Promise.resolve();
  let releaseChain = Promise.resolve();
  let backendClosed = false;
  let backendCloseDone = false;
  let resolveBackendClose;
  const backendClosePromise = new Promise((resolve) => { resolveBackendClose = resolve; });

  function emit(message) {
    try { write(message); } catch (error) {
      process.stderr.write("native desktop adapter: write failed: " + String(error && error.message ? error.message : error) + "\n");
    }
  }
  function log(level, msg) { emit({ type: "log", level, msg }); }
  function replyError(msg, code, message) {
    emit({ type: msg.type, id: msg.id, error: { code, message: message || code } });
  }
  function syncHeld(snapshot) {
    if (!snapshot || typeof snapshot !== "object") return;
    if (Array.isArray(snapshot.keys)) held.keys = new Set(snapshot.keys.filter((k) => typeof k === "string"));
    if (Array.isArray(snapshot.buttons)) held.buttons = new Set(snapshot.buttons.filter((b) => typeof b === "string"));
  }
  function takeTimestamp(value) {
    const n = typeof value === "number" && Number.isFinite(value) ? value : 0;
    return Math.max(0, Math.round(n));
  }
  function writeAct(id, status, code, detail, startedNs, finishedNs) {
    const message = {
      type: "act", id, status, detail: String(detail === undefined || detail === null ? (code || "") : detail),
      started_ns: takeTimestamp(startedNs), finished_ns: takeTimestamp(finishedNs),
    };
    if (code) message.code = code;
    emit(message);
  }
  function sceneEventFields() {
    const fields = {
      type: "event", kind: "scene", epoch, revision,
      visible: scene.visible, foreground: scene.foreground, title: scene.title, url: TARGET_URL,
    };
    if (scene.exists && scene.viewport) fields.viewport = { w: scene.viewport.w, h: scene.viewport.h, dpr: scene.viewport.dpr };
    return fields;
  }
  function emitSceneEvent() {
    if (!ready || closed) return;
    emit(sceneEventFields());
  }
  function currentScene() {
    return {
      type: "scene", url: TARGET_URL, title: scene.title, foreground: scene.foreground, visible: scene.visible,
      viewport: { w: scene.viewport.w, h: scene.viewport.h, dpr: scene.viewport.dpr }, epoch, revision,
    };
  }

  // ------------------------------------------------------------- backend calls
  function replyIsStale(reply) {
    return !!(reply && Number.isSafeInteger(reply.generation) && reply.generation < epoch);
  }
  function syncReplyState(reply) {
    // A reply captured in an older generation (for example a delayed sample
    // reply arriving after a newer state event) must not roll back held/cursor.
    if (!reply || replyIsStale(reply)) return;
    if (reply.held) syncHeld(reply.held);
    if (reply.cursor && isFiniteNumber(reply.cursor.x) && isFiniteNumber(reply.cursor.y)) {
      cursor = { x: reply.cursor.x, y: reply.cursor.y };
    }
  }
  function rawCall(cmd, timeoutMs) {
    const limit = timeoutMs === undefined ? callTimeoutMs : timeoutMs;
    return new Promise((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled) return;
        settled = true;
        reject(new BackendTimeout(cmd));
      }, limit);
      if (typeof timer.unref === "function") timer.unref();
      let pending;
      try { pending = Promise.resolve(backend.call(cmd)); }
      catch (error) { pending = Promise.reject(error); }
      pending.then((value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        syncReplyState(value);
        resolve(value);
      }, (error) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        reject(error);
      });
    });
  }

  // ------------------------------------------------------------ scene updates
  function abortJob(job, info) {
    if (!job || job.state !== "running") return;
    if (job.abortInfo) return;
    job.abortInfo = info;
    for (const wake of [...job.wakeups]) {
      try { wake(); } catch (error) { /* ignored */ }
    }
    job.wakeups.clear();
  }
  function abortActives(info) {
    if (activeJob) abortJob(activeJob, info);
  }
  function markDetached() {
    if (detached) return;
    detached = true;
    stopped = true;
    stopReason = "target destroyed";
    const at = now();
    for (const job of [...jobs.values()]) {
      if (job.state !== "queued") continue;
      job.state = "done";
      jobs.delete(job.id);
      writeAct(job.id, "rejected", "target_detached", "target destroyed", at, at);
    }
    if (activeJob) abortJob(activeJob, { kind: "detached" });
    emit({ type: "estop", reason: "target destroyed" });
    finalizeAfterDrain(0);
  }
  function applySnapshot(snap) {
    if (!snap || typeof snap !== "object" || !snap.state || typeof snap.state !== "object") return;
    const reported = Number.isSafeInteger(snap.generation) ? snap.generation : epoch;
    if (reported < epoch) {
      // A stale snapshot (older generation, e.g. a delayed sample reply after
      // a newer state event) must not roll back held/cursor evidence.
      return;
    }
    const next = normalizeState(snap.state);
    if (snap.held) syncHeld(snap.held);
    if (snap.cursor && isFiniteNumber(snap.cursor.x) && isFiniteNumber(snap.cursor.y)) cursor = { x: snap.cursor.x, y: snap.cursor.y };
    let nextEpoch = epoch;
    let changed = false;
    if (epoch === 0) { nextEpoch = reported > 0 ? reported : 1; changed = true; }
    else if (reported > epoch) { nextEpoch = reported; changed = true; }
    else if (!statesEqual(next, scene)) { nextEpoch = epoch + 1; changed = true; }
    if (!changed) return;
    const wasUninitialized = epoch === 0;
    epoch = nextEpoch;
    revision = nextEpoch;
    scene = next;
    if (wasUninitialized) {
      if (!scene.exists) markDetached();
      return;
    }
    if (detached) return;
    if (!scene.exists) {
      emitSceneEvent();
      markDetached();
      return;
    }
    emitSceneEvent();
    // A shared focus/geometry change releases whatever input the helper held.
    // Only an act that currently owns a held key or button is interrupted;
    // a read-only or pointer-only act completes on its own checks.
    if (activeJob && activeJob.resource) abortJob(activeJob, { kind: "scene", epoch });
  }

  function waitBackend(job, cmd) {
    return new Promise((resolve, reject) => {
      if (job.abortInfo) { reject(new ActAbort(job.abortInfo)); return; }
      let done = false;
      const wake = () => {
        if (done) return;
        done = true;
        job.wakeups.delete(wake);
        reject(new ActAbort(job.abortInfo || { kind: "internal" }));
      };
      job.wakeups.add(wake);
      rawCall(cmd).then((value) => {
        if (done) return;
        done = true;
        job.wakeups.delete(wake);
        resolve(value);
      }, (error) => {
        if (done) return;
        done = true;
        job.wakeups.delete(wake);
        reject(error);
      });
    });
  }
  function sleepJob(job, ms) {
    return new Promise((resolve, reject) => {
      if (job.abortInfo) { reject(new ActAbort(job.abortInfo)); return; }
      if (!(ms > 0)) { resolve(); return; }
      let done = false;
      const wake = () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        job.wakeups.delete(wake);
        reject(new ActAbort(job.abortInfo || { kind: "internal" }));
      };
      const timer = setTimeout(() => {
        if (done) return;
        done = true;
        job.wakeups.delete(wake);
        resolve();
      }, ms);
      job.wakeups.add(wake);
    });
  }
  function checkpoint(job) {
    if (job.abortInfo) throw new ActAbort(job.abortInfo);
  }

  // ---------------------------------------------------------- input helpers
  async function backendStep(job, cmd) {
    checkpoint(job);
    // Once a device-effecting command is handed to the helper it may execute
    // even if its reply never arrives. Mark the act touched BEFORE sending so
    // estop/bye/disconnect while a command is in flight can never produce a
    // rejected receipt. Only an explicit helper answer that proves no
    // injection happened (pre-injection refusal) can clear this again.
    job.touched = true;
    let reply;
    try { reply = await waitBackend(job, cmd); }
    catch (error) {
      if (error instanceof ActAbort) {
        job.abortedPending = typeof cmd.action === "string" ? cmd.action : String(cmd.cmd);
        throw error;
      }
      const detail = error instanceof BackendTimeout
        ? "native helper timed out during an input step"
        : "native helper failed during an input step: " + String(error && error.message ? error.message : error);
      throw new StepFailure("internal", detail, { ambiguous: true });
    }
    syncReplyState(reply);
    if (!reply || typeof reply !== "object") throw new StepFailure("internal", "native helper returned no reply", { ambiguous: true });
    if (reply.ok === true) job.confirmedEffect = true;
    return reply;
  }
  function refuseOrFail(reply, job) {
    const code = reply && reply.code ? reply.code : "internal";
    const message = reply && reply.message ? reply.message : code;
    if (PRE_INJECTION_CODES.has(code) && !job.confirmedEffect) {
      // The helper explicitly refused before injecting and no earlier step of
      // this act succeeded: the device is confirmed untouched.
      job.touched = false;
      throw new Refused(code, message);
    }
    throw new StepFailure(code, message, { ambiguous: true });
  }
  async function actStep(job, cmd) {
    const reply = await backendStep(job, cmd);
    if (reply.ok !== true) refuseOrFail(reply, job);
    return reply;
  }
  async function claimedStep(job, cmd, resource) {
    // Claim the key/button before issuing the command. If estop/bye/focus loss
    // interrupts the in-flight command, the receipt cleanup can still lift the
    // key or button the helper may have pressed. An explicit pre-injection
    // refusal (or an unambiguous failure before any effect) clears the claim.
    job.resource = resource;
    let reply;
    try { reply = await backendStep(job, cmd); }
    catch (error) {
      if (error instanceof Refused) job.resource = null;
      throw error;
    }
    if (reply.ok !== true) {
      const code = reply && reply.code ? reply.code : "internal";
      const preInjection = PRE_INJECTION_CODES.has(code);
      if (code === "sendinput_failed") {
        // The helper adds a key/button to its held set only after SendInput
        // accepted it. An explicit failure reply therefore proves this press
        // never happened; do not run a release or claim it "was released".
        job.resource = null;
        job.notPressedNote = "the " + resource.kind + " " + resource.name + " was not pressed (SendInput failed before the helper added it to held)";
        throw new StepFailure("sendinput_failed", reply.message || "SendInput failed", { ambiguous: true });
      }
      try { refuseOrFail(reply, job); }
      catch (error) {
        if (preInjection) job.resource = null;
        throw error;
      }
    }
    job.confirmedEffect = true;
    return reply;
  }
  async function moveDown(job, planEpoch, x, y, button) {
    return claimedStep(job, { cmd: "input", action: "move_down", epoch: planEpoch, x, y, button }, { kind: "button", name: button });
  }
  async function pressButton(job, planEpoch, button) {
    return claimedStep(job, { cmd: "input", action: "button_down", epoch: planEpoch, button }, { kind: "button", name: button });
  }
  async function liftButton(job, planEpoch, button) {
    const reply = await backendStep(job, { cmd: "input", action: "button_up", epoch: planEpoch, button });
    if (reply.ok === true) {
      if (job.resource && job.resource.kind === "button" && job.resource.name === button) job.resource = null;
      return reply;
    }
    if (reply.code === "not_pressed") throw new StepFailure("released", "the " + button + " button was released before the act finished", { ambiguous: true });
    if (reply.code === "sendinput_failed") throw new StepFailure("sendinput_failed", reply.message || "SendInput button up failed; the " + button + " button remains held", { ambiguous: true });
    refuseOrFail(reply, job);
  }
  async function pressKey(job, planEpoch, key) {
    return claimedStep(job, { cmd: "input", action: "key_down", epoch: planEpoch, key }, { kind: "key", name: key });
  }
  async function liftKey(job, planEpoch, key) {
    const reply = await backendStep(job, { cmd: "input", action: "key_up", epoch: planEpoch, key });
    if (reply.ok === true) {
      if (job.resource && job.resource.kind === "key" && job.resource.name === key) job.resource = null;
      return reply;
    }
    if (reply.code === "not_pressed") throw new StepFailure("released", "the key " + key + " was released before the act finished", { ambiguous: true });
    if (reply.code === "sendinput_failed") throw new StepFailure("sendinput_failed", reply.message || "SendInput key up failed; the " + key + " key remains held", { ambiguous: true });
    refuseOrFail(reply, job);
  }
  async function releaseResource(resource, timeoutMs) {
    if (!resource) return { confirmed: true, released: [] };
    const cmd = resource.kind === "key"
      ? { cmd: "release", keys: [resource.name], buttons: [] }
      : { cmd: "release", keys: [], buttons: [resource.name] };
    let reply;
    try { reply = await rawCall(cmd, timeoutMs); }
    catch (error) { return { confirmed: false, released: [], error: String(error && error.message ? error.message : error) }; }
    if (reply && reply.held) syncHeld(reply.held);
    const released = reply && Array.isArray(reply.released) ? reply.released : [];
    const stillHeld = reply && reply.held
      ? (resource.kind === "key" ? (reply.held.keys || []).includes(resource.name) : (reply.held.buttons || []).includes(resource.name))
      : true;
    return { confirmed: !stillHeld, released, held: reply && reply.held };
  }
  async function cleanupHeld(job, timeoutMs) {
    if (!job.resource) return null;
    const resource = job.resource;
    const result = await releaseResource(resource, timeoutMs);
    job.resource = null;
    return { resource, confirmed: result.confirmed, released: result.released, error: result.error };
  }

  // --------------------------------------------------------------- planning
  function checkPoint(value, viewport, label) {
    if (!value || typeof value !== "object" || Array.isArray(value) || !isFiniteNumber(value.x) || !isFiniteNumber(value.y)) {
      throw new Refused("invalid_request", label + " must be an object with finite x and y");
    }
    if (value.x < 0 || value.y < 0 || value.x >= viewport.w || value.y >= viewport.h) {
      throw new Refused("out_of_viewport", label + " is out of the viewport");
    }
    return { x: value.x, y: value.y };
  }
  function mapPoint(st, point) {
    const dpr = st.viewport.dpr;
    const deviceX = Math.max(0, Math.min(Math.round(point.x * dpr), st.width - 1));
    const deviceY = Math.max(0, Math.min(Math.round(point.y * dpr), st.height - 1));
    return { x: st.originX + deviceX, y: st.originY + deviceY, deviceX, deviceY };
  }
  function parseButton(value, fallback) {
    if (value === undefined || value === null) return fallback;
    if (typeof value !== "string" || !BUTTONS.includes(value)) throw new Refused("invalid_request", "button must be left, right or middle");
    return value;
  }
  function parseHold(value) {
    if (value === undefined || value === null) return 0;
    if (!Number.isSafeInteger(value) || value < 0) throw new Refused("invalid_request", "hold_ms must be a non-negative integer");
    return value;
  }
  function parseCount(value) {
    if (value === undefined || value === null) return 1;
    if (!Number.isSafeInteger(value) || value < 1) throw new Refused("invalid_request", "count must be a positive integer");
    return value;
  }
  function parseKey(value) {
    if (typeof value !== "string" || !KEY_SET.has(value)) throw new Refused("invalid_request", "unknown key name");
    return value;
  }
  function parseScrollText(value) {
    if (typeof value !== "string") throw new Refused("invalid_request", "scroll text must be \"dx,dy\"");
    const parts = value.split(",");
    if (parts.length !== 2 || parts[0].trim() === "" || parts[1].trim() === "") throw new Refused("invalid_request", "scroll text must be \"dx,dy\"");
    const dx = Number(parts[0].trim());
    const dy = Number(parts[1].trim());
    if (!Number.isFinite(dx) || !Number.isFinite(dy)) throw new Refused("invalid_request", "scroll deltas must be finite numbers");
    return { dx, dy };
  }
  function planAct(msg) {
    const st = scene;
    const viewport = st.viewport;
    if (!viewport) throw new Refused("target_hidden", "target has no usable client geometry");
    const op = msg.op;
    const plan = { op, epoch: msg.epoch };
    switch (op) {
      case "move": {
        const point = checkPoint(msg.at, viewport, "at");
        plan.point = mapPoint(st, point);
        plan.restore = msg.restore === true;
        plan.previousCursor = cursor ? { x: cursor.x, y: cursor.y } : null;
        return plan;
      }
      case "click": {
        const point = checkPoint(msg.at, viewport, "at");
        plan.point = mapPoint(st, point);
        plan.button = parseButton(msg.button, "left");
        plan.hold = parseHold(msg.hold_ms);
        plan.count = parseCount(msg.count);
        return plan;
      }
      case "press": {
        plan.key = parseKey(msg.text);
        plan.hold = parseHold(msg.hold_ms);
        return plan;
      }
      case "key_down":
      case "hold_key": {
        plan.key = parseKey(msg.text);
        return plan;
      }
      case "key_up": {
        plan.key = parseKey(msg.text);
        return plan;
      }
      case "hold_button": {
        if (typeof msg.text !== "string" || !BUTTONS.includes(msg.text)) throw new Refused("invalid_request", "hold_button text must be left, right or middle");
        if (!cursor || cursor.x < st.originX || cursor.y < st.originY
            || cursor.x >= st.originX + st.width || cursor.y >= st.originY + st.height) {
          throw new Refused("out_of_viewport", "the pointer is not over the configured target");
        }
        plan.button = msg.text;
        return plan;
      }
      case "scroll": {
        const point = checkPoint(msg.at, viewport, "at");
        plan.point = mapPoint(st, point);
        const delta = parseScrollText(msg.text);
        plan.dx = delta.dx;
        plan.dy = delta.dy;
        return plan;
      }
      case "drag": {
        if (msg.from === undefined || msg.from === null) throw new Refused("invalid_request", "drag needs a from point");
        const start = checkPoint(msg.from, viewport, "from");
        if (msg.at === undefined || msg.at === null) throw new Refused("invalid_request", "drag needs an at destination");
        const end = checkPoint(msg.at, viewport, "at");
        if (start.x === end.x && start.y === end.y) throw new Refused("invalid_request", "drag start equals destination");
        plan.button = parseButton(msg.button, "left");
        plan.hold = parseHold(msg.hold_ms);
        plan.start = mapPoint(st, start);
        plan.end = mapPoint(st, end);
        plan.startCss = start;
        plan.endCss = end;
        const distance = Math.sqrt(Math.pow(end.x - start.x, 2) + Math.pow(end.y - start.y, 2));
        const steps = Math.min(24, Math.max(1, Math.ceil(distance / 16)));
        plan.steps = steps;
        plan.points = [];
        for (let i = 1; i <= steps; i += 1) {
          const last = i === steps;
          const css = last ? end : {
            x: start.x + ((end.x - start.x) * i) / steps,
            y: start.y + ((end.y - start.y) * i) / steps,
          };
          plan.points.push(mapPoint(st, css));
        }
        return plan;
      }
      case "focus": {
        plan.restore = msg.restore === true;
        return plan;
      }
      default:
        throw new Refused("unsupported_op", "unsupported op " + String(op));
    }
  }

  // -------------------------------------------------------------- execution
  async function verifyDragScene(job, plan) {
    checkpoint(job);
    let reply;
    try { reply = await waitBackend(job, { cmd: "sample" }); }
    catch (error) {
      if (error instanceof ActAbort) throw error;
      throw new Refused("internal", "the drag scene could not be verified: " + (error instanceof BackendTimeout ? "native helper timed out" : String(error && error.message ? error.message : error)));
    }
    if (!reply || reply.ok !== true) throw new Refused("internal", "the drag scene could not be verified");
    applySnapshot(reply);
    if (job.abortInfo) throw new ActAbort(job.abortInfo);
    if (detached) { abortJob(job, { kind: "detached" }); throw new ActAbort(job.abortInfo); }
    if (stopped) throw new ActAbort({ kind: "estop", reason: stopReason });
    if (epoch !== plan.epoch || !scene.visible || !scene.foreground || !scene.viewport) {
      abortJob(job, { kind: "scene", epoch });
      throw new ActAbort(job.abortInfo);
    }
    return reply;
  }
  async function executePlan(job, plan) {
    const planEpoch = plan.epoch; // The epoch the act was planned and validated on.
    switch (plan.op) {
      case "move": {
        await actStep(job, { cmd: "input", action: "move", epoch: planEpoch, x: plan.point.x, y: plan.point.y });
        const main = "pointer=" + plan.point.deviceX + "," + plan.point.deviceY;
        if (!plan.restore) return main;
        const previous = plan.previousCursor;
        if (!previous) return main + "; restore: no known pointer position";
        let verified = false;
        try {
          await readSceneForAct(job);
          verified = !job.abortInfo && !detached && !stopped && epoch === planEpoch && scene.exists && scene.visible && scene.foreground && !!scene.viewport;
        } catch (error) {
          if (error instanceof ActAbort) throw error;
          verified = false;
        }
        if (!verified) {
          if (job.abortInfo) throw new ActAbort(job.abortInfo);
          return main + "; pointer moved; restore skipped: scene or foreground changed";
        }
        checkpoint(job);
        let reply;
        // Dedicated helper channel for the optional return: the previous
        // cursor may be outside the configured target. Wire cannot request
        // this action; only this restore branch emits it, and the helper still
        // gates it on foreground/existence/visibility/epoch/estop.
        try { reply = await backendStep(job, { cmd: "input", action: "restore_move", epoch: planEpoch, x: previous.x, y: previous.y }); }
        catch (error) {
          if (error instanceof ActAbort) throw error;
          return main + "; pointer moved; restore skipped: " + String(error && error.detail ? error.detail : "restore failed");
        }
        if (reply.ok === true) return main + "; pointer restored to " + previous.x + "," + previous.y;
        return main + "; pointer moved; restore skipped: " + (reply.message || reply.code || "move refused");
      }
      case "click": {
        job.progress = { done: 0, total: plan.count, unit: "clicks" };
        for (let i = 0; i < plan.count; i += 1) {
          checkpoint(job);
          // One SendInput batch moves to the point and presses the button, so
          // concurrent pointer activity cannot split the planned coordinate
          // from the press.
          await moveDown(job, planEpoch, plan.point.x, plan.point.y, plan.button);
          await sleepJob(job, plan.hold);
          checkpoint(job);
          await liftButton(job, planEpoch, plan.button);
          job.progress.done = i + 1;
        }
        return "button=" + plan.button + "; count=" + plan.count + "; pointer=" + plan.point.deviceX + "," + plan.point.deviceY + "; hold_ms=" + plan.hold;
      }
      case "press": {
        job.progress = { done: 0, total: 1, unit: "key presses" };
        await pressKey(job, planEpoch, plan.key);
        await sleepJob(job, plan.hold);
        checkpoint(job);
        await liftKey(job, planEpoch, plan.key);
        job.progress.done = 1;
        return "key=" + plan.key + "; hold_ms=" + plan.hold;
      }
      case "key_down":
      case "hold_key": {
        await pressKey(job, planEpoch, plan.key);
        job.resource = null; // Intentionally held after this act completes.
        return "key=" + plan.key + "; held=true";
      }
      case "key_up": {
        const reply = await backendStep(job, { cmd: "input", action: "key_up", epoch: planEpoch, key: plan.key });
        if (reply.ok === true) return "key=" + plan.key;
        if (reply.code === "not_pressed") {
          if (!job.confirmedEffect) job.touched = false; // explicit refusal before injecting, no earlier effect
          throw new Refused("not_pressed", "the key " + plan.key + " is not held");
        }
        if (reply.code === "sendinput_failed") throw new StepFailure("sendinput_failed", reply.message || "SendInput key up failed; the " + plan.key + " key remains held", { ambiguous: true });
        refuseOrFail(reply, job);
        break;
      }
      case "hold_button": {
        await pressButton(job, planEpoch, plan.button);
        job.resource = null; // Intentionally held after this act completes.
        return "button=" + plan.button + "; held=true";
      }
      case "scroll": {
        await actStep(job, { cmd: "input", action: "move", epoch: planEpoch, x: plan.point.x, y: plan.point.y });
        const reply = await backendStep(job, { cmd: "input", action: "wheel", epoch: planEpoch, dx: plan.dx, dy: plan.dy });
        if (reply.ok !== true) refuseOrFail(reply, job);
        return "wheel dx=" + plan.dx + " dy=" + plan.dy + "; notches=" + String(reply.notchesX) + "," + String(reply.notchesY);
      }
      case "drag": {
        job.progress = { done: 0, total: plan.steps, unit: "steps" };
        await verifyDragScene(job, plan);
        checkpoint(job);
        await moveDown(job, planEpoch, plan.start.x, plan.start.y, plan.button);
        for (let i = 0; i < plan.steps; i += 1) {
          checkpoint(job);
          await verifyDragScene(job, plan);
          checkpoint(job);
          const point = plan.points[i];
          await actStep(job, { cmd: "input", action: "move", epoch: planEpoch, x: point.x, y: point.y });
          job.progress.done = i + 1;
          if (stepDelayMs > 0) await sleepJob(job, stepDelayMs);
        }
        checkpoint(job);
        if (plan.hold > 0) await sleepJob(job, plan.hold);
        await verifyDragScene(job, plan);
        checkpoint(job);
        await liftButton(job, planEpoch, plan.button);
        return "from=" + plan.startCss.x + "," + plan.startCss.y + "; to=" + plan.endCss.x + "," + plan.endCss.y + "; steps=" + plan.steps + "; button=" + plan.button + "; hold_ms=" + plan.hold;
      }
      case "focus": {
        const reply = await backendStep(job, { cmd: "focus", epoch: planEpoch, restore: plan.restore === true });
        if (reply.ok === true) {
          const note = reply.detail ? String(reply.detail) : "focus foreground";
          return note + "; window=" + TARGET_ID;
        }
        refuseOrFail(reply, job);
        break;
      }
      default:
        throw new Refused("unsupported_op", "unsupported op " + String(plan.op));
    }
    return "";
  }

  async function readSceneForAct(job) {
    let reply;
    try { reply = await waitBackend(job, { cmd: "sample" }); }
    catch (error) {
      if (error instanceof ActAbort) throw error;
      throw new Refused("internal", "the scene could not be verified: " + (error instanceof BackendTimeout ? "native helper timed out" : String(error && error.message ? error.message : error)));
    }
    if (!reply || reply.ok !== true) throw new Refused("internal", "the scene could not be verified");
    applySnapshot(reply);
    if (job.abortInfo) throw new ActAbort(job.abortInfo);
    return reply;
  }
  async function validateSceneForAct(job, msg) {
    await readSceneForAct(job);
    if (detached) throw new Refused("target_detached", "target is gone");
    if (stopped) {
      abortJob(job, { kind: "estop", reason: stopReason });
      throw new ActAbort(job.abortInfo);
    }
    if (msg.epoch !== epoch) throw new Refused("epoch_mismatch", "the scene epoch is " + epoch);
    if (msg.revision !== undefined && msg.revision !== null && msg.revision !== revision) {
      throw new Refused("revision_mismatch", "the scene revision is " + revision);
    }
    if (!scene.viewport) throw new Refused("target_hidden", "target has no usable client geometry");
    if (!scene.visible) throw new Refused("target_hidden", "target is not visible");
    // focus exists to bring the configured, visible target back to the front,
    // so it is the one act allowed while the target is in the background.
    if (!scene.foreground && msg.op !== "focus") throw new Refused("not_foreground", "target is not in the foreground");
  }

  function abortCode(info) {
    if (!info) return "internal";
    switch (info.kind) {
      case "estop": case "closing": return "estop";
      case "detached": return "target_detached";
      case "scene": return "epoch_mismatch";
      case "released": return "released";
      default: return "internal";
    }
  }
  function abortDetail(info) {
    if (!info) return "interrupted";
    switch (info.kind) {
      case "estop": return "interrupted by estop" + (info.reason ? ": " + info.reason : "");
      case "closing": return "interrupted by adapter shutdown";
      case "detached": return "target destroyed";
      case "scene": return "the scene epoch is " + epoch;
      case "released": return (info.resource ? info.resource.kind + " " + info.resource.name : "held input") + " was released by a concurrent release";
      case "helper_exit": return "native helper exited";
      default: return "interrupted";
    }
  }

  async function runAct(job) {
    const msg = job.msg;
    job.state = "running";
    activeJob = job;
    let finished = now();
    try {
      if (detached) throw new Refused("target_detached", "target is gone");
      if (stopped) throw new Refused("estop", "device stopped: " + stopReason);
      if (!ready) throw new Refused("protocol", "hello is required before act");
      if (!OPS.includes(msg.op)) throw new Refused("unsupported_op", "unsupported op " + String(msg.op));
      if (!Number.isSafeInteger(msg.epoch)) throw new Refused("invalid_request", "epoch is required");
      if (msg.ttl_ms !== undefined && msg.ttl_ms !== null) {
        if (!Number.isSafeInteger(msg.ttl_ms) || msg.ttl_ms < 0) throw new Refused("invalid_request", "ttl_ms must be a non-negative integer");
        const waited = now() - job.received;
        if (waited > msg.ttl_ms * 1e6) {
          throw new Refused("expired", "the request waited " + Math.round(waited / 1e6) + " ms for " + msg.ttl_ms + " ms");
        }
      }
      if (msg.window !== undefined && msg.window !== null && msg.window !== TARGET_ID) {
        throw new Refused("wrong_window", "the configured target has window id " + TARGET_ID);
      }
      if (msg.restore !== undefined && msg.restore !== null && typeof msg.restore !== "boolean") {
        throw new Refused("invalid_request", "restore must be a boolean");
      }
      if (TARGET_OPS.has(msg.op) && msg.object_id !== undefined && msg.object_id !== null) {
        throw new Refused("invalid_request", "object targets are not supported by the native desktop adapter");
      }
      await validateSceneForAct(job, msg);
      const plan = planAct(msg);
      if (plan.op === "key_up" && !held.keys.has(plan.key)) {
        throw new Refused("not_pressed", "the key " + plan.key + " is not held");
      }
      await validateSceneForAct(job, msg);
      job.startedAt = now();
      const detail = await executePlan(job, plan);
      job.resource = null;
      finished = now();
      writeAct(job.id, "applied", null, detail, job.startedAt, finished);
    } catch (error) {
      finished = now();
      let code = "internal";
      let base = "internal error";
      let ambiguous = false;
      if (error instanceof ActAbort) {
        code = abortCode(error.info);
        base = abortDetail(error.info);
      } else if (error instanceof Refused || error instanceof StepFailure) {
        code = error.code || "internal";
        base = error.detail || error.message || code;
        ambiguous = error instanceof StepFailure && error.ambiguous === true;
      } else {
        code = error && error.code ? error.code : "internal";
        base = String(error && error.message ? error.message : error);
      }
      if (error instanceof ActAbort && job.abortedPending) {
        // The command had already been written toward the helper when the
        // interruption arrived; its effect is unknown even if the helper
        // never replies (stop/shutdown or the helper's own cleanup lifts it).
        base += "; helper " + job.abortedPending + " command was already issued and its outcome is uncertain";
      }
      let cleanupNote = "";
      if (job.resource) {
        const resource = job.resource;
        const short = error instanceof ActAbort && ["estop", "closing", "detached", "helper_exit"].includes(error.info.kind);
        const timeout = short ? Math.min(callTimeoutMs, 800) : callTimeoutMs;
        const cleanup = await cleanupHeld(job, timeout);
        cleanupNote = "; the " + resource.kind + " " + resource.name + " was " + (cleanup && cleanup.confirmed ? "released" : "not confirmed released");
      } else if (job.notPressedNote) {
        cleanupNote = "; " + job.notPressedNote;
      }
      let progressNote = "";
      if (job.progress && job.touched) {
        const p = job.progress;
        if (p.unit === "steps") {
          progressNote = "; after " + p.done + " of " + p.total + " steps; the destination was " + (p.done >= p.total ? "reached" : "not reached");
        } else {
          progressNote = "; after " + p.done + " of " + p.total + " " + p.unit;
        }
      }
      const detail = base + progressNote + cleanupNote;
      const status = (job.touched || ambiguous) ? "uncertain" : "rejected";
      const started = status === "rejected" ? finished : (job.startedAt || finished);
      writeAct(job.id, status, code, detail, started, finished);
    } finally {
      job.resource = null;
      job.state = "done";
      jobs.delete(job.id);
      if (activeJob === job) activeJob = null;
    }
  }
  function enqueueAct(id, msg) {
    const job = {
      id, msg, state: "queued", received: now(), abortInfo: null, wakeups: new Set(),
      touched: false, confirmedEffect: false, abortedPending: null, notPressedNote: null, resource: null, progress: null, startedAt: 0,
    };
    jobs.set(id, job);
    deviceChain = deviceChain.then(async () => {
      if (job.state !== "queued") return;
      runningJobPromise = runAct(job).catch((error) => {
        log("error", "act " + id + " failed: " + String(error && error.message ? error.message : error));
      }).finally(() => {
        if (runningJobPromise) runningJobPromise = null;
      });
      await runningJobPromise;
    });
  }
  function cancelAct(id, msg) {
    const cancelled = [];
    const at = now();
    if (Array.isArray(msg.ids)) {
      for (const target of msg.ids) {
        if (!Number.isSafeInteger(target)) continue;
        const job = jobs.get(target);
        if (!job || job.state !== "queued") continue;
        job.state = "done";
        jobs.delete(target);
        cancelled.push(target);
        writeAct(target, "rejected", "cancelled", "cancelled before start", at, at);
      }
    }
    emit({ type: "cancel", id, cancelled });
  }

  // ---------------------------------------------------------------- release
  function releaseMatchesActive(released) {
    if (!activeJob || !activeJob.resource) return;
    const token = activeJob.resource.kind + ":" + activeJob.resource.name;
    if (released.includes(token)) abortJob(activeJob, { kind: "released", resource: activeJob.resource });
  }
  function enqueueRelease(id, msg) {
    const keys = msg.keys === undefined || msg.keys === null ? null : msg.keys;
    const buttons = msg.buttons === undefined || msg.buttons === null ? null : msg.buttons;
    if (keys !== null && (!Array.isArray(keys) || keys.some((k) => typeof k !== "string"))) {
      replyError(msg, "invalid_request", "keys must be an array of strings or null");
      return;
    }
    if (buttons !== null && (!Array.isArray(buttons) || buttons.some((b) => !BUTTONS.includes(b)))) {
      replyError(msg, "invalid_request", "buttons must be an array of left, right or middle or null");
      return;
    }
    releaseChain = releaseChain.then(async () => {
      try {
        const reply = await rawCall({ cmd: "release", keys, buttons });
        if (reply && reply.held) syncHeld(reply.held);
        const released = reply && Array.isArray(reply.released) ? reply.released : [];
        releaseMatchesActive(released);
        if (reply && reply.ok === true) {
          emit({ type: "release", id, released });
        } else {
          const message = reply && reply.message ? reply.message : "release failed";
          log("error", "release " + id + " failed: " + message);
          emit({ type: "release", id, error: { code: "internal", message } });
        }
      } catch (error) {
        const message = String(error && error.message ? error.message : error);
        log("error", "release " + id + " failed: " + message);
        emit({ type: "release", id, error: { code: "internal", message } });
      }
    });
  }

  // ------------------------------------------------------------- estop/close
  function stopHelper(reason) {
    const pending = rawCall({ cmd: "stop" });
    pending.then((reply) => {
      if (reply && reply.held) syncHeld(reply.held);
      const released = reply && Array.isArray(reply.released) ? reply.released : [];
      log("warn", "estop (" + reason + "): released " + (released.length ? released.join(", ") : "nothing"));
    }, (error) => {
      log("error", "estop (" + reason + "): helper stop failed: " + String(error && error.message ? error.message : error));
    });
  }
  function handleEstop(msg) {
    const reason = typeof msg.reason === "string" ? msg.reason : "";
    if (stopped) return;
    stopped = true;
    stopReason = reason;
    const at = now();
    for (const job of [...jobs.values()]) {
      if (job.state !== "queued") continue;
      job.state = "done";
      jobs.delete(job.id);
      writeAct(job.id, "rejected", "estop", "estop: " + reason, at, at);
    }
    if (activeJob) abortJob(activeJob, { kind: "estop", reason });
    if (!helperGone) stopHelper(reason);
  }
  function handleHelperExit(info) {
    if (closing) return;
    helperGone = true;
    const wasStopped = stopped;
    if (!stopped) { stopped = true; stopReason = "native helper exited"; }
    const at = now();
    for (const job of [...jobs.values()]) {
      if (job.state !== "queued") continue;
      job.state = "done";
      jobs.delete(job.id);
      writeAct(job.id, "rejected", "estop", "native helper exited", at, at);
    }
    if (activeJob) abortJob(activeJob, { kind: "helper_exit" });
    if (!wasStopped) {
      log("error", "native helper exited unexpectedly (code " + String(info && info.code) + ")");
      emit({ type: "estop", reason: "native helper exited" });
    }
    finalizeAfterDrain(1);
  }
  function closeBackend() {
    if (backendClosed) return backendClosePromise;
    backendClosed = true;
    (async () => {
      try { await rawCall({ cmd: "shutdown" }, Math.min(callTimeoutMs, 2500)); } catch (error) { /* helper may be gone */ }
      try {
        if (typeof backend.waitExit === "function") await backend.waitExit(1500);
      } catch (error) { /* ignored */ }
      try { if (typeof backend.kill === "function") backend.kill(); } catch (error) { /* ignored */ }
      backendCloseDone = true;
      resolveBackendClose();
    })();
    return backendClosePromise;
  }
  function finalizeAfterDrain(exitCode) {
    if (closed) return;
    closed = true;
    const running = runningJobPromise;
    Promise.resolve(running).catch(() => {}).then(() => closeBackend()).then(() => {
      closedResolve(exitCode);
    });
  }
  async function finishAndClose(exitCode, reply) {
    closing = true;
    if (!stopped) {
      stopped = true;
      stopReason = "adapter closing";
      const at = now();
      for (const job of [...jobs.values()]) {
        if (job.state !== "queued") continue;
        job.state = "done";
        jobs.delete(job.id);
        writeAct(job.id, "rejected", "estop", "adapter closing", at, at);
      }
      if (activeJob) abortJob(activeJob, { kind: "closing" });
    }
    if (runningJobPromise) {
      await Promise.race([runningJobPromise, new Promise((resolve) => setTimeout(resolve, 1500))]);
    }
    await closeBackend();
    if (reply) emit(reply);
    if (!closed) {
      closed = true;
      closedResolve(exitCode);
    }
  }
  async function handleBye(msg) {
    if (closed || closing) return closedPromise;
    await finishAndClose(0, { type: "bye", id: msg.id });
    return closedPromise;
  }
  async function handleEof() {
    if (closed || closing) return closedPromise;
    await finishAndClose(0, null);
    return closedPromise;
  }

  // --------------------------------------------------------------- requests
  function handleHello(msg) {
    if (detached) { replyError(msg, "target_detached", "target is gone"); return; }
    if (helperGone) { replyError(msg, "internal", "native helper is not running"); return; }
    if (msg.protocol !== PROTOCOL) { replyError(msg, "unsupported_protocol", "this adapter speaks " + PROTOCOL); return; }
    ready = true;
    emit({ type: "hello", id: msg.id, clock_ns: takeTimestamp(now()), caps: CAPS });
  }
  async function handleScene(msg) {
    if (detached) { replyError(msg, "target_detached", "target is gone"); return; }
    if (helperGone) { replyError(msg, "internal", "native helper is not running"); return; }
    let reply;
    try { reply = await rawCall({ cmd: "sample" }); }
    catch (error) {
      replyError(msg, "internal", error instanceof BackendTimeout ? "native helper timed out" : "native helper sample failed: " + String(error && error.message ? error.message : error));
      return;
    }
    if (!reply || reply.ok !== true) { replyError(msg, "internal", "native helper sample failed"); return; }
    applySnapshot(reply);
    if (detached) { replyError(msg, "target_detached", "target is gone"); return; }
    if (!scene.viewport) { replyError(msg, "target_hidden", "target has no usable client geometry"); return; }
    emit({ ...currentScene(), id: msg.id });
  }

  function validateRoi(roi, viewport) {
    if (roi === undefined || roi === null) return { ok: true, roi: { x: 0, y: 0, width: viewport.w, height: viewport.h } };
    if (typeof roi !== "object" || Array.isArray(roi)) return { ok: false, code: "invalid_request" };
    const { x, y, width, height } = roi;
    if (![x, y, width, height].every((v) => Number.isSafeInteger(v))) return { ok: false, code: "invalid_request" };
    if (width <= 0 || height <= 0 || x < 0 || y < 0 || x + width > viewport.w || y + height > viewport.h) {
      return { ok: false, code: "roi_outside_viewport" };
    }
    return { ok: true, roi: { x, y, width, height } };
  }
  async function handleCapture(msg) {
    const format = msg.format;
    const scale = msg.scale === undefined || msg.scale === null ? "css" : msg.scale;
    const quality = msg.quality === undefined || msg.quality === null ? 90 : msg.quality;
    const caret = msg.caret === undefined || msg.caret === null ? "initial" : msg.caret;
    if (typeof format !== "string" || !FORMATS.includes(format)) { replyError(msg, "unsupported_format", "only jpeg and png are supported"); return; }
    if (typeof scale !== "string" || !SCALES.includes(scale)) { replyError(msg, "invalid_request", "scale must be css or device"); return; }
    if (!Number.isSafeInteger(quality) || quality < 0 || quality > 100) { replyError(msg, "invalid_request", "quality must be an integer from 0 to 100"); return; }
    if (caret !== "initial" && caret !== "hide") { replyError(msg, "invalid_request", "caret must be initial or hide"); return; }
    if (detached) { replyError(msg, "target_detached", "target is gone"); return; }
    if (helperGone) { replyError(msg, "internal", "native helper is not running"); return; }
    let before;
    try { before = await rawCall({ cmd: "sample" }); }
    catch (error) { replyError(msg, "internal", error instanceof BackendTimeout ? "native helper timed out" : "native helper sample failed: " + String(error && error.message ? error.message : error)); return; }
    if (!before || before.ok !== true) { replyError(msg, "internal", "native helper sample failed"); return; }
    applySnapshot(before);
    if (detached) { replyError(msg, "target_detached", "target is gone"); return; }
    if (!scene.viewport) { replyError(msg, "capture_failed", "target has no usable viewport"); return; }
    if (!scene.visible) { replyError(msg, "capture_failed", "target is not visible"); return; }
    if (!scene.foreground) { replyError(msg, "capture_failed", "target is not in the foreground"); return; }
    const viewport = scene.viewport;
    const roiCheck = validateRoi(msg.roi, viewport);
    if (!roiCheck.ok) { replyError(msg, roiCheck.code, roiCheck.code === "invalid_request" ? "roi must hold four integers" : "roi is outside the viewport"); return; }
    const roi = roiCheck.roi;
    const beforeEpoch = epoch;
    const dpr = viewport.dpr;
    const started = takeTimestamp(now());
    let reply;
    try { reply = await rawCall({ cmd: "capture", epoch: beforeEpoch, format, quality, scale, roi }); }
    catch (error) { replyError(msg, error instanceof BackendTimeout ? "internal" : "capture_failed", "capture failed: " + String(error && error.message ? error.message : error)); return; }
    if (!reply || reply.ok !== true) {
      const code = reply && reply.code ? reply.code : "capture_failed";
      if (code === "epoch_mismatch" || code === "not_foreground" || code === "target_hidden" || code === "target_detached") {
        replyError(msg, "scene_changed", "the scene changed during capture");
      } else if (code === "roi_outside_viewport") {
        replyError(msg, "roi_outside_viewport", reply.message || "roi is outside the viewport");
      } else if (code === "unsupported_format") {
        replyError(msg, "unsupported_format", reply.message || "unsupported format");
      } else {
        replyError(msg, "capture_failed", reply && reply.message ? reply.message : "capture failed");
      }
      return;
    }
    let after;
    try { after = await rawCall({ cmd: "sample" }); }
    catch (error) { replyError(msg, "scene_changed", "the scene could not be confirmed after capture"); return; }
    if (!after || after.ok !== true) { replyError(msg, "scene_changed", "the scene could not be confirmed after capture"); return; }
    applySnapshot(after);
    if (detached) { replyError(msg, "scene_changed", "the target changed during capture"); return; }
    if (epoch !== beforeEpoch || !scene.foreground || !scene.visible) { replyError(msg, "scene_changed", "the scene changed during capture"); return; }
    const width = reply.width;
    const height = reply.height;
    const originX = reply.originDevX;
    const originY = reply.originDevY;
    if (!Number.isSafeInteger(width) || !Number.isSafeInteger(height) || width <= 0 || height <= 0
        || !Number.isSafeInteger(originX) || !Number.isSafeInteger(originY) || originX < 0 || originY < 0
        || typeof reply.bytesB64 !== "string" || reply.bytesB64.length === 0) {
      replyError(msg, "capture_failed", "native capture returned unusable frame metadata");
      return;
    }
    if (scale === "css" && (width !== roi.width || height !== roi.height)) { replyError(msg, "capture_failed", "native capture returned unexpected CSS frame size"); return; }
    const finished = takeTimestamp(now());
    emit({
      type: "capture", id: msg.id,
      frame: { w: width, h: height, format, bytes: reply.bytesB64 },
      geometry: {
        roi: { x: roi.x, y: roi.y, width: roi.width, height: roi.height },
        origin_dev: { x: originX, y: originY },
        scale, dpr,
        width, height,
        viewport: { w: viewport.w, h: viewport.h },
      },
      started_ns: started, finished_ns: finished,
    });
  }

  // --------------------------------------------------------------- dispatch
  function receive(msg) {
    if (!msg || typeof msg !== "object" || Array.isArray(msg)) {
      log("warn", "request is not an object");
      return Promise.resolve();
    }
    if (msg.type === "estop") {
      handleEstop(msg);
      return Promise.resolve();
    }
    if (!Number.isSafeInteger(msg.id) || msg.id < 1) {
      log("warn", "request without a positive integer id: " + String(msg.type));
      return Promise.resolve();
    }
    switch (msg.type) {
      case "hello":
        handleHello(msg);
        return Promise.resolve();
      case "scene":
        return handleScene(msg).catch((error) => {
          replyError(msg, "internal", String(error && error.message ? error.message : error));
        });
      case "capture":
        return handleCapture(msg).catch((error) => {
          replyError(msg, "internal", String(error && error.message ? error.message : error));
        });
      case "act":
        enqueueAct(msg.id, msg);
        return Promise.resolve();
      case "release":
        enqueueRelease(msg.id, msg);
        return Promise.resolve();
      case "cancel":
        cancelAct(msg.id, msg);
        return Promise.resolve();
      case "bye":
        return handleBye(msg).catch((error) => {
          log("error", "bye failed: " + String(error && error.message ? error.message : error));
          return closedPromise;
        });
      case "candidates":
      case "eval":
        replyError(msg, "unsupported_op", "the native desktop adapter has no DOM traversal");
        return Promise.resolve();
      default:
        emit({ id: msg.id, type: msg.type, error: { code: "unknown_type", message: "unknown request type " + String(msg.type) } });
        return Promise.resolve();
    }
  }

  // Seed the scene from the backend's ready snapshot. A missing initial
  // snapshot leaves epoch 0 until the first sample arrives.
  backend.onEvent((event) => {
    if (!event || typeof event !== "object") return;
    if (event.type === "state") {
      if (!closing) applySnapshot(event);
    } else if (event.type === "exit") {
      if (!closing && !backendClosed && !backendCloseDone) handleHelperExit(event);
    }
  });
  if (backend.initial && backend.initial.state) {
    applySnapshot({ generation: backend.initial.generation, state: backend.initial.state, held: backend.initial.held, cursor: backend.initial.cursor });
  }

  return {
    receive,
    closed: closedPromise,
    eof: handleEof,
    // Test/diagnostic view; not part of the Host wire.
    inspect() {
      return {
        epoch, revision, ready, stopped, stopReason, detached, closing, closed,
        scene: scene ? { ...scene, viewport: scene.viewport ? { ...scene.viewport } : null } : null,
        held: { keys: [...held.keys], buttons: [...held.buttons] }, cursor: cursor ? { ...cursor } : null,
      };
    },
  };
}

// ---------------------------------------------------------- helper transport
export function encodeHelperCommand(cmd) {
  if (!cmd || typeof cmd !== "object") throw new Error("helper command must be an object");
  switch (cmd.cmd) {
    case "sample":
      return "sample";
    case "input": {
      switch (cmd.action) {
        case "move": return "input move " + String(cmd.epoch) + " " + String(cmd.x) + " " + String(cmd.y);
        case "restore_move": return "input restore " + String(cmd.epoch) + " " + String(cmd.x) + " " + String(cmd.y);
        case "move_down": return "input movedown " + String(cmd.epoch) + " " + String(cmd.x) + " " + String(cmd.y) + " " + String(cmd.button);
        case "button_down": return "input down " + String(cmd.epoch) + " " + String(cmd.button);
        case "button_up": return "input up " + String(cmd.epoch) + " " + String(cmd.button);
        case "key_down": return "input keydown " + String(cmd.epoch) + " " + String(cmd.key);
        case "key_up": return "input keyup " + String(cmd.epoch) + " " + String(cmd.key);
        case "wheel": return "input wheel " + String(cmd.epoch) + " " + String(cmd.dx) + " " + String(cmd.dy);
        default: throw new Error("unknown helper input action: " + String(cmd.action));
      }
    }
    case "release": {
      const spec = (items) => items === null || items === undefined ? "*" : (items.length === 0 ? "-" : items.join(","));
      return "release " + spec(cmd.keys) + " " + spec(cmd.buttons);
    }
    case "focus":
      return "focus " + String(cmd.epoch) + " " + (cmd.restore ? "1" : "0");
    case "capture":
      return "capture " + String(cmd.epoch) + " " + cmd.format + " " + String(cmd.quality) + " " + cmd.scale + " "
        + String(cmd.roi.x) + " " + String(cmd.roi.y) + " " + String(cmd.roi.width) + " " + String(cmd.roi.height);
    case "stop":
      return "stop";
    case "shutdown":
      return "shutdown";
    default:
      throw new Error("unknown helper command: " + String(cmd.cmd));
  }
}

export function createHelperBackend(config, { helperDir } = {}) {
  if (!config || !config.mode) throw new Error("a parsed adapter configuration is required");
  const directory = helperDir || path.dirname(fileURLToPath(import.meta.url));
  const script = path.join(directory, "helper.ps1");
  const args = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", script];
  if (config.mode === "owned") {
    args.push("--owned-fixture");
    if (config.fixtureLog) args.push("--fixture-log", config.fixtureLog);
    if (config.fixtureTrigger) args.push("--fixture-trigger", config.fixtureTrigger);
  } else if (config.mode === "title") {
    args.push("--title", config.title);
  } else if (config.mode === "process") {
    args.push("--process", config.processName);
  } else {
    throw new Error("unknown adapter mode: " + String(config.mode));
  }
  let powershell = "powershell.exe";
  if (process.env.SystemRoot) {
    const candidate = path.join(process.env.SystemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
    if (existsSync(candidate)) powershell = candidate;
  }
  const child = spawn(powershell, args, { stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
  const listeners = new Set();
  const buffered = [];
  const pending = new Map();
  const stderrChunks = [];
  let stderrBytes = 0;
  let nextSeq = 1;
  let exited = false;
  let exitInfo = null;
  let readySettled = false;
  let resolveReady, rejectReady;
  const readyPromise = new Promise((resolve, reject) => { resolveReady = resolve; rejectReady = reject; });
  const exitPromise = new Promise((resolve) => {
    child.once("exit", (code, signal) => { exited = true; exitInfo = { code, signal }; resolve({ code, signal }); });
  });
  function dispatch(event) {
    if (listeners.size === 0) { buffered.push(event); return; }
    for (const listener of [...listeners]) {
      try { listener(event); } catch (error) { process.stderr.write("native helper event listener failed: " + String(error && error.message ? error.message : error) + "\n"); }
    }
  }
  child.stderr.on("data", (chunk) => {
    if (stderrBytes >= 16384) return;
    const text = chunk.toString("utf8");
    const remaining = 16384 - stderrBytes;
    stderrChunks.push(text.slice(0, remaining));
    stderrBytes += Math.min(text.length, remaining);
  });
  child.stdin.on("error", () => { /* the helper can close its stdin while exiting */ });
  const rl = createInterface({ input: child.stdout, crlfDelay: Infinity });
  rl.on("line", (line) => {
    let message;
    try { message = JSON.parse(line); } catch (error) { return; }
    if (!message || typeof message !== "object") return;
    if (message.type === "ready") {
      if (readySettled) return;
      readySettled = true;
      if (message.ok === true && message.state) {
        resolveReady({ ok: true, generation: message.generation, state: message.state, mode: message.mode });
      } else {
        rejectReady(new Error(message.error ? String(message.error) : "native helper failed to start"));
      }
      return;
    }
    if (message.type === "reply") {
      const entry = pending.get(message.seq);
      if (!entry) return;
      pending.delete(message.seq);
      entry.resolve(message);
      return;
    }
    if (message.type === "state") {
      dispatch({ type: "state", generation: message.generation, state: message.state, released: message.released, held: message.held, reason: message.reason });
      return;
    }
  });
  child.once("exit", (code, signal) => {
    const info = { code, signal };
    for (const [seq, entry] of pending) {
      pending.delete(seq);
      entry.reject(new Error("native helper exited (code " + String(code) + ")"));
    }
    if (!readySettled) {
      readySettled = true;
      const stderr = stderrChunks.join("").trim();
      rejectReady(new Error("native helper exited before ready (code " + String(code) + ")" + (stderr ? ": " + stderr.split(/\r?\n/).slice(-3).join(" | ") : "")));
    }
    dispatch({ type: "exit", code, signal });
  });
  child.once("error", (error) => {
    if (!readySettled) {
      readySettled = true;
      rejectReady(error);
    }
    for (const [seq, entry] of pending) {
      pending.delete(seq);
      entry.reject(error);
    }
  });
  const initialRef = { value: null };
  readyPromise.then((ready) => {
    initialRef.value = { generation: ready.generation, state: ready.state, held: { keys: [], buttons: [] } };
  }, () => {});
  return {
    get initial() { return initialRef.value; },
    ready: readyPromise,
    call(cmd) {
      const line = encodeHelperCommand(cmd);
      const seq = nextSeq++;
      return new Promise((resolve, reject) => {
        if (exited) { reject(new Error("native helper has exited")); return; }
        pending.set(seq, { resolve, reject });
        try {
          child.stdin.write(line + " " + seq + "\n", (error) => {
            if (!error) return;
            const entry = pending.get(seq);
            if (!entry) return;
            pending.delete(seq);
            entry.reject(error);
          });
        } catch (error) {
          pending.delete(seq);
          reject(error);
        }
      });
    },
    onEvent(listener) {
      listeners.add(listener);
      while (buffered.length) {
        const event = buffered.shift();
        try { listener(event); } catch (error) { /* ignored */ }
      }
      return () => listeners.delete(listener);
    },
    waitExit(timeoutMs) {
      if (exited) return Promise.resolve(true);
      return new Promise((resolve) => {
        let done = false;
        const timer = setTimeout(() => { if (done) return; done = true; resolve(false); }, timeoutMs || 1500);
        exitPromise.then(() => { if (done) return; done = true; clearTimeout(timer); resolve(true); });
      });
    },
    kill() {
      try { if (!exited) child.kill(); } catch (error) { /* ignored */ }
      try { child.stdin.end(); } catch (error) { /* ignored */ }
    },
    stderr() { return stderrChunks.join(""); },
  };
}

// ------------------------------------------------------------------ CLI mode
async function main(argv) {
  let config;
  try { config = parseConfig(argv); }
  catch (error) {
    process.stderr.write("native desktop adapter: " + String(error && error.message ? error.message : error) + "\n" + USAGE + "\n");
    process.exitCode = 2;
    return;
  }
  if (process.platform !== "win32") {
    process.stderr.write("native desktop adapter: this adapter requires Windows\n");
    process.exitCode = 2;
    return;
  }
  let backend;
  try {
    backend = createHelperBackend(config);
    let readyTimer = null;
    const readyTimeout = new Promise((resolve, reject) => {
      readyTimer = setTimeout(() => reject(new Error("native helper did not become ready within 30 seconds")), 30000);
      if (typeof readyTimer.unref === "function") readyTimer.unref();
    });
    let ready;
    try { ready = await Promise.race([backend.ready, readyTimeout]); }
    finally { clearTimeout(readyTimer); }
    if (!ready || ready.ok !== true) throw new Error("native helper did not become ready");
  } catch (error) {
    process.stderr.write("native desktop adapter: " + String(error && error.message ? error.message : error) + "\n");
    if (backend && typeof backend.kill === "function") backend.kill();
    process.exitCode = 2;
    return;
  }
  const write = (value) => { process.stdout.write(JSON.stringify(value) + "\n"); };
  const adapter = createNativeAdapter({ backend, write, options: { stepDelayMs: config.stepDelayMs } });
  let exitScheduled = false;
  let rl = null;
  adapter.closed.then(async (code) => {
    if (exitScheduled) return;
    exitScheduled = true;
    try { if (rl) rl.close(); } catch (error) { /* ignored */ }
    try { process.stdin.pause(); } catch (error) { /* ignored */ }
    await new Promise((resolve) => {
      const timer = setTimeout(resolve, 1000);
      if (typeof timer.unref === "function") timer.unref();
      if (process.stdout.write("")) { clearTimeout(timer); resolve(); }
      else process.stdout.once("drain", () => { clearTimeout(timer); resolve(); });
    });
    process.exitCode = typeof code === "number" ? code : 0;
    setImmediate(() => process.exit(process.exitCode));
  });
  rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
  let sawBye = false;
  try {
    for await (const line of rl) {
      if (exitScheduled) break;
      let message;
      try { message = JSON.parse(line); }
      catch (error) { write({ type: "log", level: "warn", msg: "malformed JSON" }); continue; }
      // Read-only requests and bye run asynchronously so estop, cancel and
      // release lines behind them are read and handled immediately.
      adapter.receive(message).catch((error) => {
        process.stderr.write("native desktop adapter request failed: " + String(error && error.message ? error.message : error) + "\n");
      });
      if (isValidByeMessage(message)) { sawBye = true; break; }
    }
    if (!sawBye && !exitScheduled) await adapter.eof();
    await adapter.closed;
  } catch (error) {
    process.stderr.write("native desktop adapter: " + String(error && error.stack ? error.stack : error) + "\n");
    try { await adapter.eof(); } catch (inner) { /* ignored */ }
  }
}

if (import.meta.main) {
  main(process.argv.slice(2)).catch((error) => {
    process.stderr.write("native desktop adapter: " + String(error && error.stack ? error.stack : error) + "\n");
    process.exit(2);
  });
}
