// Offline protocol tests for the native Windows desktop adapter.
// Every test here drives an in-memory backend and an injected clock. Nothing
// in this file spawns a helper, creates a window, moves the real pointer or
// presses a key. Native injection is covered only by the opt-in
// desktop/native/native.test.mjs suite.
import test from "node:test";
import assert from "node:assert/strict";
import {
  CAPS, DEVICE, FORMATS, KEYS, OPS, PROTOCOL, SCALES, TARGET_ID, TARGET_URL,
  createNativeAdapter, encodeHelperCommand, parseConfig,
} from "./native/adapter.mjs";

const HOLD_SMALL = 10;

function clone(value) {
  return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
}

function wheelNotches(pixels) {
  if (pixels === 0) return 0;
  let count = Math.round(Math.abs(pixels) / 40);
  if (count < 1) count = 1;
  if (count > 50) count = 50;
  return pixels > 0 ? count : -count;
}

class MemoryBackend {
  constructor(options = {}) {
    this.generation = options.generation ?? 1;
    this.state = {
      exists: true, visible: true, foreground: true, minimized: false,
      title: "Native fixture window", width: 1000, height: 600, dpi: 192,
      originX: 100, originY: 80, ...(options.state || {}),
    };
    this.held = { keys: [], buttons: [] };
    this.cursor = options.cursor === undefined ? { x: 150, y: 120 } : options.cursor;
    this.calls = [];
    this.overrides = new Map();
    this.listeners = new Set();
    this.buffered = [];
    this.dead = false;
    this.stopped = false;
    this.initial = {
      generation: this.generation,
      state: clone(this.state),
      held: { keys: [], buttons: [] },
      cursor: this.cursor ? clone(this.cursor) : null,
    };
  }

  onEvent(listener) {
    this.listeners.add(listener);
    while (this.buffered.length) {
      const event = this.buffered.shift();
      listener(event);
    }
    return () => this.listeners.delete(listener);
  }

  emit(event) {
    if (this.listeners.size === 0) {
      this.buffered.push(event);
      return;
    }
    for (const listener of [...this.listeners]) listener(clone(event));
  }

  heldSnapshot() {
    return { keys: [...this.held.keys], buttons: [...this.held.buttons] };
  }

  replyOk(fields) {
    return { type: "reply", seq: 0, ok: true, ...fields };
  }

  replyError(code, message, fields = {}) {
    return {
      type: "reply", seq: 0, ok: false, code, message: message || code,
      generation: this.generation, held: this.heldSnapshot(), ...fields,
    };
  }

  sampleReply() {
    return this.replyOk({
      generation: this.generation, state: clone(this.state),
      held: this.heldSnapshot(), ...(this.cursor ? { cursor: clone(this.cursor) } : {}),
    });
  }

  gate(epoch) {
    if (this.stopped) return "estop";
    if (!this.state.exists) return "target_detached";
    if (!this.state.visible) return "target_hidden";
    if (!this.state.foreground) return "not_foreground";
    if (epoch !== this.generation) return "epoch_mismatch";
    return null;
  }

  lift(items) {
    const released = [];
    for (const key of [...items.keys]) {
      if (!this.held.keys.includes(key)) continue;
      this.held.keys = this.held.keys.filter((k) => k !== key);
      released.push("key:" + key);
    }
    for (const button of [...items.buttons]) {
      if (!this.held.buttons.includes(button)) continue;
      this.held.buttons = this.held.buttons.filter((b) => b !== button);
      released.push("button:" + button);
    }
    return released;
  }

  defaultCall(cmd) {
    switch (cmd.cmd) {
      case "sample":
        return this.sampleReply();
      case "input": {
        const action = cmd.action;
        if (action === "move") {
          const gate = this.gate(cmd.epoch);
          if (gate) return this.replyError(gate, gate);
          this.cursor = { x: cmd.x, y: cmd.y };
          return this.replyOk({ generation: this.generation, cursor: clone(this.cursor), held: this.heldSnapshot() });
        }
        if (action === "restore_move") {
          const gate = this.gate(cmd.epoch);
          if (gate) return this.replyError(gate, gate);
          this.cursor = { x: cmd.x, y: cmd.y };
          return this.replyOk({ generation: this.generation, cursor: clone(this.cursor), held: this.heldSnapshot() });
        }
        if (action === "move_down") {
          const gate = this.gate(cmd.epoch);
          if (gate) return this.replyError(gate, gate);
          if (this.held.buttons.includes(cmd.button)) return this.replyError("already_pressed", "already held");
          this.cursor = { x: cmd.x, y: cmd.y };
          this.held.buttons.push(cmd.button);
          return this.replyOk({ generation: this.generation, cursor: clone(this.cursor), held: this.heldSnapshot() });
        }
        if (action === "wheel") {
          const gate = this.gate(cmd.epoch);
          if (gate) return this.replyError(gate, gate);
          return this.replyOk({
            generation: this.generation, notchesX: wheelNotches(cmd.dx), notchesY: wheelNotches(cmd.dy),
            held: this.heldSnapshot(),
          });
        }
        if (action === "button_down" || action === "key_down") {
          const gate = this.gate(cmd.epoch);
          if (gate) return this.replyError(gate, gate);
          const store = action === "button_down" ? this.held.buttons : this.held.keys;
          const name = action === "button_down" ? cmd.button : cmd.key;
          if (store.includes(name)) return this.replyError("already_pressed", "already held");
          store.push(name);
          return this.replyOk({ generation: this.generation, held: this.heldSnapshot() });
        }
        if (action === "button_up" || action === "key_up") {
          const store = action === "button_up" ? this.held.buttons : this.held.keys;
          const name = action === "button_up" ? cmd.button : cmd.key;
          if (!store.includes(name)) return this.replyError("not_pressed", "not held");
          if (action === "button_up") this.held.buttons = this.held.buttons.filter((b) => b !== name);
          else this.held.keys = this.held.keys.filter((k) => k !== name);
          return this.replyOk({ generation: this.generation, held: this.heldSnapshot() });
        }
        return this.replyError("invalid_request", "unknown input action");
      }
      case "release": {
        const keys = cmd.keys === null || cmd.keys === undefined ? [...this.held.keys] : cmd.keys;
        const buttons = cmd.buttons === null || cmd.buttons === undefined ? [...this.held.buttons] : cmd.buttons;
        const released = this.lift({ keys, buttons });
        return this.replyOk({ released, failures: 0, held: this.heldSnapshot() });
      }
      case "focus": {
        if (!this.state.exists) return { type: "reply", seq: 0, ok: false, code: "target_detached", message: "target is gone" };
        if (!this.state.visible) return { type: "reply", seq: 0, ok: false, code: "target_hidden", message: "target is not visible" };
        if (cmd.epoch !== this.generation) return { type: "reply", seq: 0, ok: false, code: "epoch_mismatch", message: "epoch mismatch" };
        if (!this.state.foreground) {
          this.state.foreground = true;
          this.generation += 1;
          this.emit({ type: "state", generation: this.generation, state: clone(this.state), released: [], reason: "foreground" });
        }
        return this.replyOk({ foreground: true, restored: false, generation: this.generation, detail: "focus foreground" });
      }
      case "capture": {
        const gate = this.gate(cmd.epoch);
        if (gate) return { type: "reply", seq: 0, ok: false, code: gate, message: gate };
        if (!["png", "jpeg"].includes(cmd.format)) return { type: "reply", seq: 0, ok: false, code: "unsupported_format", message: "format" };
        const dpr = this.state.dpi / 96;
        const roi = cmd.roi;
        let width; let height; let originDevX; let originDevY;
        if (cmd.scale === "device") {
          originDevX = Math.round(roi.x * dpr);
          originDevY = Math.round(roi.y * dpr);
          width = Math.round((roi.x + roi.width) * dpr) - originDevX;
          height = Math.round((roi.y + roi.height) * dpr) - originDevY;
        } else {
          width = roi.width; height = roi.height; originDevX = Math.round(roi.x * dpr); originDevY = Math.round(roi.y * dpr);
        }
        const bytes = Buffer.from("memory-frame|" + cmd.format + "|" + width + "x" + height).toString("base64");
        return this.replyOk({ width, height, originDevX, originDevY, scale: cmd.scale, dpr, bytesB64: bytes, nonUniform: true });
      }
      case "stop": {
        this.stopped = true;
        const released = this.lift({ keys: [...this.held.keys], buttons: [...this.held.buttons] });
        return this.replyOk({ generation: this.generation, released, failures: 0, held: this.heldSnapshot() });
      }
      case "shutdown": {
        const released = this.lift({ keys: [...this.held.keys], buttons: [...this.held.buttons] });
        return this.replyOk({ released, failures: 0, cursorRestored: true, foregroundRestored: false });
      }
      default:
        return this.replyError("invalid_request", "unknown helper command");
    }
  }

  override(key, handler) {
    this.overrides.set(key, handler);
  }

  once(key, handler) {
    this.overrides.set(key, (cmd, backend) => {
      this.overrides.delete(key);
      return handler(cmd, backend);
    });
  }

  async call(cmd) {
    this.calls.push(clone(cmd));
    if (this.dead) throw new Error("native helper exited");
    const key = cmd.cmd === "input" ? "input:" + cmd.action : cmd.cmd;
    const handler = this.overrides.get(key);
    if (handler) return handler(cmd, this);
    return this.defaultCall(cmd);
  }

  inputCalls(action) {
    return this.calls.filter((c) => c.cmd === "input" && (action === undefined || c.action === action));
  }

  observe(patch = {}, { release = true, reason } = {}) {
    this.state = { ...this.state, ...patch };
    this.generation += 1;
    let released = [];
    if (release) released = this.lift({ keys: [...this.held.keys], buttons: [...this.held.buttons] });
    this.emit({
      type: "state", generation: this.generation, state: clone(this.state),
      released, reason: reason || "changed",
    });
    return released;
  }

  crash(code = 1) {
    this.dead = true;
    this.emit({ type: "exit", code, signal: null });
  }

  async waitExit() { return true; }
  kill() { this.dead = true; }
}

function createHarness(options = {}) {
  const backend = options.backend || new MemoryBackend(options.backendOptions || {});
  let clock = options.startNs ?? 1_000_000;
  const messages = [];
  let nextId = 1;
  const adapter = createNativeAdapter({
    backend,
    write(message) { messages.push(clone(message)); },
    now: () => clock,
    options: {
      callTimeoutMs: options.callTimeoutMs ?? 300,
      stepDelayMs: options.stepDelayMs ?? 0,
    },
  });

  function send(obj) {
    let message;
    if (obj.type === "estop") message = { ...obj };
    else {
      const id = obj.id === undefined ? nextId++ : obj.id;
      if (id >= nextId) nextId = id + 1;
      message = { ...obj, id };
    }
    const done = adapter.receive(message);
    return { id: message.id, message, done };
  }

  async function waitFor(predicate, timeoutMs = 2500) {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const found = messages.find(predicate);
      if (found) return found;
      if (Date.now() > deadline) throw new Error("timed out waiting for a message; last=" + JSON.stringify(messages.slice(-6)));
      await new Promise((resolve) => setTimeout(resolve, 2));
    }
  }

  async function waitUntil(predicate, timeoutMs = 2500) {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      if (predicate()) return;
      if (Date.now() > deadline) throw new Error("timed out waiting for a condition");
      await new Promise((resolve) => setTimeout(resolve, 2));
    }
  }

  async function call(obj, timeoutMs = 2500) {
    const sent = send(obj);
    const expectedType = obj.type;
    const reply = await waitFor((m) => m && m.id === sent.id && m.type === expectedType, timeoutMs);
    return reply;
  }

  async function act(obj, timeoutMs = 3500) {
    const sent = send({ ...obj, type: "act" });
    return waitFor((m) => m.type === "act" && m.id === sent.id, timeoutMs);
  }

  function startAct(obj) {
    const sent = send({ ...obj, type: "act" });
    const receipt = waitFor((m) => m.type === "act" && m.id === sent.id, 5000);
    return { id: sent.id, receipt };
  }

  async function hello() {
    const reply = await call({ type: "hello", protocol: PROTOCOL, clock_ns: 0 });
    assert.equal(reply.type, "hello");
    assert.ok(reply.caps, "hello must carry caps");
    return reply;
  }

  async function cleanup() {
    const tick = new Promise((resolve) => { const timer = setTimeout(resolve, 250); if (timer.unref) timer.unref(); });
    await Promise.race([adapter.eof().catch(() => {}), tick]);
    await Promise.race([adapter.closed, tick]);
  }

  return {
    backend, adapter, messages, send, waitFor, waitUntil, call, act, startAct, hello, cleanup,
    now: () => clock,
    advance(ms) { clock += ms * 1e6; },
    get nextId() { return nextId; },
    set nextId(value) { nextId = value; },
  };
}

