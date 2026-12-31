import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { adapter, SyntheticWindow } from "./adapter.mjs";

const protocol = "hyperreactor-adapter/1";

function session(options) {
  const target = new SyntheticWindow();
  const messages = [];
  const { receive, focus, observe } = adapter(target, msg => messages.push(msg), options);
  let id = 0;
  function send(type, fields = {}) {
    const start = messages.length;
    receive({ type, id: ++id, ...fields });
    const replies = messages.slice(start).filter(m => m.id === id);
    assert.equal(replies.length, 1);
    assert.equal(replies[0].type, type);
    return replies[0];
  }
  function act(op, fields) {
    const reply = send("act", { epoch: 1, revision: 1, op, ...fields });
    assert.ok(reply.started_ns <= reply.finished_ns);
    if (reply.status === "rejected") assert.equal(reply.started_ns, reply.finished_ns);
    return reply;
  }
  const hello = send("hello", { protocol });
  return { target, messages, receive, focus, observe, send, act, hello };
}

test("only this window, epoch and viewport can receive a move", () => {
  const { target, send, act, hello } = session();
  assert.deepEqual(send("hello", { protocol }).caps, hello.caps);
  assert.equal(hello.caps.ops.includes("click"), false);
  assert.equal(send("scene").viewport.dpr, 1.5);
  const at = { x: 2 / 3, y: 4 };
  assert.equal(act("move", { window: 1, at }).status, "applied");
  assert.deepEqual(target.pointer, { x: -1023, y: 86 });
  assert.equal(act("move", { at: { x: 639.99, y: 399.9 }, restore: true }).detail, "pointer=-65,679");
  for (const [fields, code] of [
    [{ window: 2 }, "wrong_window"], [{ epoch: 2 }, "epoch_mismatch"],
    [{ revision: 2 }, "revision_mismatch"], [{ ttl_ms: 0 }, "expired"],
    [{ object_id: 3 }, "invalid_request"], [{ at: null }, "invalid_request"],
    [{ at: { x: -1, y: 10 } }, "out_of_viewport"], [{ at: { x: 640, y: 0 } }, "out_of_viewport"],
  ]) {
    const reply = act("move", { at: { x: 0, y: 0 }, ...fields });
    assert.equal(reply.status, "rejected");
    assert.equal(reply.code, code);
  }
  assert.equal(act("click", { at }).code, "unsupported_op");
  assert.deepEqual(target.pointer, { x: -1023, y: 86 });
});

test("fractional viewport products keep whole pixels and reject the first outside pixel", () => {
  for (const [w, h, dpr, width, height] of [
    [641, 401, 0.75, 481, 301],
    [641, 401, 1.5, 962, 602],
    [643, 403, 0.75, 482, 302],
  ]) {
    const { target, act } = session();
    target.viewport = { w, h, dpr };
    const at = { x: (width - 1) / dpr, y: (height - 1) / dpr };
    const last = { x: target.origin.x + width - 1, y: target.origin.y + height - 1 };
    const reply = act("move", { at });
    assert.equal(reply.status, "applied");
    assert.equal(reply.detail, `pointer=${last.x},${last.y}`);
    assert.deepEqual(target.pointer, last);
    for (const [x, y] of [[-1 / dpr, 0], [0, -1 / dpr], [width / dpr, 0], [0, height / dpr], [w, 0], [0, h]]) {
      const outside = act("move", { at: { x, y } });
      assert.equal(outside.status, "rejected");
      assert.equal(outside.code, "out_of_viewport");
      assert.deepEqual(target.pointer, last);
    }
  }
});

test("canonical Host key names preserve pointer position and release by exact name", () => {
  const { target, send, act } = session();
  assert.equal(act("move", { at: { x: 959 / 1.5, y: 599 / 1.5 } }).status, "applied");
  for (const text of [
    "CapsLock", "PageUp", "PageDown", "End", "Home", "Insert", "Delete",
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
  ]) {
    assert.equal(act("hold_key", { text }).status, "applied", text);
    assert.equal(act("key_down", { text }).code, "already_pressed", text);
    assert.equal(act("key_up", { text }).status, "applied", text);
  }
  assert.equal(act("key_down", { text: "Delete" }).status, "applied");
  for (const text of ["delete", " Delete ", "a", "f12", "F0", "F13", "Ctrl+A", "code:46"]) {
    assert.equal(act("hold_key", { text }).code, "invalid_request", text);
    assert.equal(act("key_up", { text }).code, "invalid_request", text);
  }
  assert.deepEqual(send("release", { keys: ["delete"] }).released, []);
  assert.deepEqual(send("release", { keys: ["Delete"] }).released, ["key:Delete"]);
  assert.equal(act("key_up", { text: "Delete" }).code, "not_pressed");
  assert.deepEqual(target.pointer, { x: -65, y: 679 });
});

