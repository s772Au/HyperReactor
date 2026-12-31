// A private, synthetic window. No OS input, screen reads or browser APIs.
import { createInterface } from "node:readline";

const protocol = "hyperreactor-adapter/1";
const ops = ["move", "hold_button", "hold_key", "key_down", "key_up"];
const buttons = ["left", "middle", "right"];
const keys = new Set([
  ..."ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789", "Shift", "Control", "Alt", "Meta",
  "Enter", "Escape", "Space", "Tab", "Backspace", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
  "CapsLock", "PageUp", "PageDown", "End", "Home", "Insert", "Delete",
  ...Array.from({ length: 12 }, (_, i) => `F${i + 1}`),
]);
const origin = process.hrtime.bigint();
const now = () => Number(process.hrtime.bigint() - origin);

function validSample(s) {
  return s?.id === 1 && [s.x, s.y, s.width, s.height, s.dpi].every(Number.isSafeInteger)
    && s.width > 0 && s.height > 0 && s.dpi > 0
    && typeof s.visible === "boolean" && typeof s.foreground === "boolean";
}

// The window owns its input state. Changing focus never retargets the session.
export class SyntheticWindow {
  id = 1;
  viewport = { w: 640, h: 400, dpr: 1.5 };
  origin = { x: -1024, y: 80 };
  pointer = { ...this.origin };
  client = null;
  keys = new Set();
  buttons = new Set();

  position(at) {
    const { w, h, dpr } = this.viewport;
    if (!Number.isFinite(at?.x) || !Number.isFinite(at?.y)) return { code: "invalid_request" };
    if (at.x < 0 || at.y < 0 || at.x >= w || at.y >= h) return { code: "out_of_viewport" };
    // Host rounds a synthetic CSS viewport to whole pixels. A measured
    // client already has exact pixel bounds, without the final CSS padding.
    const width = this.client?.width ?? Math.round(w * dpr);
    const height = this.client?.height ?? Math.round(h * dpr);
    if (at.x >= width / dpr || at.y >= height / dpr) return { code: "out_of_viewport" };
    return {
      x: this.origin.x + Math.min(Math.round(at.x * dpr), width - 1),
      y: this.origin.y + Math.min(Math.round(at.y * dpr), height - 1),
    };
  }

  move(at, restore) {
    const point = this.position(at);
    if (point.code) return point;
    const previous = this.pointer;
    this.pointer = point;
    if (restore) this.pointer = previous;
    return { detail: `pointer=${point.x},${point.y}` };
  }

  apply({ op, at, text, restore }) {
    if (op === "move") return this.move(at, restore);
    const button = op === "hold_button";
    if (button ? !buttons.includes(text) : !keys.has(text)) return { code: "invalid_request" };
    const held = button ? this.buttons : this.keys;
    if (op === "key_up") return held.delete(text) ? {} : { code: "not_pressed" };
    if (held.has(text)) return { code: "already_pressed" };
    held.add(text);
    return {};
  }

  release({ keys, buttons } = {}) {
    const released = [];
    for (const [kind, held, selected] of [["key", this.keys, keys], ["button", this.buttons, buttons]]) {
      for (const name of selected ?? held) {
        if (held.delete(name)) released.push(`${kind}:${name}`);
      }
    }
    return released;
  }
}