test("hello/caps declares only real capabilities and answers unknown or malformed requests", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  const bad = await h.call({ type: "hello", protocol: "hyperreactor-adapter/0", clock_ns: 0 });
  assert.equal(bad.type, "hello");
  assert.equal(bad.error.code, "unsupported_protocol");
  assert.equal(bad.caps, undefined);
  const good = await h.hello();
  assert.equal(good.caps.protocol, PROTOCOL);
  assert.equal(good.caps.device, DEVICE);
  assert.deepEqual(good.caps.ops, [...OPS]);
  assert.deepEqual(good.caps.formats, [...FORMATS]);
  assert.deepEqual(good.caps.scales, [...SCALES]);
  assert.deepEqual(good.caps.events, ["scene"]);
  for (const unsupported of ["dblclick", "fill", "hover", "virtual_click"]) assert.ok(!good.caps.ops.includes(unsupported));
  assert.deepEqual(CAPS.formats, ["jpeg", "png"]);
  assert.equal(good.clock_ns, h.now());
  const again = await h.call({ type: "hello", protocol: PROTOCOL, clock_ns: 0, window: 2, title: "ignored" });
  assert.deepEqual(again.caps, good.caps, "repeated hello is answered and unknown fields are ignored");

  const unknown = await h.call({ type: "warp" });
  assert.equal(unknown.error.code, "unknown_type");
  const candidates = await h.call({ type: "candidates", roi: null });
  assert.equal(candidates.error.code, "unsupported_op");
  const evalReply = await h.call({ type: "eval", expr: "body", args: [] });
  assert.equal(evalReply.error.code, "unsupported_op");

  await h.adapter.receive({ type: "scene" });
  await h.waitFor((m) => m.type === "log" && m.level === "warn");
  await h.adapter.receive({ type: "hello", id: 0, protocol: PROTOCOL });
  await h.waitFor((m) => m.type === "log" && /positive integer id/.test(m.msg));
  assert.ok(h.messages.every((m) => m && typeof m === "object"));
  assert.equal(h.backend.calls.filter((c) => c.cmd === "sample").length, 0, "hello never samples or injects");
});

test("scene mirrors window state and invalidates epoch on focus, visibility, title, geometry and DPI changes", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const first = await h.call({ type: "scene" });
  assert.equal(first.type, "scene");
  assert.equal(first.url, TARGET_URL);
  assert.equal(first.title, "Native fixture window");
  assert.equal(first.foreground, true);
  assert.equal(first.visible, true);
  assert.deepEqual(first.viewport, { w: 500, h: 300, dpr: 2 });
  assert.equal(first.epoch, 1);
  assert.equal(first.revision, 1);
  const baselineInputs = h.backend.inputCalls().length;

  // Focus loss: releases held input in the helper; the adapter increments the
  // epoch and emits a scene event before any further act can use it.
  await h.act({ op: "hold_key", epoch: 1, text: "Shift" });
  assert.deepEqual(h.backend.held.keys, ["Shift"]);
  h.backend.observe({ foreground: false });
  const focusEvent = await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 2);
  assert.equal(focusEvent.foreground, false);
  assert.equal(focusEvent.visible, true);
  assert.deepEqual(focusEvent.viewport, { w: 500, h: 300, dpr: 2 });
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  const stale = await h.act({ op: "move", epoch: 1, at: { x: 10, y: 10 } });
  assert.equal(stale.status, "rejected");
  assert.equal(stale.code, "epoch_mismatch");
  assert.equal(h.backend.inputCalls().length, baselineInputs + 1, "only the hold_key keydown touched input");
  const oldRevision = await h.act({ op: "move", epoch: 2, revision: 1, at: { x: 10, y: 10 } });
  assert.equal(oldRevision.status, "rejected");
  assert.equal(oldRevision.code, "revision_mismatch");
  h.backend.observe({ foreground: true });
  const current = await h.call({ type: "scene" });
  assert.equal(current.epoch, 3);
  assert.equal(current.foreground, true);

  // DPI change invalidates the old epoch and changes the CSS viewport.
  h.backend.observe({ dpi: 144 });
  const dpiEvent = await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 4);
  assert.deepEqual(dpiEvent.viewport, { w: 667, h: 400, dpr: 1.5 });
  const afterDpi = await h.act({ op: "move", epoch: 4, at: { x: 100, y: 100 } });
  assert.equal(afterDpi.status, "applied");
  const move = h.backend.inputCalls("move").at(-1);
  assert.deepEqual({ x: move.x, y: move.y, epoch: move.epoch }, { x: 250, y: 230, epoch: 4 });

  // Geometry origin change also invalidates the epoch.
  h.backend.observe({ originX: 50, originY: 60 });
  await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 5);
  const moved = await h.act({ op: "move", epoch: 5, at: { x: 100, y: 100 } });
  assert.equal(moved.status, "applied");
  const movedCall = h.backend.inputCalls("move").at(-1);
  assert.deepEqual({ x: movedCall.x, y: movedCall.y }, { x: 200, y: 210 });

  // Title change bumps the epoch.
  h.backend.observe({ title: "Renamed window" });
  const titleEvent = await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 6);
  assert.equal(titleEvent.title, "Renamed window");
  const renamed = await h.call({ type: "scene" });
  assert.equal(renamed.title, "Renamed window");

  // Hidden target: visible false, acts refused, geometry still reported.
  h.backend.observe({ visible: false, foreground: false });
  await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 7);
  const hiddenScene = await h.call({ type: "scene" });
  assert.equal(hiddenScene.visible, false);
  assert.equal(hiddenScene.foreground, false);
  assert.deepEqual(hiddenScene.viewport, { w: 667, h: 400, dpr: 1.5 });
  const hiddenAct = await h.act({ op: "move", epoch: 7, at: { x: 1, y: 1 } });
  assert.equal(hiddenAct.status, "rejected");
  assert.equal(hiddenAct.code, "target_hidden");
  h.backend.observe({ visible: true, foreground: true });
  const restored = await h.call({ type: "scene" });
  assert.equal(restored.epoch, 8);
  assert.equal(restored.foreground, true);

  // A stale state event with an older generation never moves the epoch back.
  h.backend.emit({
    type: "state", generation: 2,
    state: { exists: true, visible: true, foreground: true, minimized: false, title: "old", width: 1000, height: 600, dpi: 192, originX: 100, originY: 80 },
    released: [],
  });
  const unchanged = await h.call({ type: "scene" });
  assert.equal(unchanged.epoch, 8);
});

test("act validation refusals never touch the device", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const inputs = () => h.backend.inputCalls().length;
  const before = inputs();

  for (const op of ["dblclick", "fill", "hover", "virtual_click"]) {
    const r = await h.act({ op, epoch: 1, at: { x: 10, y: 10 }, text: "A", object_id: 1 });
    assert.equal(r.status, "rejected");
    assert.equal(r.code, "unsupported_op");
  }
  const cases = [
    [{ op: "move", epoch: 1, at: { x: 10, y: 10 }, object_id: 7 }, "invalid_request"],
    [{ op: "click", epoch: 1, at: { x: 10, y: 10 }, object_id: 7 }, "invalid_request"],
    [{ op: "scroll", epoch: 1, at: { x: 10, y: 10 }, text: "0,10", object_id: 7 }, "invalid_request"],
    [{ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 20, y: 10 }, object_id: 7 }, "invalid_request"],
    [{ op: "move", epoch: 1 }, "invalid_request"],
    [{ op: "move", epoch: 1, at: "10,10" }, "invalid_request"],
    [{ op: "move", epoch: 1, at: { x: "1", y: 1 } }, "invalid_request"],
    [{ op: "move", epoch: 1, at: { x: 500, y: 10 } }, "out_of_viewport"],
    [{ op: "move", epoch: 1, at: { x: -1, y: 0 } }, "out_of_viewport"],
    [{ op: "move", epoch: 1, at: { x: 10, y: 300 } }, "out_of_viewport"],
    [{ op: "move", epoch: 1, at: { x: 10, y: 10 }, window: 2 }, "wrong_window"],
    [{ op: "move", epoch: 1, at: { x: 10, y: 10 }, restore: "yes" }, "invalid_request"],
    [{ op: "move", epoch: 1, at: { x: 10, y: 10 }, ttl_ms: -1 }, "invalid_request"],
    [{ op: "move", epoch: 1, at: { x: 10, y: 10 }, ttl_ms: 1.5 }, "invalid_request"],
    [{ op: "move", at: { x: 10, y: 10 } }, "invalid_request"],
    [{ op: "move", epoch: "1", at: { x: 10, y: 10 } }, "invalid_request"],
    [{ op: "move", epoch: 9, at: { x: 10, y: 10 } }, "epoch_mismatch"],
    [{ op: "move", epoch: 1, revision: 99, at: { x: 10, y: 10 } }, "revision_mismatch"],
    [{ op: "press", epoch: 1, text: "Ctrl+A" }, "invalid_request"],
    [{ op: "press", epoch: 1, text: "code:65" }, "invalid_request"],
    [{ op: "press", epoch: 1, text: "NotAKey" }, "invalid_request"],
    [{ op: "press", epoch: 1 }, "invalid_request"],
    [{ op: "key_down", epoch: 1, text: "A", hold_ms: -1 }, "applied?"],
    [{ op: "hold_button", epoch: 1, text: "thumb" }, "invalid_request"],
    [{ op: "key_up", epoch: 1, text: "B" }, "not_pressed"],
    [{ op: "scroll", epoch: 1, at: { x: 10, y: 10 }, text: "10" }, "invalid_request"],
    [{ op: "scroll", epoch: 1, at: { x: 10, y: 10 }, text: "a,b" }, "invalid_request"],
    [{ op: "click", epoch: 1, at: { x: 10, y: 10 }, button: "thumb" }, "invalid_request"],
    [{ op: "click", epoch: 1, at: { x: 10, y: 10 }, count: 0 }, "invalid_request"],
    [{ op: "click", epoch: 1, at: { x: 10, y: 10 }, hold_ms: -1 }, "invalid_request"],
    [{ op: "focus", epoch: 1, window: 2 }, "wrong_window"],
  ];
  for (const [message, code] of cases) {
    if (code === "applied?") continue;
    const r = await h.act(message);
    assert.equal(r.status, "rejected", JSON.stringify(message) + " should be rejected");
    assert.equal(r.code, code, JSON.stringify(message) + " code");
    assert.equal(r.started_ns, r.finished_ns, "rejected receipts use the decision instant");
  }
  assert.equal(inputs(), before, "no rejection touched the input device");

  // object_id / at / from are ignored by operations that do not use a target.
  const press = await h.act({ op: "press", epoch: 1, text: "A", hold_ms: 0, object_id: 99, at: "nonsense", from: "nonsense", count: "nonsense" });
  assert.equal(press.status, "applied");
  const focus = await h.act({ op: "focus", epoch: 1, object_id: "ignored", at: "ignored" });
  assert.equal(focus.status, "applied");
  // restore is checked for all ops that accept it (move/focus), not ignored.
  const moveRevisionOk = await h.act({ op: "move", epoch: 1, revision: 1, at: { x: 10, y: 10 } });
  assert.equal(moveRevisionOk.status, "applied");
  const moveWindowOk = await h.act({ op: "move", epoch: 1, at: { x: 10, y: 10 }, window: TARGET_ID });
  assert.equal(moveWindowOk.status, "applied");
});