test("selective releases report only actual transitions, malformed requests change nothing", () => {
  const { send, act } = session();
  assert.equal(act("hold_key", { text: "Shift" }).status, "applied");
  assert.equal(act("key_down", { text: "A" }).status, "applied");
  assert.equal(act("hold_button", { text: "left" }).status, "applied");
  assert.equal(act("hold_key", { text: "Shift" }).code, "already_pressed");
  assert.equal(act("hold_key", { text: "code:255" }).code, "invalid_request");
  assert.equal(act("key_up", { text: "A" }).status, "applied");
  assert.equal(act("key_up", { text: "A" }).code, "not_pressed");
  assert.equal(send("release", { keys: null, buttons: "left" }).error.code, "invalid_request");
  assert.deepEqual(send("release", { keys: [], buttons: ["left", "left"] }).released, ["button:left"]);
  assert.deepEqual(send("release").released, ["key:Shift"]);
  assert.deepEqual(send("release").released, []);
});

const measured = {
  id: 1, x: -1024, y: 80, width: 960, height: 600, dpi: 144, visible: true, foreground: true,
};

test("injected DPI and negative origins map the last physical pixel without admitting padding", () => {
  for (const dpi of [24, 72, 96, 120, 144, 168, 192]) {
    const { target, send, observe, act } = session();
    const sample = { ...measured, x: -1600, y: -900, width: 961, height: 601, dpi };
    observe(sample);
    observe(sample);
    const { epoch, revision, viewport } = send("scene");
    assert.equal(epoch, 2);
    const dpr = dpi / 96;
    assert.deepEqual(viewport, { w: Math.ceil(961 / dpr), h: Math.ceil(601 / dpr), dpr });
    const move = (x, y) => act("move", { epoch, revision, at: { x, y } });
    assert.equal(move(960 / dpr, 600 / dpr).status, "applied");
    assert.equal(move(961 / dpr, 0).code, "out_of_viewport");
    assert.equal(move(0, 601 / dpr).code, "out_of_viewport");
    assert.deepEqual(target.pointer, { x: -640, y: -300 });
  }
});

test("a one-pixel resize invalidates old moves even when the CSS viewport stays the same", () => {
  const { observe, send, act } = session();
  observe(measured);
  const old = send("scene");
  const move = ({ epoch, revision }, x) => act("move", { epoch, revision, at: { x: x / 1.5, y: 0 } });
  assert.equal(move(old, 959).status, "applied");
  observe({ ...measured, width: 959 });
  const next = send("scene");
  assert.deepEqual(next.viewport, old.viewport);
  assert.equal(next.epoch, old.epoch + 1);
  assert.equal(move(old, 959).code, "epoch_mismatch");
  assert.equal(move(next, 959).code, "out_of_viewport");
  assert.equal(move(next, 958).detail, "pointer=-66,80");
});

test("injected window switch, geometry change or invalid observation retires held inputs", () => {
  for (const change of [{ id: 2 }, { x: -900 }, { dpi: 120 }, { dpi: 0 }, { visible: false }]) {
    const { target, send, observe, act, messages } = session();
    observe(measured);
    const hold = (epoch, text, op = "hold_key") => act(op, { epoch, revision: epoch, text });
    assert.equal(hold(2, "Shift").status, "applied");
    assert.equal(hold(2, "left", "hold_button").status, "applied");
    observe({ ...measured, ...change });
    assert.equal(target.keys.size + target.buttons.size, 0);
    assert.equal(hold(2, "A").code, "epoch_mismatch");
    assert.equal(send("scene").epoch, 3);
    if (change.id || change.dpi === 0 || change.visible === false) {
      assert.equal(send("scene").foreground, false);
      assert.equal(hold(3, "A").code, "not_foreground");
    }
    observe(measured);
    assert.deepEqual(messages.filter(m => m.type === "event").map(m => m.epoch), [2, 3, 4]);
    assert.equal(hold(4, "B").status, "applied");
    assert.deepEqual(send("release").released, ["key:B"]);
  }
});

test("wire fields cannot override the observation or unlock an observer", () => {
  const { observe, send, act, hello } = session({ readOnly: true });
  assert.deepEqual(hello.caps.ops, ["scene"]);
  observe({ ...measured, visible: false, foreground: false });
  const forged = { foreground: true, visible: true, sample: { id: 1, foreground: true } };
  assert.equal(send("scene", forged).foreground, false);
  assert.equal(act("hold_key", { ...forged, text: "A", epoch: 2, revision: 2 }).code, "unsupported_op");
  assert.deepEqual(send("release").released, []);
});

test("destroyed owner retires even a hidden viewport and cannot be rebound", () => {
  for (const hidden of [false, true]) {
    const { target, messages, send, act, observe } = session();
    if (hidden) {
      observe({ ...measured, foreground: false, visible: false });
    } else {
      assert.equal(act("hold_key", { text: "Shift" }).status, "applied");
      assert.equal(act("hold_button", { text: "left" }).status, "applied");
    }
    const epoch = send("scene").epoch + 1;
    const start = messages.length;
    observe(null);
    observe(null);
    observe(measured);
    assert.deepEqual(messages.slice(start).map(m => m.type), ["event", "estop"]);
    assert.equal(messages[start].epoch, epoch);
    assert.equal(messages[start].viewport, undefined);
    assert.equal(target.keys.size + target.buttons.size, 0);
    assert.equal(send("hello", { protocol }).error.code, "target_detached");
    assert.equal(send("scene").error.code, "target_detached");
    assert.equal(act("hold_key", { text: "A", epoch, revision: epoch }).code, "target_detached");
    assert.deepEqual(send("release").released, []);
  }
});