export function adapter(target, write, { blurOnDrag = false, readOnly = false } = {}) {
  let ready = false;
  let stopped = false;
  let detached = false;
  let visible = true;
  let foreground = true;
  let epoch = 1;
  const scene = () => ({
    epoch, revision: epoch, foreground, visible, viewport: target.viewport,
    url: "https://synthetic.invalid/window/1", title: "Synthetic desktop",
  });
  // Only the local backend supplies observations. A missing window or a
  // different owner can retire the old scene, never take over this session.
  function observe(sample) {
    if (detached) return;
    if (sample === null) {
      // A destroyed owner is terminal, even if it was already hidden. Do
      // not re-advertise the dead client's previous viewport on the wire.
      detached = true;
      target.release();
      epoch++;
      write({ type: "event", kind: "scene", epoch, revision: epoch, visible: false, foreground: false });
      write({ type: "estop", reason: "owned window unavailable" });
      return;
    }
    const initializing = readOnly && !ready && !target.client;
    const valid = validSample(sample);
    const shown = valid && sample.visible;
    const focused = shown && sample.foreground;
    const resized = valid && (sample.width !== target.client?.width || sample.height !== target.client?.height);
    const moved = valid && (sample.x !== target.origin.x || sample.y !== target.origin.y);
    const scaled = valid && sample.dpi / 96 !== target.viewport.dpr;
    if (!resized && !moved && !scaled && shown === visible && focused === foreground) return;
    target.release();
    visible = shown;
    foreground = focused;
    if (resized || moved || scaled) {
      const { x, y, width, height, dpi } = sample;
      const dpr = dpi / 96;
      target.client = { width, height };
      target.viewport = { w: Math.ceil(width / dpr), h: Math.ceil(height / dpr), dpr };
      target.origin = { x, y };
      target.pointer = { x, y };
    }
    if (initializing) return;
    epoch++;
    write({ type: "event", kind: "scene", ...scene() });
  }
  function focus(active) {
    if (detached || !visible || active === foreground) return;
    if (!active) target.release();
    foreground = active;
    epoch++;
    write({ type: "event", kind: "scene", ...scene() });
  }

  // These operations are synchronous and single-step. There is no queued work
  // or timer that could re-press an input after release, focus loss or stop.
  function act(msg) {
    if (detached) return { code: "target_detached" };
    if (stopped) return { code: "estop" };
    if (!ready) return { code: "protocol" };
    if (!ops.includes(msg.op)) return { code: "unsupported_op" };
    if (msg.window != null && msg.window !== target.id) return { code: "wrong_window" };
    if (msg.epoch !== epoch) return { code: "epoch_mismatch" };
    if (msg.revision != null && msg.revision !== epoch) return { code: "revision_mismatch" };
    if (readOnly) return { code: "unsupported_op" };
    if (!foreground) return { code: "not_foreground" };
    if (msg.ttl_ms != null && (!Number.isSafeInteger(msg.ttl_ms) || msg.ttl_ms <= 0)) {
      return { code: "expired" };
    }
    if (msg.object_id != null || (msg.restore != null && typeof msg.restore !== "boolean")) {
      return { code: "invalid_request" };
    }
    const result = target.apply(msg);
    if (!result.code && blurOnDrag && msg.op === "move" && target.buttons.size) focus(false);
    return result;
  }

  function receive(msg) {
    if (msg?.type === "estop") {
      stopped = true;
      const released = target.release();
      write({ type: "log", level: "warn", msg: `estop: released ${released.length} inputs` });
      return;
    }
    if (!Number.isSafeInteger(msg?.id) || msg.id < 1) {
      write({ type: "log", level: "warn", msg: "invalid request id" });
      return;
    }
    const reply = data => write({ type: msg.type, id: msg.id, ...data });
    const fail = code => reply({ error: { code, message: code } });
    switch (msg.type) {
      case "hello":
        if (detached) return fail("target_detached");
        ready = msg.protocol === protocol;
        if (!ready) return fail("protocol");
        return reply({ clock_ns: now(), caps: {
          protocol, device: readOnly ? "owned-window-observer" : "synthetic-desktop", version: "1",
          // An empty list means legacy wildcard to Host. Advertise only scene.
          ops: readOnly ? ["scene"] : ops, formats: [], scales: [], events: ["scene"],
        } });
      case "scene": return detached ? fail("target_detached") : reply(scene());
      case "act": {
        const started_ns = now();
        const { code, detail } = act(msg);
        return reply({
          status: code ? "rejected" : "applied", code, detail: detail ?? code ?? msg.op,
          started_ns, finished_ns: code ? started_ns : now(),
        });
      }
      case "release":
        for (const items of [msg.keys, msg.buttons]) {
          if (items != null && (!Array.isArray(items) || items.some(s => typeof s !== "string"))) {
            return fail("invalid_request");
          }
        }
        return reply({ released: target.release(msg) });
      case "cancel": return reply({ cancelled: [] });
      case "bye":
        target.release();
        return reply({});
      case "capture": case "candidates": case "eval": return fail("unsupported_op");
      default:
        write({ type: "log", level: "warn", msg: "unknown request type" });
        return fail("unknown_type");
    }
  }
  return { receive, focus, observe };
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const readOnly = args[0] === "--owned-fixture";
  if (args.length > 1 || (args.length && !readOnly && args[0] !== "--blur-on-drag")) {
    throw new Error("usage: node desktop/adapter.mjs [--blur-on-drag]");
  }
  const target = new SyntheticWindow();
  const write = value => process.stdout.write(JSON.stringify(value) + "\n");
  const device = adapter(target, write, { readOnly, blurOnDrag: args[0] === "--blur-on-drag" });
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  try {
    for await (const line of input) {
      let message;
      try { message = JSON.parse(line); }
      catch {
        write({ type: "log", level: "warn", msg: "malformed JSON" });
        continue;
      }
      if (readOnly) {
        // The private pipe keeps the original request separate from the
        // fixture's observation. No request field can select an HWND.
        if (!Array.isArray(message) || message.length !== 2) {
          write({ type: "log", level: "warn", msg: "malformed fixture message" });
          continue;
        }
        const [sample, request] = message;
        if (!validSample(sample)) {
          device.observe(null);
          device.receive(request);
          break;
        }
        device.observe(sample);
        const { dpr } = target.viewport;
        const last = target.position({ x: (sample.width - 1) / dpr, y: (sample.height - 1) / dpr });
        if (last.code || last.x !== sample.lastX || last.y !== sample.lastY) {
          throw new Error("pixel mapping mismatch");
        }
        message = request;
      }
      device.receive(message);
      if (message?.type === "bye") break;
    }
  } finally {
    target.release();
  }
}