test("click maps CSS coordinates through DPR and device origin to SendInput pixels", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const click = await h.act({ op: "click", epoch: 1, at: { x: 10.4, y: 20.6 }, button: "left", hold_ms: 5, count: 2 });
  assert.equal(click.status, "applied");
  assert.match(click.detail, /button=left/);
  assert.match(click.detail, /count=2/);
  assert.match(click.detail, /pointer=21,41/);
  assert.match(click.detail, /hold_ms=5/);
  assert.ok(click.started_ns <= click.finished_ns);
  assert.deepEqual(h.backend.cursor, { x: 121, y: 121 });
  const actions = h.backend.inputCalls().map((c) => c.action === "move" ? "move:" + c.x + "," + c.y : c.action + (c.button ? ":" + c.button : ""));
  assert.deepEqual(actions, [
    "move_down:left", "button_up:left", "move_down:left", "button_up:left",
  ]);
  const downs = h.backend.inputCalls("move_down");
  assert.equal(downs.length, 2);
  assert.deepEqual({ x: downs[0].x, y: downs[0].y, button: downs[0].button, epoch: downs[0].epoch }, { x: 121, y: 121, button: "left", epoch: 1 });
  assert.equal(h.backend.inputCalls("button_down").length, 0, "click uses the atomic move+down helper command");
  assert.ok(h.backend.inputCalls().every((c) => c.epoch === 1));

  // Clamp to the last device pixel when a CSS coordinate rounds past the edge.
  const edge = await h.act({ op: "click", epoch: 1, at: { x: 499.9, y: 299.9 }, button: "right" });
  assert.equal(edge.status, "applied");
  const lastMove = h.backend.inputCalls("move_down").at(-1);
  assert.deepEqual({ x: lastMove.x, y: lastMove.y, button: lastMove.button }, { x: 1099, y: 679, button: "right" });
  assert.equal(h.backend.cursor.x, 1099);
  assert.equal(h.backend.cursor.y, 679);
  assert.match(edge.detail, /pointer=999,599/);
  assert.match(edge.detail, /button=right/);

  // The requested hold is real: a short hold delays the applied receipt.
  const started = Date.now();
  const held = await h.act({ op: "click", epoch: 1, at: { x: 0, y: 0 }, hold_ms: 40 });
  assert.equal(held.status, "applied");
  assert.ok(Date.now() - started >= 30, "hold_ms was not skipped");
});

test("move restores the previous pointer only while the scene is unchanged", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const initialCursor = clone(h.backend.cursor);
  const first = await h.act({ op: "move", epoch: 1, at: { x: 10, y: 20 } });
  assert.equal(first.status, "applied");
  assert.equal(first.detail, "pointer=20,40");
  assert.deepEqual(h.backend.cursor, { x: 120, y: 120 });

  const restored = await h.act({ op: "move", epoch: 1, at: { x: 20, y: 30 }, restore: true });
  assert.equal(restored.status, "applied");
  assert.match(restored.detail, /pointer=40,60/);
  assert.match(restored.detail, /pointer restored to 120,120/);
  assert.deepEqual(h.backend.cursor, { x: 120, y: 120 });
  assert.equal(h.backend.inputCalls("move").length, 2, "first move plus the main move of the restore act");
  assert.equal(h.backend.inputCalls("restore_move").length, 1, "the return used the dedicated restore_move helper channel");

  // A scene change after the main move skips the optional return and still
  // reports applied because the requested move itself completed.
  let samples = 0;
  h.backend.override("sample", (cmd, backend) => {
    samples += 1;
    if (samples === 3) backend.observe({ foreground: false });
    return backend.sampleReply();
  });
  const skipped = await h.act({ op: "move", epoch: 1, at: { x: 30, y: 30 }, restore: true });
  assert.equal(skipped.status, "applied");
  assert.match(skipped.detail, /restore skipped/);
  assert.equal(h.backend.inputCalls("move").length, 3, "no main-move extra after the scene changed");
  assert.equal(h.backend.inputCalls("restore_move").length, 1, "no restore_move is sent after the scene changed");
  h.backend.overrides.delete("sample");

  // No known previous pointer: the restore is skipped with the protocol note.
  const otherBackend = new MemoryBackend({ cursor: null });
  const h2 = createHarness({ backend: otherBackend });
  t.after(() => h2.cleanup());
  await h2.hello();
  const unknown = await h2.act({ op: "move", epoch: 1, at: { x: 10, y: 10 }, restore: true });
  assert.equal(unknown.status, "applied");
  assert.match(unknown.detail, /restore: no known pointer position/);
  assert.equal(otherBackend.inputCalls("move").length, 1);
  assert.equal(otherBackend.inputCalls("restore_move").length, 0);
  assert.deepEqual(initialCursor, { x: 150, y: 120 });
});

class TargetBoundsBackend extends MemoryBackend {
  defaultCall(cmd) {
    if (cmd.cmd === "input" && (cmd.action === "move" || cmd.action === "move_down")) {
      const st = this.state;
      if (cmd.x < st.originX || cmd.y < st.originY
          || cmd.x >= st.originX + st.width || cmd.y >= st.originY + st.height) {
        return this.replyError("out_of_viewport", "the requested point is not inside the configured target");
      }
    }
    if (cmd.cmd === "input" && cmd.action === "restore_move") {
      const gate = this.gate(cmd.epoch);
      if (gate) return this.replyError(gate, gate);
      this.cursor = { x: cmd.x, y: cmd.y };
      return this.replyOk({ generation: this.generation, cursor: clone(this.cursor), held: this.heldSnapshot() });
    }
    return super.defaultCall(cmd);
  }
}

test("move restore uses a dedicated helper channel for an outside-target previous pointer", async (t) => {
  // The previous cursor starts outside the configured target rect
  // (origin 100,80 + 1000x600); a normal move is still bounds-checked there.
  const backend = new TargetBoundsBackend({ cursor: { x: 10, y: 10 } });
  const h = createHarness({ backend });
  t.after(() => h.cleanup());
  await h.hello();
  const restored = await h.act({ op: "move", epoch: 1, at: { x: 10, y: 10 }, restore: true });
  assert.equal(restored.status, "applied", JSON.stringify(restored));
  assert.match(restored.detail, /pointer=20,20/);
  assert.match(restored.detail, /pointer restored to 10,10/);
  assert.ok(!/restore skipped/.test(restored.detail));
  assert.deepEqual(backend.cursor, { x: 10, y: 10 });
  const mainMoves = backend.inputCalls("move");
  assert.equal(mainMoves.length, 1);
  assert.deepEqual({ x: mainMoves[0].x, y: mainMoves[0].y }, { x: 120, y: 100 });
  assert.ok(!mainMoves[0].restore);
  const restoreMoves = backend.inputCalls("restore_move");
  assert.equal(restoreMoves.length, 1);
  assert.deepEqual({ x: restoreMoves[0].x, y: restoreMoves[0].y }, { x: 10, y: 10 });
  // The non-restore helper move to an outside-target point is still refused.
  const outsideMove = await backend.call({ cmd: "input", action: "move", epoch: 1, x: 10, y: 10 });
  assert.equal(outsideMove.ok, false);
  assert.equal(outsideMove.code, "out_of_viewport");
  assert.deepEqual(backend.cursor, { x: 10, y: 10 });
  // The restore channel still checks foreground and epoch (and estop below).
  backend.observe({ foreground: false });
  const blocked = backend.defaultCall({ cmd: "input", action: "restore_move", epoch: 2, x: 10, y: 10 });
  assert.equal(blocked.ok, false);
  assert.equal(blocked.code, "not_foreground");
  backend.observe({ foreground: true });
  const stale = backend.defaultCall({ cmd: "input", action: "restore_move", epoch: 2, x: 10, y: 10 });
  assert.equal(stale.ok, false);
  assert.equal(stale.code, "epoch_mismatch");
  const allowed = backend.defaultCall({ cmd: "input", action: "restore_move", epoch: 3, x: 10, y: 10 });
  assert.equal(allowed.ok, true);
  // Wire non-restore move outside the viewport is rejected before the helper.
  const inputCallsBefore = backend.inputCalls().length;
  const rejected = await h.act({ op: "move", epoch: 3, at: { x: 500, y: 10 } });
  assert.equal(rejected.status, "rejected");
  assert.equal(rejected.code, "out_of_viewport");
  assert.equal(backend.inputCalls().length, inputCallsBefore, "out-of-viewport move never reaches the helper input");
  h.send({ type: "estop", reason: "restore gate test" });
  await h.waitFor((m) => m.type === "log" && /^estop \(restore gate test\)/.test(m.msg));
  const stopped = backend.defaultCall({ cmd: "input", action: "restore_move", epoch: 3, x: 10, y: 10 });
  assert.equal(stopped.ok, false);
  assert.equal(stopped.code, "estop");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "move", epoch: 3, x: 120, y: 100 }), "input move 3 120 100");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "restore_move", epoch: 3, x: 10, y: 10 }), "input restore 3 10 10");
});

test("stale-generation helper replies do not roll back held or cursor state", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const held = await h.act({ op: "hold_key", epoch: 1, text: "Shift" });
  assert.equal(held.status, "applied");
  assert.deepEqual(h.adapter.inspect().held, { keys: ["Shift"], buttons: [] });
  const oldCursor = clone(h.backend.cursor);
  const oldState = clone(h.backend.state);
  let releaseOldSample = null;
  let sampleCalls = 0;
  h.backend.override("sample", (cmd, backend) => {
    sampleCalls += 1;
    if (sampleCalls === 1) {
      const staleReply = {
        type: "reply", seq: 0, ok: true, generation: 1, state: oldState,
        held: { keys: ["Shift"], buttons: [] }, cursor: oldCursor,
      };
      return new Promise((resolve) => { releaseOldSample = () => resolve(staleReply); });
    }
    return backend.replyOk({
      generation: 2, state: { ...backend.state, foreground: false },
      held: { keys: [], buttons: [] }, cursor: { x: 300, y: 400 },
    });
  });
  const oldScenePromise = h.call({ type: "scene" });
  await h.waitUntil(() => typeof releaseOldSample === "function");
  h.backend.emit({
    type: "state", generation: 2,
    state: { ...h.backend.state, foreground: false },
    released: ["key:Shift"], held: { keys: [], buttons: [] }, reason: "foreground",
  });
  await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 2);
  assert.deepEqual(h.adapter.inspect().held, { keys: [], buttons: [] });
  const freshScene = await h.call({ type: "scene" });
  assert.equal(freshScene.epoch, 2);
  assert.deepEqual(h.adapter.inspect().cursor, { x: 300, y: 400 });
  releaseOldSample();
  const staleScene = await oldScenePromise;
  assert.equal(staleScene.type, "scene");
  assert.equal(staleScene.epoch, 2);
  assert.deepEqual(h.adapter.inspect().held, { keys: [], buttons: [] }, "late old-generation reply must not restore stale held");
  assert.deepEqual(h.adapter.inspect().cursor, { x: 300, y: 400 }, "late old-generation reply must not roll the cursor back");
  h.backend.overrides.delete("sample");
});