test("losing focus during a held move releases the owner before any fresh scene", () => {
  const { messages, send, focus, act, target } = session({ blurOnDrag: true });
  act("hold_key", { text: "Shift" });
  act("hold_button", { text: "left" });
  assert.equal(act("move", { at: { x: 12, y: 16 } }).status, "applied");
  assert.equal(target.keys.size + target.buttons.size, 0);
  assert.deepEqual(send("release").released, []);
  assert.equal(act("hold_key", { epoch: 2, revision: 2, text: "A" }).code, "not_foreground");
  focus(true);
  const events = messages.filter(m => m.type === "event");
  assert.deepEqual(events.map(e => [e.kind, e.epoch, e.foreground]), [["scene", 2, false], ["scene", 3, true]]);
  assert.equal(act("hold_key", { text: "A" }).code, "epoch_mismatch");
  assert.equal(act("hold_key", { epoch: 3, revision: 3, text: "B" }).status, "applied");
  assert.deepEqual(send("release").released, ["key:B"]);
});

test("estop is one-way, releases held inputs, stays latched across hello and focus changes", () => {
  const { messages, receive, send, act, focus, target } = session();
  act("hold_key", { text: "Control" });
  act("hold_button", { text: "right" });
  const before = messages.length;
  receive({ type: "estop", reason: "stop" });
  assert.deepEqual(messages.slice(before).map(m => m.type), ["log"]);
  assert.equal(target.keys.size + target.buttons.size, 0);
  focus(false);
  focus(true);
  send("hello", { protocol });
  assert.equal(act("hold_key", { epoch: 3, revision: 3, text: "A" }).code, "estop");
  assert.deepEqual(send("release").released, []);
  assert.equal(send("scene").foreground, true);
});

test("unknown request types keep the warning and return a correlated error", () => {
  const { send, messages } = session();
  const before = messages.length;
  const reply = send("future_request", { payload: "ignored" });
  assert.deepEqual(reply.error, { code: "unknown_type", message: "unknown_type" });
  assert.deepEqual(messages.slice(before).map(message => message.type), ["log", "future_request"]);
});

test("stdio fences input by handshake, emits blur before the reply, and stops at bye", () => {
  const hold = { type: "act", op: "hold_button", epoch: 1, text: "left" };
  const input = [
    { ...hold, id: 1 },
    { type: "hello", id: 2, protocol },
    { ...hold, id: 3 },
    { type: "act", id: 4, op: "move", epoch: 1, at: { x: 2, y: 3 } },
    { type: "release", id: 5 },
    { type: "bye", id: 6 },
    { type: "scene", id: 7 },
  ].map(m => JSON.stringify(m)).join("\n") + "\n";
  const script = fileURLToPath(new URL("adapter.mjs", import.meta.url));
  const child = spawnSync(process.execPath, [script, "--blur-on-drag"], {
    input, encoding: "utf8", timeout: 10000, windowsHide: true,
  });
  assert.equal(child.status, 0, child.stderr);
  const replies = child.stdout.trim().split("\n").map(line => JSON.parse(line));
  assert.deepEqual(replies.map(m => m.id), [1, 2, 3, undefined, 4, 5, 6]);
  assert.equal(replies[0].code, "protocol");
  assert.equal(replies[2].status, "applied");
  assert.equal(replies[3].foreground, false);
  assert.equal(replies[4].status, "applied");
  assert.deepEqual(replies[5].released, []);
});

test("owned-fixture rejects malformed envelopes without crashing before valid requests or detach", () => {
  const sample = { ...measured, lastX: -65, lastY: 679 };
  const input = [
    null,
    {},
    "not-a-tuple",
    [sample],
    [sample, { type: "hello", id: 1, protocol }],
    [null, { type: "scene", id: 2 }],
  ].map(m => JSON.stringify(m)).join("\n") + "\n";
  const script = fileURLToPath(new URL("adapter.mjs", import.meta.url));
  const child = spawnSync(process.execPath, [script, "--owned-fixture"], {
    input, encoding: "utf8", timeout: 10000, windowsHide: true,
  });
  assert.equal(child.status, 0, child.stderr);
  const replies = child.stdout.trim().split("\n").map(line => JSON.parse(line));
  const warnings = replies.filter(m => m.type === "log" && m.msg === "malformed fixture message");
  assert.equal(warnings.length, 4);
  const hello = replies.find(m => m.id === 1);
  assert.deepEqual(hello.caps.ops, ["scene"]);
  assert.equal(replies.some(m => m.type === "estop"), true);
  assert.equal(replies.find(m => m.id === 2).error.code, "target_detached");
});