test("press, key_down, key_up, hold_key, hold_button and selective release update held state", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const press = await h.act({ op: "press", epoch: 1, text: "A", hold_ms: HOLD_SMALL });
  assert.equal(press.status, "applied");
  assert.equal(press.detail, "key=A; hold_ms=10");
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });

  const down = await h.act({ op: "key_down", epoch: 1, text: "B" });
  assert.equal(down.status, "applied");
  assert.deepEqual(h.backend.held.keys, ["B"]);
  const up = await h.act({ op: "key_up", epoch: 1, text: "B" });
  assert.equal(up.status, "applied");
  const upAgain = await h.act({ op: "key_up", epoch: 1, text: "B" });
  assert.equal(upAgain.status, "rejected");
  assert.equal(upAgain.code, "not_pressed");

  const holdKey = await h.act({ op: "hold_key", epoch: 1, text: "Shift" });
  assert.equal(holdKey.status, "applied");
  const duplicateKey = await h.act({ op: "hold_key", epoch: 1, text: "Shift" });
  assert.equal(duplicateKey.status, "rejected");
  assert.equal(duplicateKey.code, "already_pressed");
  const holdControl = await h.act({ op: "hold_key", epoch: 1, text: "Control" });
  assert.equal(holdControl.status, "applied");
  const holdButton = await h.act({ op: "hold_button", epoch: 1, text: "left" });
  assert.equal(holdButton.status, "applied");
  assert.deepEqual(h.backend.held, { keys: ["Shift", "Control"], buttons: ["left"] });
  const duplicateButton = await h.act({ op: "hold_button", epoch: 1, text: "left" });
  assert.equal(duplicateButton.status, "rejected");
  assert.equal(duplicateButton.code, "already_pressed");

  const releaseOne = await h.call({ type: "release", keys: ["Shift"], buttons: [] });
  assert.deepEqual(releaseOne.released, ["key:Shift"]);
  assert.deepEqual(h.backend.held, { keys: ["Control"], buttons: ["left"] });
  const releaseMissing = await h.call({ type: "release", keys: ["Shift"], buttons: [] });
  assert.deepEqual(releaseMissing.released, []);
  const releaseAll = await h.call({ type: "release", keys: null, buttons: null });
  assert.deepEqual(releaseAll.released.sort(), ["button:left", "key:Control"]);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  const releaseNothing = await h.call({ type: "release" });
  assert.deepEqual(releaseNothing.released, []);

  const before = h.backend.calls.length;
  const badKeys = await h.call({ type: "release", keys: "Shift" });
  assert.equal(badKeys.error.code, "invalid_request");
  const badButtons = await h.call({ type: "release", keys: [], buttons: ["thumb"] });
  assert.equal(badButtons.error.code, "invalid_request");
  assert.equal(h.backend.calls.length, before, "malformed release never reaches the helper");

  // Failed lifts stay held and a later release retries them.
  const holdAgain = await h.act({ op: "hold_key", epoch: 1, text: "Alt" });
  assert.equal(holdAgain.status, "applied");
  h.backend.once("release", () => ({
    type: "reply", seq: 0, ok: false, code: "release_failed",
    message: "SendInput could not lift the key", released: [],
    held: h.backend.heldSnapshot(), failures: 1,
  }));
  const failed = await h.call({ type: "release", keys: ["Alt"], buttons: [] });
  assert.equal(failed.error.code, "internal");
  assert.deepEqual(h.backend.held.keys, ["Alt"]);
  const retried = await h.call({ type: "release", keys: ["Alt"], buttons: [] });
  assert.deepEqual(retried.released, ["key:Alt"]);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
});

test("hold_button refuses a pointer outside the configured target without injecting", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  // The initial fake cursor (150, 120) is outside client origin (100, 80) + 1000x600? No: it is inside.
  // Move it to a screen point outside the target window first.
  h.backend.cursor = { x: 20, y: 20 };
  h.backend.overrides.set("sample", (cmd, backend) => {
    const reply = backend.sampleReply();
    reply.cursor = { x: 20, y: 20 };
    return reply;
  });
  const before = h.backend.inputCalls().length;
  const outside = await h.act({ op: "hold_button", epoch: 1, text: "left" });
  assert.equal(outside.status, "rejected");
  assert.equal(outside.code, "out_of_viewport");
  assert.equal(h.backend.inputCalls().length, before);
  h.backend.overrides.delete("sample");
  h.backend.cursor = { x: 150, y: 120 };
  const inside = await h.act({ op: "hold_button", epoch: 1, text: "left" });
  assert.equal(inside.status, "applied");
  assert.deepEqual(h.backend.held.buttons, ["left"]);
  const release = await h.call({ type: "release", keys: [], buttons: ["left"] });
  assert.deepEqual(release.released, ["button:left"]);
});

test("scroll and focus use the injected helper actions and report real details", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const scroll = await h.act({ op: "scroll", epoch: 1, at: { x: 20, y: 30 }, text: "80,-40" });
  assert.equal(scroll.status, "applied");
  assert.match(scroll.detail, /wheel dx=80 dy=-40/);
  assert.match(scroll.detail, /notches=2,-1/);
  const wheel = h.backend.calls.find((c) => c.cmd === "input" && c.action === "wheel");
  assert.deepEqual({ epoch: wheel.epoch, dx: wheel.dx, dy: wheel.dy }, { epoch: 1, dx: 80, dy: -40 });
  assert.deepEqual(h.backend.cursor, { x: 140, y: 140 });
  const before = h.backend.inputCalls().length;
  const badScroll = await h.act({ op: "scroll", epoch: 1, at: { x: 1, y: 1 }, text: "10" });
  assert.equal(badScroll.status, "rejected");
  assert.equal(badScroll.code, "invalid_request");
  assert.equal(h.backend.inputCalls().length, before);

  // A target in the background refuses normal acts, but focus can bring the
  // configured visible target forward; it is allowed on the current epoch.
  h.backend.observe({ foreground: false });
  await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 2);
  const moveBackground = await h.act({ op: "move", epoch: 2, at: { x: 1, y: 1 } });
  assert.equal(moveBackground.status, "rejected");
  assert.equal(moveBackground.code, "not_foreground");
  const focus = await h.act({ op: "focus", epoch: 2 });
  assert.equal(focus.status, "applied");
  assert.match(focus.detail, /focus foreground/);
  assert.match(focus.detail, /window=1/);
  const focusEvent = await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 3);
  assert.equal(focusEvent.foreground, true);
  const moveNow = await h.act({ op: "move", epoch: 3, at: { x: 5, y: 5 } });
  assert.equal(moveNow.status, "applied");
  const focusCall = h.backend.calls.find((c) => c.cmd === "focus");
  assert.deepEqual({ epoch: focusCall.epoch, restore: focusCall.restore }, { epoch: 2, restore: false });

  // restore is forwarded to the helper; its detail is reported.
  h.backend.once("focus", () => ({
    type: "reply", seq: 0, ok: true, foreground: true, restored: true,
    generation: h.backend.generation, detail: "focus restored to previous window",
  }));
  const restored = await h.act({ op: "focus", epoch: 3, restore: true });
  assert.equal(restored.status, "applied");
  assert.match(restored.detail, /focus restored to previous window/);
  assert.match(restored.detail, /window=1/);
  const restoreCall = h.backend.calls.filter((c) => c.cmd === "focus").at(-1);
  assert.equal(restoreCall.restore, true);

  // A focus attempt that cannot reach the foreground is rejected untouched.
  h.backend.once("focus", () => ({ type: "reply", seq: 0, ok: false, code: "not_foreground", message: "could not bring target to the foreground" }));
  const failedFocus = await h.act({ op: "focus", epoch: 3 });
  assert.equal(failedFocus.status, "rejected");
  assert.equal(failedFocus.code, "not_foreground");

  // Hidden target: focus refused before calling the helper.
  h.backend.observe({ visible: false, foreground: false });
  const hiddenScene = await h.call({ type: "scene" });
  assert.equal(hiddenScene.visible, false);
  const hiddenFocus = await h.act({ op: "focus", epoch: hiddenScene.epoch });
  assert.equal(hiddenFocus.status, "rejected");
  assert.equal(hiddenFocus.code, "target_hidden");
  assert.ok(!h.backend.calls.slice(-2).some((c) => c.cmd === "focus"), "hidden focus did not call the helper");
});

test("drag uses clamp(ceil(distance/16),1,24) steps, maps endpoints and validates before touching input", async (t) => {
  const backend = new MemoryBackend({ state: { width: 4000, height: 2000 } });
  const h = createHarness({ backend });
  t.after(() => h.cleanup());
  await h.hello();
  // viewport is 2000x1000 CSS at dpr 2, origin (100, 80).
  const drag = await h.act({ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 42, y: 10 }, button: "left" });
  assert.equal(drag.status, "applied");
  assert.match(drag.detail, /from=10,10; to=42,10; steps=2; button=left/);
  const dragDown = h.backend.inputCalls("move_down")[0];
  assert.deepEqual({ x: dragDown.x, y: dragDown.y, button: dragDown.button, epoch: dragDown.epoch }, { x: 120, y: 100, button: "left", epoch: 1 });
  const moves = h.backend.inputCalls("move").map((c) => [c.x, c.y]);
  assert.deepEqual(moves, [[152, 100], [184, 100]]);
  const actions = h.backend.calls.filter((c) => c.cmd === "input").map((c) => c.action + (c.button ? ":" + c.button : ""));
  assert.ok(actions.includes("move_down:left"));
  assert.ok(actions.includes("button_up:left"));
  assert.ok(actions.indexOf("move_down:left") < actions.indexOf("button_up:left"));
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });

  const stepCases = [[10, 1], [16, 1], [17, 2], [40, 3], [1000, 24]];
  for (const [distance, expectedSteps] of stepCases) {
    const beforeMoves = h.backend.inputCalls("move").length;
    const beforeDowns = h.backend.inputCalls("move_down").length;
    const receipt = await h.act({ op: "drag", epoch: 1, from: { x: 0, y: 0 }, at: { x: distance, y: 0 }, button: "left" });
    assert.equal(receipt.status, "applied");
    assert.match(receipt.detail, new RegExp("steps=" + expectedSteps + ";"));
    assert.equal(h.backend.inputCalls("move_down").length, beforeDowns + 1, "one atomic move+down at the start");
    assert.deepEqual({ x: h.backend.inputCalls("move_down").at(-1).x, y: h.backend.inputCalls("move_down").at(-1).y }, { x: 100, y: 80 });
    const actMoves = h.backend.inputCalls("move").slice(beforeMoves);
    assert.equal(actMoves.length, expectedSteps, "one move per step for distance " + distance);
    assert.equal(actMoves.at(-1).x, 100 + Math.round(distance * 2), "the last step lands on the destination");
    assert.equal(actMoves.at(-1).y, 80);
  }

  const before = h.backend.inputCalls().length;
  const invalid = [
    [{ op: "drag", epoch: 1, at: { x: 10, y: 10 } }, "invalid_request"],
    [{ op: "drag", epoch: 1, from: { x: 10, y: 10 } }, "invalid_request"],
    [{ op: "drag", epoch: 1, from: "bad", at: { x: 10, y: 10 } }, "invalid_request"],
    [{ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 10, y: 10 } }, "invalid_request"],
    [{ op: "drag", epoch: 1, from: { x: -1, y: 10 } }, "out_of_viewport"],
    [{ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 2000, y: 10 } }, "out_of_viewport"],
    [{ op: "drag", epoch: 1, from: { x: 0, y: 0 }, at: { x: 10, y: 10 }, object_id: 5 }, "invalid_request"],
  ];
  for (const [message, code] of invalid) {
    const receipt = await h.act(message);
    assert.equal(receipt.status, "rejected", JSON.stringify(message));
    assert.equal(receipt.code, code, JSON.stringify(message));
  }
  assert.equal(h.backend.inputCalls().length, before, "invalid drags never touch the device");
  assert.notEqual(h.backend.held.buttons.length, 1);
});

test("drag focus loss releases the button, stops steps and returns uncertain with step status", async (t) => {
  const h = createHarness({ stepDelayMs: 40 });
  t.after(() => h.cleanup());
  await h.hello();
  const begun = h.startAct({ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 202, y: 10 }, button: "left" });
  await h.waitUntil(() => h.backend.inputCalls("move_down").length === 1 && h.backend.inputCalls("move").length >= 1);
  const movesBefore = h.backend.inputCalls("move").length;
  h.backend.observe({ foreground: false });
  const receipt = await begun.receipt;
  assert.equal(receipt.status, "uncertain");
  assert.equal(receipt.code, "epoch_mismatch");
  assert.match(receipt.detail, /the scene epoch is 2/);
  const stepMatch = receipt.detail.match(/after (\d+) of 12 steps/);
  assert.ok(stepMatch, "detail names completed steps: " + receipt.detail);
  assert.ok(Number(stepMatch[1]) >= 1 && Number(stepMatch[1]) < 12);
  assert.match(receipt.detail, /the destination was not reached/);
  assert.match(receipt.detail, /the button left was released/);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  const sceneEvent = await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 2);
  assert.equal(sceneEvent.foreground, false);
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(h.backend.inputCalls("move").length, movesBefore, "no further drag steps after focus loss");
  const oldEpoch = await h.act({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(oldEpoch.status, "rejected");
  assert.equal(oldEpoch.code, "epoch_mismatch");
  const release = await h.call({ type: "release", keys: null, buttons: null });
  assert.deepEqual(release.released, [], "the focus loss already lifted the held button");
  assert.ok(h.backend.calls.some((c) => c.cmd === "release" && (c.buttons || []).includes("left")));
});

test("estop during drag releases immediately, returns uncertain with steps and latches", async (t) => {
  const h = createHarness({ stepDelayMs: 250 });
  t.after(() => h.cleanup());
  await h.hello();
  const begun = h.startAct({ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 202, y: 10 }, button: "left" });
  await h.waitUntil(() => h.backend.inputCalls("move_down").length === 1 && h.backend.inputCalls("move").length >= 1);
  const started = Date.now();
  h.send({ type: "estop", reason: "native test stop" });
  const receipt = await begun.receipt;
  const elapsed = Date.now() - started;
  assert.ok(elapsed < 180, "estop must not wait through the step delay (elapsed " + elapsed + " ms)");
  assert.equal(receipt.status, "uncertain");
  assert.equal(receipt.code, "estop");
  assert.match(receipt.detail, /interrupted by estop: native test stop/);
  assert.match(receipt.detail, /after \d+ of 12 steps/);
  assert.match(receipt.detail, /the destination was not reached/);
  assert.match(receipt.detail, /the button left was released/);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  assert.ok(h.backend.calls.some((c) => c.cmd === "stop"));
  const log = await h.waitFor((m) => m.type === "log" && /^estop \(native test stop\): released/.test(m.msg));
  assert.match(log.msg, /button:left/);
  const moves = h.backend.inputCalls("move").length;

  const later = await h.act({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(later.status, "rejected");
  assert.equal(later.code, "estop");
  const again = await h.call({ type: "hello", protocol: PROTOCOL, clock_ns: 0 });
  assert.ok(again.caps, "hello is still answered after estop");
  const scene = await h.call({ type: "scene" });
  assert.equal(scene.type, "scene");
  const release = await h.call({ type: "release" });
  assert.deepEqual(release.released, []);
  await new Promise((resolve) => setTimeout(resolve, 60));
  assert.equal(h.backend.inputCalls("move").length, moves, "estop stops all remaining steps");
  assert.equal(h.backend.stopped, true);
});

test("cancel withdraws only queued acts; ttl expires a request that waited too long", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  let releaseSample = null;
  let first = true;
  h.backend.override("sample", (cmd, backend) => {
    if (first) {
      first = false;
      return new Promise((resolve) => { releaseSample = () => resolve(backend.sampleReply()); });
    }
    return backend.defaultCall(cmd);
  });
  const blocked = h.startAct({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  await h.waitUntil(() => typeof releaseSample === "function");
  const queuedTwo = h.startAct({ op: "move", epoch: 1, at: { x: 6, y: 6 } });
  const queuedThree = h.startAct({ op: "press", epoch: 1, text: "A", hold_ms: 0 });
  const inputsBefore = h.backend.inputCalls().length;
  const cancel = await h.call({ type: "cancel", ids: [queuedTwo.id, queuedThree.id, 999, blocked.id] });
  assert.deepEqual(cancel.cancelled, [queuedTwo.id, queuedThree.id], "running and unknown ids are not cancelled");
  const r2 = await queuedTwo.receipt;
  const r3 = await queuedThree.receipt;
  assert.equal(r2.status, "rejected");
  assert.equal(r2.code, "cancelled");
  assert.equal(r3.code, "cancelled");
  assert.equal(r2.started_ns, r2.finished_ns);
  assert.equal(h.backend.inputCalls().length, inputsBefore, "queued acts touching no input yet");
  releaseSample();
  const firstReceipt = await blocked.receipt;
  assert.equal(firstReceipt.status, "applied");
  assert.equal(h.backend.inputCalls("move").length, 1, "cancelled moves never ran");
  h.backend.overrides.delete("sample");

  // TTL: an act queued behind a slow act is rejected as expired when it starts.
  let releaseSecond = null;
  let secondFirst = true;
  h.backend.override("sample", (cmd, backend) => {
    if (secondFirst) {
      secondFirst = false;
      return new Promise((resolve) => { releaseSecond = () => resolve(backend.sampleReply()); });
    }
    return backend.defaultCall(cmd);
  });
  const slow = h.startAct({ op: "move", epoch: 1, at: { x: 7, y: 7 } });
  await h.waitUntil(() => typeof releaseSecond === "function");
  const ttlAct = h.startAct({ op: "move", epoch: 1, at: { x: 8, y: 8 }, ttl_ms: 20 });
  h.advance(50);
  releaseSecond();
  const slowReceipt = await slow.receipt;
  assert.equal(slowReceipt.status, "applied");
  const expired = await ttlAct.receipt;
  assert.equal(expired.status, "rejected");
  assert.equal(expired.code, "expired");
  assert.match(expired.detail, /waited 50 ms for 20 ms/);
  assert.equal(h.backend.inputCalls("move").length, 2, "the expired act never moved the pointer");
  h.backend.overrides.delete("sample");
});

test("release during press hold wakes the act immediately and reports only actually lifted inputs", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const begun = h.startAct({ op: "press", epoch: 1, text: "Shift", hold_ms: 3000 });
  await h.waitUntil(() => h.backend.inputCalls("key_down").length === 1);
  const started = Date.now();
  const release = await h.call({ type: "release", keys: ["Shift"], buttons: [] });
  assert.deepEqual(release.released, ["key:Shift"]);
  const receipt = await begun.receipt;
  const elapsed = Date.now() - started;
  assert.ok(elapsed < 500, "release must not wait for hold_ms (elapsed " + elapsed + " ms)");
  assert.equal(receipt.status, "uncertain");
  assert.equal(receipt.code, "released");
  assert.match(receipt.detail, /key Shift was released by a concurrent release/);
  assert.match(receipt.detail, /after 0 of 1 key presses/);
  assert.match(receipt.detail, /the key Shift was released/);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  assert.equal(h.backend.inputCalls("key_up").length, 0, "the act did not send a duplicate key up");
  assert.ok(h.backend.calls.some((c) => c.cmd === "release" && (c.keys || []).includes("Shift")));
  const after = await h.call({ type: "release", keys: ["Shift"], buttons: [] });
  assert.deepEqual(after.released, []);

  // Releasing an unrelated, not-held key does not interrupt another act.
  const control = h.startAct({ op: "press", epoch: 1, text: "Control", hold_ms: 60 });
  await h.waitUntil(() => h.backend.inputCalls("key_down").some((c) => c.key === "Control"));
  const unrelated = await h.call({ type: "release", keys: ["Shift"], buttons: [] });
  assert.deepEqual(unrelated.released, []);
  const controlReceipt = await control.receipt;
  assert.equal(controlReceipt.status, "applied");
  assert.equal(controlReceipt.detail, "key=Control; hold_ms=60");

  // The same abort path applies to a held mouse button.
  const heldClick = h.startAct({ op: "click", epoch: 1, at: { x: 10, y: 10 }, button: "left", hold_ms: 3000 });
  await h.waitUntil(() => h.backend.held.buttons.includes("left"));
  const startedClick = Date.now();
  const buttonRelease = await h.call({ type: "release", keys: [], buttons: ["left"] });
  assert.deepEqual(buttonRelease.released, ["button:left"]);
  const clickReceipt = await heldClick.receipt;
  assert.ok(Date.now() - startedClick < 500);
  assert.equal(clickReceipt.status, "uncertain");
  assert.equal(clickReceipt.code, "released");
  assert.match(clickReceipt.detail, /button left was released by a concurrent release/);
  assert.match(clickReceipt.detail, /the button left was released/);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
});

test("bye releases held inputs, shuts the helper down and exits after replying", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  await h.act({ op: "hold_key", epoch: 1, text: "Shift" });
  await h.act({ op: "hold_button", epoch: 1, text: "left" });
  assert.deepEqual(h.backend.held, { keys: ["Shift"], buttons: ["left"] });
  const bye = await h.call({ type: "bye" });
  assert.equal(bye.type, "bye");
  assert.deepEqual(Object.keys(bye).sort(), ["id", "type"]);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  assert.ok(h.backend.calls.some((c) => c.cmd === "shutdown"));
  assert.equal(await h.adapter.closed, 0);
  assert.equal(h.messages.some((m) => m.type === "estop"), false);

  const h2 = createHarness();
  t.after(() => h2.cleanup());
  await h2.hello();
  await h2.act({ op: "hold_key", epoch: 1, text: "A" });
  const eof = h2.adapter.eof();
  assert.equal(await eof, 0);
  assert.deepEqual(h2.backend.held, { keys: [], buttons: [] });
  assert.ok(h2.backend.calls.some((c) => c.cmd === "shutdown"));
  assert.equal(h2.messages.some((m) => m.type === "bye"), false);
});

test("tri-state receipts: SendInput failure, partial steps and timeouts are uncertain", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();

  // A SendInput failure on the first motion step is uncertain, not applied.
  h.backend.once("input:move", () => ({ type: "reply", seq: 0, ok: false, code: "sendinput_failed", message: "SendInput returned 0 (5)" }));
  const failedMove = await h.act({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(failedMove.status, "uncertain");
  assert.equal(failedMove.code, "sendinput_failed");
  assert.match(failedMove.detail, /SendInput returned 0/);
  assert.equal(h.backend.cursor && h.backend.cursor.x, 150, "the fake device did not move");

  // A pre-injection gate refusal before any successful step is rejected.
  h.backend.once("input:move", () => ({ type: "reply", seq: 0, ok: false, code: "epoch_mismatch", message: "scene epoch is 9" }));
  const gated = await h.act({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(gated.status, "rejected");
  assert.equal(gated.code, "epoch_mismatch");
  assert.equal(gated.started_ns, gated.finished_ns);

  // Partial click: the atomic move+down step failed.
  h.backend.once("input:move_down", () => ({ type: "reply", seq: 0, ok: false, code: "sendinput_failed", message: "SendInput returned 0" }));
  const failedDown = await h.act({ op: "click", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(failedDown.status, "uncertain");
  assert.equal(failedDown.code, "sendinput_failed");
  assert.match(failedDown.detail, /SendInput returned 0/);
  assert.match(failedDown.detail, /the button left was not pressed/);
  assert.ok(!/the button left was released/.test(failedDown.detail), "a failed first press must not be reported as released");
  assert.equal(h.backend.inputCalls("button_up").length, 0);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });

  // Button up fails, then the cleanup release succeeds: the receipt says the
  // button was actually released, and the helper holds nothing.
  h.backend.once("input:button_up", () => ({ type: "reply", seq: 0, ok: false, code: "sendinput_failed", message: "SendInput returned 0" }));
  const cleaned = await h.act({ op: "click", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(cleaned.status, "uncertain");
  assert.equal(cleaned.code, "sendinput_failed");
  assert.match(cleaned.detail, /the button left was released/);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });

  // Button up fails, and the cleanup release also fails: the button stays
  // held and the receipt must not claim it was released.
  h.backend.once("input:button_up", () => ({ type: "reply", seq: 0, ok: false, code: "sendinput_failed", message: "SendInput returned 0" }));
  h.backend.once("release", () => ({
    type: "reply", seq: 0, ok: false, code: "release_failed", message: "SendInput could not lift the button",
    released: [], held: { keys: [], buttons: ["left"] }, failures: 1,
  }));
  const stuck = await h.act({ op: "click", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(stuck.status, "uncertain");
  assert.match(stuck.detail, /the button left was not confirmed released/);
  assert.deepEqual(h.backend.held.buttons, ["left"]);
  const retry = await h.call({ type: "release", keys: [], buttons: ["left"] });
  assert.deepEqual(retry.released, ["button:left"]);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });

  // A scene sample timeout before any device step is rejected internal.
  const hTimeout = createHarness({ callTimeoutMs: 25 });
  t.after(() => hTimeout.cleanup());
  await hTimeout.hello();
  hTimeout.backend.once("sample", () => new Promise(() => {}));
  const timedOut = await hTimeout.act({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(timedOut.status, "rejected");
  assert.equal(timedOut.code, "internal");
  assert.match(timedOut.detail, /timed out/);
  const afterTimeout = await hTimeout.act({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  assert.equal(afterTimeout.status, "applied", "the adapter still works after a bounded read timeout");

  // A timeout during the first input step is ambiguous and therefore uncertain.
  hTimeout.backend.once("input:move", () => new Promise(() => {}));
  const stepTimeout = await hTimeout.act({ op: "move", epoch: 1, at: { x: 6, y: 6 } });
  assert.equal(stepTimeout.status, "uncertain");
  assert.equal(stepTimeout.code, "internal");
  assert.match(stepTimeout.detail, /timed out during an input step/);

  // A drag whose mid-way scene check times out lifts the button, reports the
  // steps taken and stays uncertain.
  const hDrag = createHarness({ callTimeoutMs: 25 });
  t.after(() => hDrag.cleanup());
  await hDrag.hello();
  let samples = 0;
  hDrag.backend.override("sample", (cmd, backend) => {
    samples += 1;
    if (samples === 4) return new Promise(() => {});
    return backend.defaultCall(cmd);
  });
  const dragTimeout = await hDrag.act({ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 42, y: 10 }, button: "left" });
  assert.equal(dragTimeout.status, "uncertain");
  assert.equal(dragTimeout.code, "internal");
  assert.match(dragTimeout.detail, /drag scene could not be verified/);
  assert.match(dragTimeout.detail, /after 0 of 2 steps/);
  assert.match(dragTimeout.detail, /the destination was not reached/);
  assert.match(dragTimeout.detail, /the button left was released/);
  assert.deepEqual(hDrag.backend.held, { keys: [], buttons: [] });
  assert.equal(hDrag.backend.inputCalls().filter((c) => c.action === "move_down").length, 1);
  hDrag.backend.overrides.delete("sample");

  // A release command that times out yields an error envelope and keeps held
  // inputs for a later retry.
  const hRelease = createHarness({ callTimeoutMs: 25 });
  t.after(() => hRelease.cleanup());
  await hRelease.hello();
  await hRelease.act({ op: "hold_key", epoch: 1, text: "Shift" });
  hRelease.backend.once("release", () => new Promise(() => {}));
  const failedRelease = await hRelease.call({ type: "release", keys: ["Shift"], buttons: [] });
  assert.equal(failedRelease.error.code, "internal");
  assert.match(failedRelease.error.message, /timed out/);
  assert.deepEqual(hRelease.backend.held.keys, ["Shift"]);
  const retryRelease = await hRelease.call({ type: "release", keys: ["Shift"], buttons: [] });
  assert.deepEqual(retryRelease.released, ["key:Shift"]);
});

test("capture validates the request, returns frame geometry and discards changing scenes", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const device = await h.call({ type: "capture", roi: { x: 10, y: 10, width: 100, height: 60 }, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.equal(device.type, "capture");
  assert.equal(device.frame.w, 200);
  assert.equal(device.frame.h, 120);
  assert.equal(device.frame.format, "png");
  assert.equal(Buffer.from(device.frame.bytes, "base64").toString(), "memory-frame|png|200x120");
  assert.deepEqual(device.geometry, {
    roi: { x: 10, y: 10, width: 100, height: 60 },
    origin_dev: { x: 20, y: 20 }, scale: "device", dpr: 2, width: 200, height: 120,
    viewport: { w: 500, h: 300 },
  });
  assert.ok(device.started_ns <= device.finished_ns);
  const captureCall = h.backend.calls.find((c) => c.cmd === "capture");
  assert.deepEqual(captureCall, {
    cmd: "capture", epoch: 1, format: "png", quality: 90, scale: "device",
    roi: { x: 10, y: 10, width: 100, height: 60 },
  });

  const css = await h.call({ type: "capture", roi: { x: 10, y: 10, width: 100, height: 60 }, scale: "css", format: "jpeg", quality: 55, caret: "hide" });
  assert.equal(css.frame.w, 100);
  assert.equal(css.frame.h, 60);
  assert.equal(css.frame.format, "jpeg");
  assert.deepEqual(css.geometry, {
    roi: { x: 10, y: 10, width: 100, height: 60 },
    origin_dev: { x: 10, y: 10 }, scale: "css", dpr: 2, width: 100, height: 60,
    viewport: { w: 500, h: 300 },
  });
  const cssCall = h.backend.calls.filter((c) => c.cmd === "capture").at(-1);
  assert.equal(cssCall.format, "jpeg");
  assert.equal(cssCall.quality, 55);
  assert.equal(cssCall.scale, "css");

  const full = await h.call({ type: "capture", roi: null, scale: "device", format: "jpeg", quality: 80, caret: "initial" });
  assert.equal(full.frame.w, 1000);
  assert.equal(full.frame.h, 600);
  assert.deepEqual(full.geometry.roi, { x: 0, y: 0, width: 500, height: 300 });
  assert.deepEqual(full.geometry.origin_dev, { x: 0, y: 0 });

  const capturesBefore = h.backend.calls.filter((c) => c.cmd === "capture").length;
  const badRequests = [
    [{ format: "raw", scale: "device", roi: null }, "unsupported_format"],
    [{ format: "png", scale: "weird", roi: null }, "invalid_request"],
    [{ format: "png", scale: "device", quality: 101, roi: null }, "invalid_request"],
    [{ format: "png", scale: "device", quality: -1, roi: null }, "invalid_request"],
    [{ format: "png", scale: "device", quality: 4.5, roi: null }, "invalid_request"],
    [{ format: "png", scale: "device", caret: "blink", roi: null }, "invalid_request"],
    [{ format: "png", scale: "device", roi: { x: 0, y: 0, width: 501, height: 10 } }, "roi_outside_viewport"],
    [{ format: "png", scale: "device", roi: { x: 0, y: 0, width: 0, height: 10 } }, "roi_outside_viewport"],
    [{ format: "png", scale: "device", roi: { x: -1, y: 0, width: 10, height: 10 } }, "roi_outside_viewport"],
    [{ format: "png", scale: "device", roi: { x: 0.5, y: 0, width: 10, height: 10 } }, "invalid_request"],
    [{ format: "png", scale: "device", roi: "all" }, "invalid_request"],
  ];
  for (const [partial, code] of badRequests) {
    const reply = await h.call({ type: "capture", quality: 90, caret: "initial", format: "png", scale: "device", roi: null, ...partial });
    assert.equal(reply.error && reply.error.code, code, JSON.stringify(partial));
  }
  assert.equal(h.backend.calls.filter((c) => c.cmd === "capture").length, capturesBefore, "invalid captures never reach the helper");

  // Background or hidden targets cannot be captured (the screen would not
  // belong to the configured target).
  h.backend.observe({ foreground: false });
  const background = await h.call({ type: "capture", roi: null, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.equal(background.error.code, "capture_failed");
  h.backend.observe({ foreground: true, visible: false });
  const hidden = await h.call({ type: "capture", roi: null, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.equal(hidden.error.code, "capture_failed");
  h.backend.observe({ visible: true, foreground: true });
  const sceneNow = await h.call({ type: "scene" });
  assert.equal(h.backend.calls.filter((c) => c.cmd === "capture").length, capturesBefore);
  const captureEpoch = sceneNow.epoch;

  // A scene change between the before and after reads discards the frame.
  h.backend.once("capture", (cmd, backend) => {
    const reply = backend.defaultCall(cmd);
    backend.observe({ title: "changed during capture" });
    return reply;
  });
  const changed = await h.call({ type: "capture", roi: { x: 1, y: 1, width: 10, height: 10 }, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.equal(changed.error.code, "scene_changed");
  assert.equal(changed.frame, undefined);
  const afterChange = await h.call({ type: "scene" });
  assert.ok(afterChange.epoch > captureEpoch);

  // Helper-side failures map to protocol error codes.
  h.backend.once("capture", () => ({ type: "reply", seq: 0, ok: false, code: "capture_failed", message: "screen locked" }));
  const failed = await h.call({ type: "capture", roi: null, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.equal(failed.error.code, "capture_failed");
  assert.match(failed.error.message, /screen locked/);
  h.backend.once("capture", () => ({ type: "reply", seq: 0, ok: false, code: "epoch_mismatch", message: "epoch" }));
  const raced = await h.call({ type: "capture", roi: null, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.equal(raced.error.code, "scene_changed");

  // A capture timeout is an internal error, never a partial frame.
  const hTimeout = createHarness({ callTimeoutMs: 25 });
  t.after(() => hTimeout.cleanup());
  await hTimeout.hello();
  hTimeout.backend.once("capture", () => new Promise(() => {}));
  const timedOut = await hTimeout.call({ type: "capture", roi: null, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.equal(timedOut.error.code, "internal");
  assert.match(timedOut.error.message, /timed out/);
});

test("target destruction releases input, emits scene then estop, and settles active and queued acts", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  const active = h.startAct({ op: "press", epoch: 1, text: "Shift", hold_ms: 3000 });
  await h.waitUntil(() => h.backend.inputCalls("key_down").some((c) => c.key === "Shift"));
  const queued = h.startAct({ op: "move", epoch: 1, at: { x: 5, y: 5 } });
  h.backend.observe({ exists: false, visible: false, foreground: false, minimized: false, width: 0, height: 0, dpi: 0, originX: 0, originY: 0 });
  const activeReceipt = await active.receipt;
  assert.equal(activeReceipt.status, "uncertain");
  assert.equal(activeReceipt.code, "target_detached");
  assert.match(activeReceipt.detail, /target destroyed/);
  assert.match(activeReceipt.detail, /after 0 of 1 key presses/);
  assert.match(activeReceipt.detail, /the key Shift was released/);
  const queuedReceipt = await queued.receipt;
  assert.equal(queuedReceipt.status, "rejected");
  assert.equal(queuedReceipt.code, "target_detached");
  const sceneEvent = await h.waitFor((m) => m.type === "event" && m.kind === "scene" && m.epoch === 2);
  assert.equal(sceneEvent.visible, false);
  assert.equal(sceneEvent.foreground, false);
  assert.equal(sceneEvent.viewport, undefined);
  const estop = await h.waitFor((m) => m.type === "estop");
  assert.equal(estop.reason, "target destroyed");
  const sceneIndex = h.messages.findIndex((m) => m.type === "event" && m.kind === "scene" && m.epoch === 2);
  const estopIndex = h.messages.findIndex((m) => m.type === "estop");
  assert.ok(sceneIndex < estopIndex, "scene event is emitted before estop");
  assert.equal(await h.adapter.closed, 0);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  assert.ok(h.backend.calls.some((c) => c.cmd === "shutdown"));
});

test("unexpected helper exit emits estop, settles requests and closes", async (t) => {
  const h = createHarness();
  t.after(() => h.cleanup());
  await h.hello();
  let releaseSample = null;
  h.backend.override("sample", (cmd, backend) => new Promise((resolve) => { releaseSample = () => resolve(backend.sampleReply()); }));
  const active = h.startAct({ op: "move", epoch: 1, at: { x: 1, y: 1 } });
  await h.waitUntil(() => typeof releaseSample === "function");
  const queued = h.startAct({ op: "move", epoch: 1, at: { x: 2, y: 2 } });
  h.backend.crash(7);
  const activeReceipt = await active.receipt;
  assert.equal(activeReceipt.status, "rejected", "the active act never touched the device");
  assert.equal(activeReceipt.code, "internal");
  assert.match(activeReceipt.detail, /native helper exited/);
  const queuedReceipt = await queued.receipt;
  assert.equal(queuedReceipt.status, "rejected");
  assert.equal(queuedReceipt.code, "estop");
  const estop = await h.waitFor((m) => m.type === "estop");
  assert.equal(estop.reason, "native helper exited");
  await h.waitFor((m) => m.type === "log" && m.level === "error");
  assert.equal(await h.adapter.closed, 1);
});

test("helper commands are encoded deterministically and CLI config validation is strict", () => {
  assert.equal(encodeHelperCommand({ cmd: "sample" }), "sample");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "move", epoch: 3, x: 120, y: 80 }), "input move 3 120 80");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "restore_move", epoch: 3, x: 10, y: 20 }), "input restore 3 10 20");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "button_down", epoch: 3, button: "left" }), "input down 3 left");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "button_up", epoch: 3, button: "right" }), "input up 3 right");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "key_down", epoch: 3, key: "Shift" }), "input keydown 3 Shift");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "key_up", epoch: 3, key: "F12" }), "input keyup 3 F12");
  assert.equal(encodeHelperCommand({ cmd: "input", action: "wheel", epoch: 3, dx: 0, dy: -40 }), "input wheel 3 0 -40");
  assert.equal(encodeHelperCommand({ cmd: "release", keys: null, buttons: null }), "release * *");
  assert.equal(encodeHelperCommand({ cmd: "release", keys: [], buttons: ["left"] }), "release - left");
  assert.equal(encodeHelperCommand({ cmd: "release", keys: ["Shift", "Control"], buttons: [] }), "release Shift,Control -");
  assert.equal(encodeHelperCommand({ cmd: "focus", epoch: 2, restore: true }), "focus 2 1");
  assert.equal(encodeHelperCommand({ cmd: "focus", epoch: 2, restore: false }), "focus 2 0");
  assert.equal(encodeHelperCommand({ cmd: "capture", epoch: 2, format: "png", quality: 90, scale: "device", roi: { x: 1, y: 2, width: 3, height: 4 } }), "capture 2 png 90 device 1 2 3 4");
  assert.equal(encodeHelperCommand({ cmd: "stop" }), "stop");
  assert.equal(encodeHelperCommand({ cmd: "shutdown" }), "shutdown");

  assert.deepEqual(parseConfig(["--owned-fixture"]), {
    mode: "owned", title: null, processName: null, fixtureLog: null, fixtureTrigger: null, stepDelayMs: 0,
  });
  const owned = parseConfig(["--owned-fixture", "--fixture-log", "C:\\temp\\out.jsonl", "--fixture-trigger", "C:\\temp\\go.txt", "--fixture-step-delay-ms", "25"]);
  assert.equal(owned.mode, "owned");
  assert.equal(owned.fixtureLog, "C:\\temp\\out.jsonl");
  assert.equal(owned.fixtureTrigger, "C:\\temp\\go.txt");
  assert.equal(owned.stepDelayMs, 25);
  assert.equal(parseConfig(["--title", "A window title"]).title, "A window title");
  assert.equal(parseConfig(["--process", "notepad"]).processName, "notepad");

  const bad = [
    [],
    ["--title"],
    ["--title", "   "],
    ["--process", ""],
    ["--title", "A", "--process", "app"],
    ["--owned-fixture", "--title", "A"],
    ["--fixture-log", "x"],
    ["--owned-fixture", "--fixture-step-delay-ms", "5000"],
    ["--owned-fixture", "--fixture-step-delay-ms", "-1"],
    ["--owned-fixture", "--fixture-step-delay-ms", "1.5"],
    ["--unknown"],
    ["--title", "A", "--fixture-log", "x"],
  ];
  for (const argv of bad) assert.throws(() => parseConfig(argv), JSON.stringify(argv));
  assert.equal(typeof KEYS.length, "number");
  assert.equal(new Set(KEYS).size, 68, "the host key table has 68 named keys");
  assert.ok(KEYS.includes("CapsLock") && KEYS.includes("PageUp") && KEYS.includes("F12"));
});


// --------------------------------------------------------------- race regression
// Reviewer regression: estop/bye/disconnect while a device-effecting helper
// command has already been issued but its success reply has not arrived must
// never be reported as rejected. The fake helper below applies the input
// effect immediately (like SendInput inside the real helper), then holds the
// reply until the test releases/rejects the gate.
class DelayedBackend extends MemoryBackend {
  constructor(options = {}) {
    super(options);
    this.gates = new Map();
    this.effects = [];
  }

  delayNext(key, options = {}) {
    const gate = { before: options.before === true };
    gate.promise = new Promise((resolve, reject) => { gate.resolve = resolve; gate.reject = reject; });
    const queue = this.gates.get(key) || [];
    queue.push(gate);
    this.gates.set(key, queue);
    return gate;
  }

  delayInput(action, options) {
    return this.delayNext("input:" + action, options);
  }

  async call(cmd) {
    if (this.dead) throw new Error("native helper exited");
    const key = cmd.cmd === "input" ? "input:" + cmd.action : cmd.cmd;
    this.calls.push(clone(cmd));
    const queue = this.gates.get(key);
    const gate = queue && queue.length ? queue.shift() : null;
    if (gate && gate.before) await gate.promise;
    const handler = this.overrides.get(key);
    let reply;
    if (handler) reply = await handler(cmd, this);
    else reply = this.defaultCall(cmd);
    this.effects.push(key);
    if (gate) {
      if (gate.before) this.effects.push("reply:" + key);
      else {
        await gate.promise;
        this.effects.push("reply:" + key);
      }
    }
    return reply;
  }

  disconnectAfterEffect(code = 1) {
    // A helper that exits after the effect: its own stdin-EOF cleanup lifts
    // held inputs, and later adapter calls cannot reach it any more.
    const released = this.lift({ keys: [...this.held.keys], buttons: [...this.held.buttons] });
    this.dead = true;
    this.emit({ type: "exit", code, signal: null });
    return released;
  }
}

function delayedHarness(t, options = {}) {
  const backend = new DelayedBackend(options);
  const h = createHarness({ backend, callTimeoutMs: options.callTimeoutMs ?? 2000 });
  t.after(() => h.cleanup());
  return h;
}

function inputCallCount(backend, action) {
  return backend.calls.filter((c) => c.cmd === "input" && c.action === action).length;
}

test("estop while a helper input reply is pending returns uncertain and lifts the claimed input on every op path", async (t) => {
  const scenarios = [
    { name: "move", msg: { op: "move", at: { x: 10, y: 10 } }, pending: "move", extras: [] },
    { name: "click", msg: { op: "click", at: { x: 10, y: 10 } }, pending: "move_down", extras: ["after 0 of 1 clicks", "the button left was released"] },
    { name: "drag", msg: { op: "drag", from: { x: 10, y: 10 }, at: { x: 42, y: 10 } }, pending: "move_down", extras: ["after 0 of 2 steps", "the destination was not reached", "the button left was released"] },
    { name: "press", msg: { op: "press", text: "A", hold_ms: 0 }, pending: "key_down", extras: ["after 0 of 1 key presses", "the key A was released"] },
    { name: "key_down", msg: { op: "key_down", text: "B" }, pending: "key_down", extras: ["the key B was released"] },
    { name: "hold_key", msg: { op: "hold_key", text: "Shift" }, pending: "key_down", extras: ["the key Shift was released"] },
    { name: "hold_button", msg: { op: "hold_button", text: "left" }, pending: "button_down", extras: ["the button left was released"] },
    { name: "scroll", msg: { op: "scroll", at: { x: 10, y: 10 }, text: "0,40" }, pending: "wheel", extras: [] },
    { name: "focus", msg: { op: "focus" }, pending: "focus", command: true, extras: [] },
    { name: "key_up", setup: async (h) => {
      const held = await h.act({ op: "hold_key", epoch: 1, text: "C" });
      assert.equal(held.status, "applied");
    }, msg: { op: "key_up", text: "C" }, pending: "key_up", extras: [] },
  ];
  for (const scenario of scenarios) {
    const h = delayedHarness(t);
    await h.hello();
    if (scenario.setup) await scenario.setup(h);
    const gate = scenario.command ? h.backend.delayNext(scenario.pending) : h.backend.delayInput(scenario.pending);
    const begun = h.startAct({ ...scenario.msg, epoch: 1 });
    const effectKey = scenario.command ? scenario.pending : "input:" + scenario.pending;
    await h.waitUntil(() => h.backend.effects.includes(effectKey));
    const pendingBefore = scenario.command ? 1 : inputCallCount(h.backend, scenario.pending);
    assert.equal(pendingBefore, 1, scenario.name + ": exactly one helper command was issued");
    h.advance(5);
    h.send({ type: "estop", reason: "race-estop" });
    const receipt = await begun.receipt;
    assert.equal(receipt.status, "uncertain", scenario.name + " must not be rejected: " + JSON.stringify(receipt));
    assert.equal(receipt.code, "estop", scenario.name);
    assert.match(receipt.detail, /interrupted by estop: race-estop/, scenario.name);
    assert.ok(receipt.detail.includes("helper " + scenario.pending + " command was already issued and its outcome is uncertain"), scenario.name + ": " + receipt.detail);
    for (const text of scenario.extras) assert.ok(receipt.detail.includes(text), scenario.name + " detail should include " + text + ": " + receipt.detail);
    assert.ok(receipt.started_ns < receipt.finished_ns, scenario.name + ": started is before the interrupt");
    await h.waitUntil(() => h.backend.held.keys.length === 0 && h.backend.held.buttons.length === 0);
    // The delayed reply arrives after the estop: it must not replay or change the receipt.
    gate.resolve();
    await new Promise((resolve) => setTimeout(resolve, 20));
    const release = await h.call({ type: "release", keys: null, buttons: null });
    assert.deepEqual(release.released, [], scenario.name + ": nothing remains held");
    assert.deepEqual(h.backend.held, { keys: [], buttons: [] }, scenario.name);
    if (!scenario.command) assert.equal(inputCallCount(h.backend, scenario.pending), pendingBefore, scenario.name + ": no replay");
    const receipts = h.messages.filter((m) => m.type === "act" && m.id === begun.id);
    assert.equal(receipts.length, 1, scenario.name + ": exactly one receipt");
    assert.equal(receipts[0].status, "uncertain");
  }
});

test("bye and stdin EOF while a helper input reply is pending return uncertain, release the input and exit", async (t) => {
  const scenarios = [
    { name: "click", msg: { op: "click", at: { x: 10, y: 10 } }, pending: "move_down", extras: ["after 0 of 1 clicks", "the button left was released"] },
    { name: "press", msg: { op: "press", text: "A", hold_ms: 0 }, pending: "key_down", extras: ["after 0 of 1 key presses", "the key A was released"] },
    { name: "drag", msg: { op: "drag", from: { x: 10, y: 10 }, at: { x: 42, y: 10 } }, pending: "move_down", extras: ["after 0 of 2 steps", "the destination was not reached", "the button left was released"] },
    { name: "hold_key", msg: { op: "hold_key", text: "Shift" }, pending: "key_down", extras: ["the key Shift was released"] },
  ];
  for (const scenario of scenarios) {
    const h = delayedHarness(t);
    await h.hello();
    const gate = h.backend.delayInput(scenario.pending);
    const begun = h.startAct({ ...scenario.msg, epoch: 1 });
    await h.waitUntil(() => h.backend.effects.includes("input:" + scenario.pending));
    const pendingBefore = inputCallCount(h.backend, scenario.pending);
    assert.equal(pendingBefore, 1);
    h.advance(5);
    const byePromise = h.call({ type: "bye" });
    const receipt = await begun.receipt;
    const byeReply = await byePromise;
    assert.equal(byeReply.type, "bye", scenario.name);
    assert.equal(receipt.status, "uncertain", scenario.name + " bye must not be rejected: " + JSON.stringify(receipt));
    assert.equal(receipt.code, "estop");
    assert.match(receipt.detail, /interrupted by adapter shutdown/, scenario.name);
    assert.ok(receipt.detail.includes("helper " + scenario.pending + " command was already issued and its outcome is uncertain"), scenario.name + ": " + receipt.detail);
    for (const text of scenario.extras) assert.ok(receipt.detail.includes(text), scenario.name + " detail should include " + text + ": " + receipt.detail);
    assert.ok(receipt.started_ns < receipt.finished_ns);
    assert.equal(await h.adapter.closed, 0);
    assert.deepEqual(h.backend.held, { keys: [], buttons: [] }, scenario.name + ": input lifted on exit");
    assert.ok(h.backend.calls.some((c) => c.cmd === "shutdown"));
    gate.resolve();
    await new Promise((resolve) => setTimeout(resolve, 20));
    assert.equal(inputCallCount(h.backend, scenario.pending), pendingBefore, scenario.name + ": no replay after late reply");
    const receipts = h.messages.filter((m) => m.type === "act" && m.id === begun.id);
    assert.equal(receipts.length, 1);
    assert.equal(receipts[0].status, "uncertain");
  }

  // stdin EOF follows the same abort path as bye (no bye reply is emitted).
  const h = delayedHarness(t);
  await h.hello();
  const gate = h.backend.delayInput("key_down");
  const begun = h.startAct({ op: "press", epoch: 1, text: "A", hold_ms: 0 });
  await h.waitUntil(() => h.backend.effects.includes("input:key_down"));
  h.advance(5);
  const eofPromise = h.adapter.eof();
  const receipt = await begun.receipt;
  assert.equal(receipt.status, "uncertain", "EOF while pending must not be rejected: " + JSON.stringify(receipt));
  assert.equal(receipt.code, "estop");
  assert.match(receipt.detail, /interrupted by adapter shutdown/);
  assert.match(receipt.detail, /the key A was released/);
  assert.ok(receipt.started_ns < receipt.finished_ns);
  assert.equal(await eofPromise, 0);
  assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  assert.equal(h.messages.some((m) => m.type === "bye"), false);
  gate.resolve();
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(inputCallCount(h.backend, "key_down"), 1, "EOF did not replay the command");
});

test("disconnect or unexpected helper exit while an input reply is pending returns uncertain, never rejected", async (t) => {
  // Broken reply while the helper can still process cleanup release.
  {
    const h = delayedHarness(t);
    await h.hello();
    const gate = h.backend.delayInput("key_down");
    const begun = h.startAct({ op: "press", epoch: 1, text: "A", hold_ms: 0 });
    await h.waitUntil(() => h.backend.effects.includes("input:key_down"));
    assert.deepEqual(h.backend.held.keys, ["A"]);
    h.advance(5);
    gate.reject(new Error("native helper pipe closed"));
    const receipt = await begun.receipt;
    assert.equal(receipt.status, "uncertain", "broken reply must be uncertain: " + JSON.stringify(receipt));
    assert.equal(receipt.code, "internal");
    assert.match(receipt.detail, /native helper failed during an input step: native helper pipe closed/);
    assert.match(receipt.detail, /the key A was released/);
    assert.ok(receipt.started_ns < receipt.finished_ns);
    assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
    const release = await h.call({ type: "release", keys: null, buttons: null });
    assert.deepEqual(release.released, []);
    assert.equal(inputCallCount(h.backend, "key_down"), 1, "no replay after broken reply");
    assert.equal(h.messages.filter((m) => m.type === "act" && m.id === begun.id).length, 1);
  }

  // Helper exits while its input command is in flight. Its own EOF cleanup
  // lifts the button, but the adapter cannot confirm that so it must say so.
  {
    const h = delayedHarness(t);
    await h.hello();
    const gate = h.backend.delayInput("move_down");
    const begun = h.startAct({ op: "click", epoch: 1, at: { x: 10, y: 10 } });
    await h.waitUntil(() => h.backend.effects.includes("input:move_down"));
    assert.deepEqual(h.backend.held.buttons, ["left"]);
    h.advance(5);
    const releasedByHelper = h.backend.disconnectAfterEffect(1);
    assert.deepEqual(releasedByHelper.sort(), ["button:left"]);
    const receipt = await begun.receipt;
    assert.equal(receipt.status, "uncertain", "helper exit while pending must be uncertain: " + JSON.stringify(receipt));
    assert.equal(receipt.code, "internal");
    assert.match(receipt.detail, /native helper exited/);
    assert.ok(receipt.detail.includes("helper move_down command was already issued and its outcome is uncertain"), receipt.detail);
    assert.match(receipt.detail, /after 0 of 1 clicks/);
    assert.match(receipt.detail, /the button left was not confirmed released/);
    assert.ok(receipt.started_ns < receipt.finished_ns);
    assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
    const estop = await h.waitFor((m) => m.type === "estop");
    assert.equal(estop.reason, "native helper exited");
    assert.equal(await h.adapter.closed, 1);
    assert.equal(inputCallCount(h.backend, "move_down"), 1, "no replay after helper exit");
    assert.equal(h.messages.filter((m) => m.type === "act" && m.id === begun.id).length, 1);
    gate.resolve();
    await new Promise((resolve) => setTimeout(resolve, 20));
    assert.equal(inputCallCount(h.backend, "move_down"), 1);
  }
});

test("tri-state boundary: explicit pre-injection refusal is rejected, but unknown outcomes and post-effect refusals are uncertain", async (t) => {
  // A delayed explicit pre-injection refusal, with no prior effect, is rejected.
  {
    const h = delayedHarness(t);
    await h.hello();
    h.backend.override("input:move", () => ({ type: "reply", seq: 0, ok: false, code: "epoch_mismatch", message: "scene epoch is 2" }));
    const gate = h.backend.delayInput("move", { before: true });
    const begun = h.startAct({ op: "move", epoch: 1, at: { x: 10, y: 10 } });
    await h.waitUntil(() => inputCallCount(h.backend, "move") === 1);
    assert.equal(h.messages.some((m) => m.type === "act" && m.id === begun.id), false, "no receipt before the helper answers");
    gate.resolve();
    const receipt = await begun.receipt;
    assert.equal(receipt.status, "rejected", "helper proved no injection happened: " + JSON.stringify(receipt));
    assert.equal(receipt.code, "epoch_mismatch");
    assert.equal(receipt.detail, "scene epoch is 2");
    assert.equal(receipt.started_ns, receipt.finished_ns, "rejected uses the decision instant");
    assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
  }

  // If estop arrives before that same refusal reply, the outcome is unknown.
  {
    const h = delayedHarness(t);
    await h.hello();
    h.backend.override("input:move", () => ({ type: "reply", seq: 0, ok: false, code: "epoch_mismatch", message: "scene epoch is 2" }));
    const gate = h.backend.delayInput("move", { before: true });
    const begun = h.startAct({ op: "move", epoch: 1, at: { x: 10, y: 10 } });
    await h.waitUntil(() => inputCallCount(h.backend, "move") === 1);
    h.advance(5);
    h.send({ type: "estop", reason: "race-estop" });
    const receipt = await begun.receipt;
    assert.equal(receipt.status, "uncertain", "estop before the refusal reply cannot be rejected: " + JSON.stringify(receipt));
    assert.equal(receipt.code, "estop");
    assert.ok(receipt.started_ns < receipt.finished_ns);
    gate.resolve();
    await new Promise((resolve) => setTimeout(resolve, 20));
    const release = await h.call({ type: "release", keys: null, buttons: null });
    assert.deepEqual(release.released, []);
    assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
    assert.equal(h.messages.filter((m) => m.type === "act" && m.id === begun.id).length, 1);
  }

  // A drag whose start press succeeded and whose next step is explicitly
  // refused before injection is still uncertain: the button was already down
  // and the receipt cleanup has to lift it.
  {
    const h = delayedHarness(t);
    await h.hello();
    h.backend.override("input:move", () => {
      h.advance(5);
      return { type: "reply", seq: 0, ok: false, code: "epoch_mismatch", message: "step refused" };
    });
    const receipt = await h.act({ op: "drag", epoch: 1, from: { x: 10, y: 10 }, at: { x: 42, y: 10 }, button: "left" });
    assert.equal(receipt.status, "uncertain", "a post-effect refusal cannot be rejected: " + JSON.stringify(receipt));
    assert.equal(receipt.code, "epoch_mismatch");
    assert.match(receipt.detail, /step refused/);
    assert.match(receipt.detail, /after 0 of 2 steps/);
    assert.match(receipt.detail, /the destination was not reached/);
    assert.match(receipt.detail, /the button left was released/);
    assert.ok(receipt.started_ns < receipt.finished_ns);
    assert.deepEqual(h.backend.held, { keys: [], buttons: [] });
    assert.equal(inputCallCount(h.backend, "move_down"), 1);
    assert.equal(inputCallCount(h.backend, "move"), 1, "no automatic replay of the refused step");
  }
});
