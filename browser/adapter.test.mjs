// End-to-end tests of browser/adapter.mjs against a local fixture page in
// headless Chrome. Set HRT_TEST_CHANNEL=msedge to run the same page and cases
// against Microsoft Edge instead. Pages are local files or loopback fixtures.
// Every adapter process this file starts is stopped again.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

const ADAPTER = fileURLToPath(new URL("./adapter.mjs", import.meta.url));
// Some Linux installations restrict file: navigation. Serve just the three
// fixed test documents on an ephemeral loopback port in this test mode.
async function serveFixtures() {
  const pages = new Map();
  for (const name of ["adapter-fixture.html", "safety-reload.html", "safety-mutator.html"]) {
    pages.set(`/${name}`, readFileSync(new URL(name, import.meta.url)));
  }
  const server = createServer((req, res) => {
    const page = pages.get(req.url);
    if (req.method !== "GET" || !page) return res.writeHead(404).end();
    res.writeHead(200, { "Content-Type": "text/html; charset=utf-8", "Cache-Control": "no-store" });
    res.end(page);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server;
}

const server = process.env.HRT_TEST_SYSTEM_CHROMIUM === "1" ? await serveFixtures() : null;
const base = server ? `http://127.0.0.1:${server.address().port}/` : import.meta.url;
const FIXTURE = new URL("./adapter-fixture.html", base).href;
const RELOAD_FIXTURE = new URL("./safety-reload.html", base).href;
const MUTATOR_FIXTURE = new URL("./safety-mutator.html", base).href;
const PROTOCOL = "hyperreactor-adapter/1";
const PATIENCE_MS = 30_000;
// Chrome is the default engine; HRT_TEST_CHANNEL=msedge runs the same cases
// against Microsoft Edge.
const CHANNEL = process.env.HRT_TEST_CHANNEL || "";
const BROWSER_IMAGE = CHANNEL.startsWith("msedge") ? "msedge.exe" : "chrome.exe";
// The opt-in Linux system-Chromium mode owns the channel; otherwise the
// optional HRT_TEST_CHANNEL selects Edge. Chrome is the default.
const EXPECTED_CHANNEL = server ? "system-chromium" : CHANNEL || "chrome";
const OPS = [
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
];

function withTimeout(promise, label, ms = PATIENCE_MS) {
  let timer;
  const guard = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label} timed out after ${ms} ms`)), ms);
  });
  return Promise.race([promise, guard]).finally(() => clearTimeout(timer));
}

// Browser processes the operating system lists, or null when that cannot be
// determined. Used only to wait for the browsers this file started.
function browserPids() {
  if (process.platform !== "win32") return Promise.resolve(null);
  return new Promise((resolve) => {
    execFile(
      "tasklist",
      ["/FI", `IMAGENAME eq ${BROWSER_IMAGE}`, "/FO", "CSV", "/NH"],
      { windowsHide: true },
      (error, stdout) => {
        if (error) return resolve(null);
        const pids = new Set();
        for (const line of stdout.split(/\r?\n/)) {
          const match = /^"[^"]*","(\d+)"/.exec(line.trim());
          if (match) pids.add(Number(match[1]));
        }
        resolve(pids);
      },
    );
  });
}

const BROWSER_BEFORE = await browserPids();

// The operating system can take a while to let go of killed processes. The
// test is over only when the browsers it started are no longer listed.
async function waitForBrowserToLeave() {
  if (!BROWSER_BEFORE) return;
  const deadline = Date.now() + 60_000;
  for (;;) {
    const now = await browserPids();
    if (!now || Date.now() >= deadline) return;
    if ([...now].every((pid) => BROWSER_BEFORE.has(pid))) return;
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
}

// Timestamps are monotonic clock readings, never wall clock.
function checkReceipt(msg) {
  if (msg.error) return;
  if (msg.type !== "act" && msg.type !== "capture") return;
  assert.ok(
    Number.isInteger(msg.started_ns) && Number.isInteger(msg.finished_ns),
    `timestamps must be integers: ${JSON.stringify(msg)}`,
  );
  assert.ok(msg.started_ns > 0, `timestamps must be clock readings: ${JSON.stringify(msg)}`);
  assert.ok(msg.finished_ns >= msg.started_ns, `finished before started: ${JSON.stringify(msg)}`);
}

const applied = (reply) => {
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.equal(reply.status, "applied", JSON.stringify(reply));
  return reply;
};

function adapterArgs(url, extra = []) {
  return [
    ADAPTER,
    "--url",
    url,
    "--headless",
    ...(server ? ["--channel", "system-chromium"] : CHANNEL ? ["--channel", CHANNEL] : []),
    ...extra,
  ];
}

class Adapter {
  static async start(extra = [], url = FIXTURE) {
    const child = spawn(process.execPath, adapterArgs(url, extra), {
      stdio: ["pipe", "pipe", "pipe"],
    });
    const adapter = new Adapter(child);
    try {
      await adapter.hello();
      return adapter;
    } catch (error) {
      // Never leave a half-started adapter behind.
      child.kill();
      throw error;
    }
  }

  constructor(child) {
    this.child = child;
    this.nextId = 1;
    this.pending = new Map();
    this.messages = [];
    this.stderr = "";
    // The close event follows the last stdout/stderr bytes, including a
    // startup estop or the final reply to bye.
    this.exited = new Promise((resolve) => {
      child.once("close", (code, signal) => {
        const reason = this.messages.find((msg) => msg.type === "estop")?.reason ?? this.stderr.trim();
        this.exitError = new Error(`adapter exited (${signal ?? code}) ${reason}`.trim());
        for (const pending of this.pending.values()) pending.reject(this.exitError);
        this.pending.clear();
        resolve({ code, signal });
      });
    });
    child.stderr.on("data", (chunk) => {
      this.stderr += chunk;
    });
    child.stdin.on("error", () => {});
    createInterface({ input: child.stdout }).on("line", (line) => {
      let msg;
      try {
        msg = JSON.parse(line);
      } catch (error) {
        this.messages.push({ type: "unparsed", line });
        return;
      }
      if (msg.id === undefined || msg.id === null) {
        this.messages.push(msg);
        return;
      }
      const pending = this.pending.get(msg.id);
      if (pending) {
        this.pending.delete(msg.id);
        pending.resolve(msg);
      } else {
        this.messages.push(msg);
      }
    });
  }

  write(line) {
    this.child.stdin.write(line + "\n");
  }

  open(type, fields = {}) {
    const slot = this.reserve();
    this.write(JSON.stringify({ id: slot.id, type, ...fields }));
    return slot;
  }

  // Reserves an id and its reply before the line is written, for lines that
  // must go out together.
  reserve() {
    const id = this.nextId++;
    const reply = withTimeout(
      new Promise((resolve, reject) => {
        if (this.exitError) reject(this.exitError);
        else this.pending.set(id, { resolve, reject });
      }),
      `request ${id}`,
    ).then((msg) => {
      checkReceipt(msg);
      return msg;
    });
    return { id, reply };
  }

  request(type, fields = {}) {
    return this.open(type, fields).reply;
  }

  hello() {
    return this.request("hello", { protocol: PROTOCOL, clock_ns: Number(process.hrtime.bigint()) });
  }

  scene() {
    return this.request("scene");
  }

  async epoch() {
    return (await this.scene()).epoch;
  }

  async actAt(fields) {
    return this.request("act", { ttl_ms: 10_000, ...fields, epoch: await this.epoch() });
  }

  async evalValue(expr, args = ["textContent"]) {
    const reply = await this.request("eval", { expr, args });
    assert.equal(reply.error, undefined, `eval ${expr}: ${JSON.stringify(reply.error)}`);
    return reply.value;
  }

  async text(selector) {
    const [match] = await this.evalValue(selector);
    assert.ok(match, `${selector} not found`);
    return match.textContent;
  }

  async json(selector) {
    return JSON.parse(await this.text(selector));
  }

  async object(label) {
    // A listing immediately after a DOM change may race the coalesced
    // mutation signal and come back scene_changed; that is a safe retry.
    let reply;
    for (let attempt = 0; attempt < 8; attempt += 1) {
      reply = await this.request("candidates", { roi: null });
      if (reply.error?.code !== "scene_changed") break;
      await new Promise((resolve) => setTimeout(resolve, 60));
    }
    assert.equal(reply.error, undefined, JSON.stringify(reply.error));
    const item = reply.items.find((candidate) => candidate.label === label);
    assert.ok(item, `no candidate labelled ${label}`);
    return item;
  }

  async center(selector) {
    const [match] = await this.evalValue(selector, ["rect"]);
    assert.ok(match, `${selector} not found`);
    return { x: match.rect.x + match.rect.w / 2, y: match.rect.y + match.rect.h / 2 };
  }

  // A point inside an element, below its text: a drag that starts there
  // presses the element itself and never a text node.
  async belowText(selector) {
    const [match] = await this.evalValue(selector, ["rect"]);
    assert.ok(match, `${selector} not found`);
    return { x: match.rect.x + match.rect.w / 2, y: match.rect.y + match.rect.h - 10 };
  }

  waitFor(predicate, label) {
    return withTimeout(
      (async () => {
        for (;;) {
          const found = this.messages.find(predicate);
          if (found) return found;
          if (this.exitError) throw this.exitError;
          await new Promise((resolve) => setTimeout(resolve, 10));
        }
      })(),
      label,
    );
  }

  until(check, label) {
    return withTimeout(
      (async () => {
        for (;;) {
          if (await check()) return;
          await new Promise((resolve) => setTimeout(resolve, 10));
        }
      })(),
      label,
    );
  }

  // Sends `bye`, waits for the process to leave, kills it if it does not.
  async stop() {
    if (this.child.exitCode !== null || this.child.signalCode !== null) return;
    this.request("bye").catch(() => {});
    const result = await withTimeout(this.exited, "adapter exit", 15_000).catch(() => null);
    if (!result) {
      this.child.kill();
      await withTimeout(this.exited, "adapter kill", 5_000).catch(() => null);
    }
  }
}

let adapter;

before(async () => {
  adapter = await Adapter.start();
});

after(async (t) => {
  try {
    await adapter?.stop();
  } finally {
    server?.close();
  }
  const started = Date.now();
  await waitForBrowserToLeave();
  t.diagnostic(
    `waited ${Date.now() - started} ms for the browsers started by the tests to leave the process list`,
  );
});

test("hello reports capabilities and the adapter clock", async () => {
  const reply = await adapter.hello();
  assert.equal(reply.type, "hello");
  assert.equal(reply.caps.device, "browser");
  assert.ok(reply.caps.engine, "hello reports the engine it launched");
  assert.equal(reply.caps.engine.channel, EXPECTED_CHANNEL);
  assert.match(reply.caps.engine.product, /^[A-Za-z]+\/\d/);
  assert.match(reply.caps.engine.version, /^\d+\./);
  if (EXPECTED_CHANNEL === "msedge") assert.match(reply.caps.engine.product, /^Edg\//);
  if (EXPECTED_CHANNEL === "chrome") assert.match(reply.caps.engine.product, /^Chrome\//);
  assert.deepEqual([...reply.caps.ops].sort(), [...OPS].sort());
  assert.deepEqual(reply.caps.formats, ["jpeg", "png"]);
  assert.deepEqual(reply.caps.scales, ["css", "device"]);
  assert.ok(Number.isInteger(reply.clock_ns) && reply.clock_ns > 0);
  const again = await adapter.hello();
  assert.ok(again.clock_ns >= reply.clock_ns, "the adapter clock must not go backwards");
});

test("scene describes the page", async () => {
  const scene = await adapter.scene();
  assert.equal(scene.url, FIXTURE);
  assert.equal(scene.title, "HyperReactor adapter fixture");
  assert.equal(scene.foreground, true);
  assert.equal(scene.visible, true);
  assert.deepEqual(scene.viewport, { w: 1280, h: 720, dpr: 1 });
  assert.ok(scene.epoch >= 1);
  assert.ok(scene.revision >= scene.epoch);
});

test("capture returns base64 frames with monotonic timestamps", async () => {
  const first = await adapter.request("capture", {
    roi: null,
    scale: "css",
    format: "jpeg",
    quality: 80,
    caret: "initial",
  });
  assert.equal(first.error, undefined, JSON.stringify(first.error));
  assert.equal(first.frame.format, "jpeg");
  assert.deepEqual([first.frame.w, first.frame.h], [1280, 720]);
  const bytes = Buffer.from(first.frame.bytes, "base64");
  assert.equal(bytes.subarray(0, 3).toString("hex"), "ffd8ff");
  assert.ok(bytes.length > 1000);

  const roi = await adapter.request("capture", {
    roi: { x: 10, y: 20, width: 300, height: 200 },
    scale: "css",
    format: "jpeg",
    quality: 90,
    caret: "initial",
  });
  assert.deepEqual([roi.frame.w, roi.frame.h], [300, 200]);
  assert.ok(roi.started_ns >= first.finished_ns, "captures are ordered in time");

  const png = await adapter.request("capture", {
    roi: null,
    scale: "css",
    format: "png",
    quality: 90,
    caret: "hide",
  });
  assert.equal(png.frame.format, "png");
  assert.equal(Buffer.from(png.frame.bytes, "base64").subarray(0, 4).toString("hex"), "89504e47");

  const outside = await adapter.request("capture", {
    roi: { x: 1200, y: 0, width: 300, height: 200 },
    scale: "css",
    format: "jpeg",
    quality: 90,
    caret: "initial",
  });
  assert.equal(outside.error.code, "roi_outside_viewport");

  // Device scale multiplies the clip by the device pixel ratio.
  const hidpi = await Adapter.start(["--device-scale-factor", "2"]);
  try {
    const clip = { x: 0, y: 0, width: 300, height: 200 };
    const device = await hidpi.request("capture", {
      roi: clip,
      scale: "device",
      format: "jpeg",
      quality: 90,
      caret: "initial",
    });
    assert.deepEqual([device.frame.w, device.frame.h], [600, 400]);
    const css = await hidpi.request("capture", {
      roi: clip,
      scale: "css",
      format: "jpeg",
      quality: 90,
      caret: "initial",
    });
    assert.deepEqual([css.frame.w, css.frame.h], [300, 200]);
    assert.equal((await hidpi.scene()).viewport.dpr, 2);
  } finally {
    await hidpi.stop();
  }
});

test("candidates list the controls with stable object ids", async () => {
  const first = await adapter.request("candidates", { roi: null });
  assert.equal(first.error, undefined, JSON.stringify(first.error));
  // The reply states the exact scene, capture instant, viewport and rectangle
  // it was listed in; the host refuses a listing without this metadata.
  assert.ok(Number.isInteger(first.epoch) && first.epoch >= 1);
  assert.ok(Number.isInteger(first.revision) && first.revision >= 1);
  assert.ok(Number.isInteger(first.captured_ns) && first.captured_ns > 0);
  assert.deepEqual(first.viewport, { w: 1280, h: 720, dpr: 1 });
  assert.deepEqual(first.roi, { x: 0, y: 0, width: 1280, height: 720 });
  const labels = first.items.map((item) => item.label);
  for (const label of ["Click", "Double", "Type here", "Toggle", "Title", "Hover", "Virtual", "Keys", "Drag source"]) {
    assert.ok(labels.includes(label), `missing candidate ${label}`);
  }
  const click = first.items.find((item) => item.label === "Click");
  assert.equal(click.kind, "button");
  assert.equal(click.selected, false);
  const field = first.items.find((item) => item.label === "Type here");
  assert.equal(field.kind, "field");
  for (const item of first.items) {
    assert.ok(Number.isInteger(item.object_id) && item.object_id > 0);
    assert.ok(item.w >= 8 && item.h >= 8);
    assert.equal(item.generation, first.items[0].generation);
    assert.ok(item.x >= 0 && item.y >= 0 && item.x + item.w <= 1280 && item.y + item.h <= 720);
  }

  const second = await adapter.request("candidates", { roi: null });
  assert.deepEqual(
    second.items.map((item) => item.object_id),
    first.items.map((item) => item.object_id),
  );

  // A pressed toggle is reported as selected.
  const toggle = first.items.find((item) => item.label === "Toggle");
  assert.equal(toggle.selected, false);
  applied(await adapter.actAt({ op: "click", object_id: toggle.object_id }));
  await new Promise((resolve) => setTimeout(resolve, 80));
  const third = await adapter.request("candidates", { roi: null });
  const pressed = third.items.find((item) => item.label === "Toggle");
  assert.equal(pressed.selected, true);
  assert.equal(pressed.object_id, toggle.object_id);
  applied(await adapter.actAt({ op: "click", object_id: toggle.object_id }));
  await new Promise((resolve) => setTimeout(resolve, 80));

  // An roi limits the list to controls whose centre is inside it.
  const roi = { x: 0, y: 0, width: 250, height: 200 };
  const scoped = await adapter.request("candidates", { roi });
  assert.ok(scoped.items.length > 0 && scoped.items.length < first.items.length);
  assert.deepEqual(scoped.roi, roi);
  assert.ok(scoped.revision >= first.revision, "the revision never rewinds");
  for (const item of scoped.items) {
    const cx = item.x + item.w / 2;
    const cy = item.y + item.h / 2;
    assert.ok(cx >= roi.x && cx < roi.x + roi.width && cy >= roi.y && cy < roi.y + roi.height);
    // The whole box lies in the listed ROI, not only its centre.
    assert.ok(item.x >= roi.x && item.y >= roi.y);
    assert.ok(item.x + item.w <= roi.x + roi.width && item.y + item.h <= roi.y + roi.height);
  }
});

test("a DOM mutation advances the revision and emits a revision-only event", async () => {
  const before = await adapter.scene();
  const toggle = await adapter.object("Toggle");
  // virtual_click mutates the toggle without adding a pointer move to the
  // shared fixture's pointer-out log (kept below MAX_TEXT for other tests).
  applied(await adapter.actAt({ op: "virtual_click", object_id: toggle.object_id }));
  const event = await adapter.waitFor(
    (msg) =>
      msg.type === "event" &&
      msg.kind === "mutation" &&
      msg.epoch === before.epoch &&
      msg.revision > before.revision,
    "mutation event after a DOM change",
  );
  assert.ok(Number.isInteger(event.revision));
  const after = await adapter.scene();
  assert.equal(after.epoch, before.epoch, "a DOM change does not start a new generation");
  assert.ok(after.revision > before.revision);
  const listed = await adapter.request("candidates", { roi: null });
  assert.equal(listed.epoch, before.epoch);
  assert.ok(listed.revision >= event.revision);
});

test("act click presses the control", async () => {
  const item = await adapter.object("Click");
  const before = Number(await adapter.text("#click-out"));
  applied(await adapter.actAt({ op: "click", object_id: item.object_id }));
  assert.equal(Number(await adapter.text("#click-out")), before + 1);
  applied(await adapter.actAt({ op: "click", object_id: item.object_id, count: 3, hold_ms: 5 }));
  assert.equal(Number(await adapter.text("#click-out")), before + 4);
});

test("act dblclick delivers a double click", async () => {
  const item = await adapter.object("Double");
  const before = Number(await adapter.text("#dblclick-out"));
  applied(await adapter.actAt({ op: "dblclick", object_id: item.object_id }));
  assert.equal(Number(await adapter.text("#dblclick-out")), before + 1);
});

test("act fill replaces the value of a field", async () => {
  const item = await adapter.object("Type here");
  applied(await adapter.actAt({ op: "fill", object_id: item.object_id, text: "hello fixture" }));
  assert.equal(await adapter.text("#field-out"), "hello fixture");
  const [field] = await adapter.evalValue("#field", ["value"]);
  assert.equal(field.value, "hello fixture");
  const notFillable = await adapter.actAt({ op: "fill", object_id: (await adapter.object("Click")).object_id, text: "x" });
  assert.equal(notFillable.status, "rejected");
  assert.equal(notFillable.code, "not_fillable");
});

test("coordinate fill targets the text control at the point without an object id", async () => {
  // Fixed fixture coordinates, not the origin: the text input and textarea
  // sit at known viewport CSS points (815, 240) and (815, 305).
  const pointerBefore = await adapter.json("#pointer-out");
  const fieldReply = applied(
    await adapter.actAt({ op: "fill", at: { x: 815, y: 240 }, text: "typed at a point" }),
  );
  assert.equal(fieldReply.code, undefined);
  assert.equal((await adapter.evalValue("#fill-at-field", ["value"]))[0].value, "typed at a point");
  applied(await adapter.actAt({ op: "fill", at: { x: 815, y: 305 }, text: "area at a point" }));
  assert.equal((await adapter.evalValue("#fill-at-area", ["value"]))[0].value, "area at a point");
  // Filling by coordinate does not move the pointer.
  const pointerAfter = await adapter.json("#pointer-out");
  assert.equal(pointerAfter.moves, pointerBefore.moves);
  assert.deepEqual([pointerAfter.x, pointerAfter.y], [pointerBefore.x, pointerBefore.y]);
  // The object form keeps its existing behavior alongside the coordinate form.
  const item = await adapter.object("Type here");
  applied(await adapter.actAt({ op: "fill", object_id: item.object_id, text: "object form" }));
  assert.equal((await adapter.evalValue("#field", ["value"]))[0].value, "object form");
});

test("coordinate fill refuses non-fillable, blocked, hidden, covered and out-of-viewport points", async () => {
  const values = async () =>
    Promise.all([
      adapter.evalValue("#fill-at-covered", ["value"]),
      adapter.evalValue("#fill-at-link-input", ["value"]),
      adapter.evalValue("#fill-at-faded", ["value"]),
      adapter.evalValue("#fill-at-disabled", ["value"]),
      adapter.evalValue("#fill-at-field", ["value"]),
    ]).then((rows) => rows.map(([row]) => row.value));
  const before = await values();
  const pointerBefore = await adapter.json("#pointer-out");
  const keysBefore = (await adapter.json("#keys-out")).length;
  const inputsBefore = adapter.messages.filter((msg) => msg.kind === "user_input").length;
  const cases = [
    [{ x: 940, y: 420 }, "not_fillable"], // a button, not a text control
    [{ x: 815, y: 370 }, "blocked_target"], // disabled input
    [{ x: 815, y: 490 }, "blocked_target"], // input inside a link
    [{ x: 815, y: 550 }, "target_hidden"], // opacity: 0 input
    [{ x: 815, y: 430 }, "occluded"], // input under the cover
    [{ x: 1280, y: 40 }, "out_of_viewport"],
  ];
  for (const [at, code] of cases) {
    const reply = await adapter.actAt({ op: "fill", at, text: "must not appear" });
    assert.equal(reply.status, "rejected", `${JSON.stringify(at)} should be rejected`);
    assert.equal(reply.code, code, `${JSON.stringify(at)}: ${reply.detail}`);
  }
  const malformed = [
    { op: "fill", at: { x: "815", y: 240 }, text: "x" },
    { op: "fill", at: { x: 815 }, text: "x" },
    { op: "fill", at: { x: 815, y: 240 }, text: 5 },
  ];
  for (const fields of malformed) {
    const reply = await adapter.actAt(fields);
    assert.equal(reply.status, "rejected", JSON.stringify(fields));
    assert.equal(reply.code, "invalid_request", JSON.stringify(fields));
  }
  assert.deepEqual(await values(), before, "a rejected coordinate fill must not change any value");
  const pointerAfter = await adapter.json("#pointer-out");
  assert.equal(pointerAfter.moves, pointerBefore.moves, "a rejected fill must not move the pointer");
  assert.equal((await adapter.json("#keys-out")).length, keysBefore, "a rejected fill must not press keys");
  assert.equal(
    adapter.messages.filter((msg) => msg.kind === "user_input").length,
    inputsBefore,
    "a rejected fill must not report user input",
  );
});

test("coordinate clear suppresses its own Delete and leaves the scene revision alone", async () => {
  // A fresh page keeps earlier tests' pending DOM mutations out of the
  // scene revision this case measures.
  const device = await Adapter.start();
  try {
    const at = { x: 815, y: 240 };
    applied(await device.actAt({ op: "fill", at, text: "to be cleared" }));
    assert.equal((await device.evalValue("#fill-at-field", ["value"]))[0].value, "to be cleared");
    const before = await device.scene();
    const inputsBefore = device.messages.filter((msg) => msg.kind === "user_input").length;
    applied(await device.actAt({ op: "fill", at, text: "" }));
    assert.equal((await device.evalValue("#fill-at-field", ["value"]))[0].value, "");
    // Wait past the 50 ms mutation debounce: nothing in the page changed, and
    // the Delete Playwright used to clear is not reported as user input.
    await new Promise((resolve) => setTimeout(resolve, 150));
    const after = await device.scene();
    assert.equal(after.epoch, before.epoch);
    assert.equal(after.revision, before.revision, "a coordinate clear must not dirty the scene");
    assert.equal(
      device.messages.filter((msg) => msg.kind === "user_input").length,
      inputsBefore,
      "the clear's own Delete must not be reported",
    );
  } finally {
    await device.stop();
  }
});

test("coordinate fill obeys epoch, revision, ttl and estop before typing", async () => {
  const at = { x: 815, y: 240 };
  const current = await adapter.scene();
  const keysBefore = (await adapter.json("#keys-out")).length;
  const valueBefore = (await adapter.evalValue("#fill-at-field", ["value"]))[0].value;
  const oldEpoch = await adapter.request("act", {
    op: "fill", at, text: "stale epoch", epoch: current.epoch - 1, ttl_ms: 10_000,
  });
  assert.equal(oldEpoch.status, "rejected");
  assert.equal(oldEpoch.code, "epoch_mismatch");
  const oldRevision = await adapter.request("act", {
    op: "fill", at, text: "stale revision",
    epoch: current.epoch, revision: Math.max(0, current.revision - 1), ttl_ms: 10_000,
  });
  assert.equal(oldRevision.status, "rejected");
  assert.equal(oldRevision.code, "revision_mismatch");
  assert.equal(
    (await adapter.evalValue("#fill-at-field", ["value"]))[0].value,
    valueBefore,
    "a stale fill must not type",
  );
  assert.equal((await adapter.json("#keys-out")).length, keysBefore);

  const device = await Adapter.start();
  try {
    const epoch = await device.epoch();
    // A coordinate fill waits in the same serial act queue and can expire.
    const blocker = device.open("act", { op: "press", text: "a", hold_ms: 400, epoch, ttl_ms: 60_000 });
    const impatient = device.open("act", { op: "fill", at, text: "too late", epoch, ttl_ms: 50 });
    const [first, second] = await Promise.all([blocker.reply, impatient.reply]);
    applied(first);
    assert.equal(second.status, "rejected");
    assert.equal(second.code, "expired");
    assert.equal((await device.evalValue("#fill-at-field", ["value"]))[0].value, "");
    // An estop rejects a queued coordinate fill before it types.
    const keys = (await device.json("#keys-out")).length;
    const running = device.open("act", { op: "press", text: "b", hold_ms: 3000, epoch, ttl_ms: 60_000 });
    const queuedFill = device.open("act", { op: "fill", at, text: "must not type", epoch, ttl_ms: 60_000 });
    await device.until(async () => (await device.json("#keys-out")).length > keys, "the long press to start");
    device.write(JSON.stringify({ type: "estop", reason: "queued fill stop" }));
    const [runningReply, fillReply] = await Promise.all([running.reply, queuedFill.reply]);
    assert.equal(runningReply.status, "uncertain");
    assert.equal(runningReply.code, "estop");
    assert.equal(fillReply.status, "rejected");
    assert.equal(fillReply.code, "estop");
    assert.equal((await device.evalValue("#fill-at-field", ["value"]))[0].value, "");
    // The stop latches: later coordinate fills are rejected too.
    const stopped = await device.actAt({ op: "fill", at, text: "after stop" });
    assert.equal(stopped.status, "rejected");
    assert.equal(stopped.code, "estop");
    assert.equal((await device.evalValue("#fill-at-field", ["value"]))[0].value, "");
  } finally {
    await device.stop();
  }
});

test("fill rejects readonly and aria-disabled text controls before touching the device", async () => {
  const device = await Adapter.start();
  try {
    const targets = [
      { label: "Readonly input", selector: "#fill-ro-readonly", at: { x: 960, y: 80 }, detail: "fill target is readonly" },
      { label: "Readonly area", selector: "#fill-ro-area", at: { x: 960, y: 131 }, detail: "fill target is readonly" },
      { label: "Aria disabled", selector: "#fill-ro-aria", at: { x: 960, y: 184 }, detail: "fill target is aria-disabled" },
      { label: "Aria inherited", selector: "#fill-ro-aria-inherited", at: { x: 960, y: 235 }, detail: "fill target is aria-disabled" },
    ];
    const values = () =>
      Promise.all(targets.map(({ selector }) => device.evalValue(selector, ["value"]))).then((rows) =>
        rows.map(([row]) => row.value),
      );
    const before = await values();
    assert.deepEqual(before, [
      "seeded readonly",
      "seeded readonly area",
      "seeded aria",
      "seeded inherited area",
    ]);
    const pointerBefore = await device.json("#pointer-out");
    const keysBefore = (await device.json("#keys-out")).length;
    const inputsBefore = device.messages.filter((msg) => msg.kind === "user_input").length;
    const objects = new Map();
    for (const target of targets) objects.set(target.selector, await device.object(target.label));
    for (const target of targets) {
      // A rejected clear (empty text) must not fall into Playwright's delete path either.
      for (const text of ["must not appear", ""]) {
        const requests = [
          { op: "fill", object_id: objects.get(target.selector).object_id, text },
          { op: "fill", at: target.at, text },
        ];
        for (const fields of requests) {
          const reply = await device.actAt(fields);
          const label = target.selector + " " + JSON.stringify(fields);
          assert.equal(reply.status, "rejected", label + ": " + JSON.stringify(reply));
          assert.equal(reply.code, "blocked_target", label + ": " + reply.detail);
          assert.equal(reply.detail, target.detail, label);
        }
      }
    }
    assert.deepEqual(await values(), before, "a rejected readonly or aria-disabled fill must not change any value");
    const pointerAfter = await device.json("#pointer-out");
    assert.equal(pointerAfter.moves, pointerBefore.moves, "a rejected fill must not move the pointer");
    assert.deepEqual(pointerAfter.buttons, pointerBefore.buttons, "a rejected fill must not press a button");
    assert.equal((await device.json("#keys-out")).length, keysBefore, "a rejected fill must not press a key");
    assert.equal(
      device.messages.filter((msg) => msg.kind === "user_input").length,
      inputsBefore,
      "a rejected fill must not report user input",
    );
  } finally {
    await device.stop();
  }
});

test("aria-disabled=false and other text controls stay fillable by object and coordinate", async () => {
  const device = await Adapter.start();
  try {
    const enabled = await device.object("Aria enabled");
    applied(await device.actAt({ op: "fill", object_id: enabled.object_id, text: "object enabled" }));
    assert.equal((await device.evalValue("#fill-ro-enabled", ["value"]))[0].value, "object enabled");
    applied(await device.actAt({ op: "fill", at: { x: 960, y: 286 }, text: "coordinate enabled" }));
    assert.equal((await device.evalValue("#fill-ro-enabled", ["value"]))[0].value, "coordinate enabled");
    applied(await device.actAt({ op: "fill", object_id: enabled.object_id, text: "" }));
    assert.equal((await device.evalValue("#fill-ro-enabled", ["value"]))[0].value, "");
    applied(await device.actAt({ op: "fill", at: { x: 960, y: 286 }, text: "again at a point" }));
    assert.equal((await device.evalValue("#fill-ro-enabled", ["value"]))[0].value, "again at a point");
    applied(await device.actAt({ op: "fill", at: { x: 960, y: 286 }, text: "" }));
    assert.equal((await device.evalValue("#fill-ro-enabled", ["value"]))[0].value, "");
    // Normal controls keep their previous success on both paths.
    const field = await device.object("Type here");
    applied(await device.actAt({ op: "fill", object_id: field.object_id, text: "normal object" }));
    assert.equal((await device.evalValue("#field", ["value"]))[0].value, "normal object");
    const area = await device.object("Fill at area");
    applied(await device.actAt({ op: "fill", object_id: area.object_id, text: "normal object area" }));
    assert.equal((await device.evalValue("#fill-at-area", ["value"]))[0].value, "normal object area");
    applied(await device.actAt({ op: "fill", at: { x: 815, y: 240 }, text: "normal coordinate" }));
    assert.equal((await device.evalValue("#fill-at-field", ["value"]))[0].value, "normal coordinate");
    applied(await device.actAt({ op: "fill", at: { x: 815, y: 305 }, text: "normal area at a point" }));
    assert.equal((await device.evalValue("#fill-at-area", ["value"]))[0].value, "normal area at a point");
  } finally {
    await device.stop();
  }
});

test("readonly and aria-disabled controls remain clickable; only fill is refused", async () => {
  const device = await Adapter.start();
  try {
    const count = async () => Number(await device.text("#fill-ro-click-out"));
    const readonlyInput = await device.object("Readonly input");
    applied(await device.actAt({ op: "click", object_id: readonlyInput.object_id }));
    assert.equal(await count(), 1, "a readonly input still receives an object click");
    applied(await device.actAt({ op: "click", at: { x: 960, y: 80 } }));
    assert.equal(await count(), 2, "a readonly input still receives a coordinate click");
    const pointer = await device.json("#pointer-out");
    assert.deepEqual(
      pointer.buttons.slice(-4).map(([type, id]) => [type, id]),
      [
        ["pointerdown", "fill-ro-readonly"],
        ["pointerup", "fill-ro-readonly"],
        ["pointerdown", "fill-ro-readonly"],
        ["pointerup", "fill-ro-readonly"],
      ],
    );
    const ariaInput = await device.object("Aria disabled");
    applied(await device.actAt({ op: "click", object_id: ariaInput.object_id }));
    assert.equal(await count(), 3, "aria-disabled does not block an object click");
    applied(await device.actAt({ op: "click", at: { x: 960, y: 184 } }));
    assert.equal(await count(), 4, "aria-disabled does not block a coordinate click");
    const enabledInput = await device.object("Aria enabled");
    applied(await device.actAt({ op: "click", object_id: enabledInput.object_id }));
    assert.equal(await count(), 5, "aria-disabled=false does not block an object click");
    applied(await device.actAt({ op: "click", at: { x: 960, y: 286 } }));
    assert.equal(await count(), 6, "aria-disabled=false does not block a coordinate click");
    // The fill precheck still stands after those clicks.
    const refused = await device.actAt({ op: "fill", object_id: readonlyInput.object_id, text: "still readonly" });
    assert.equal(refused.status, "rejected");
    assert.equal(refused.code, "blocked_target");
    assert.equal(refused.detail, "fill target is readonly");
    assert.equal((await device.evalValue("#fill-ro-readonly", ["value"]))[0].value, "seeded readonly");
  } finally {
    await device.stop();
  }
});


test("an exact aria-disabled=false or FALSE overrides a true ancestor, and false/empty bodies stay fillable", async () => {
  const device = await Adapter.start();
  try {
    // #fill-ro-aria-overridden is aria-disabled="false" on the input inside a
    // true ancestor. #fill-ro-aria-middle-input is inside aria-disabled="TRUE"
    // then an exact uppercase FALSE. Both must fill and clear in both forms,
    // like standalone aria-disabled="FALSE" and an empty (unspecified) value.
    const targets = [
      { label: "Aria overridden", selector: "#fill-ro-aria-overridden", seeded: "seeded overridden" },
      { label: "Aria middle", selector: "#fill-ro-aria-middle-input", seeded: "seeded middle" },
      { label: "Aria false upper", selector: "#fill-ro-aria-false-upper", seeded: "seeded false upper" },
      { label: "Aria empty", selector: "#fill-ro-aria-empty", seeded: "seeded empty" },
    ];
    for (const target of targets) {
      const value = async () => (await device.evalValue(target.selector, ["value"]))[0].value;
      assert.equal(await value(), target.seeded);
      const item = await device.object(target.label);
      const at = await device.center(target.selector);
      applied(await device.actAt({ op: "fill", object_id: item.object_id, text: "object allowed" }));
      assert.equal(await value(), "object allowed", target.label + " object fill");
      applied(await device.actAt({ op: "fill", object_id: item.object_id, text: "" }));
      assert.equal(await value(), "", target.label + " object clear");
      applied(await device.actAt({ op: "fill", at, text: "coordinate allowed" }));
      assert.equal(await value(), "coordinate allowed", target.label + " coordinate fill");
      applied(await device.actAt({ op: "fill", at, text: "" }));
      assert.equal(await value(), "", target.label + " coordinate clear");
    }
  } finally {
    await device.stop();
  }
});

test("fill rejects every non-exact-false aria-disabled declaration, including case and whitespace variants", async () => {
  const device = await Adapter.start();
  try {
    // Chrome AX rule: the nearest non-empty aria-disabled declaration decides.
    // Its raw value is lowercased without trimming; only exactly "false"
    // enables. "TRUE", " True ", " TRUE " (inherited), " FALSE ", "maybe", "0"
    // and whitespace-only values are disabled. An empty/bare attribute is
    // treated as absent, so it inherits a true ancestor and is disabled there.
    const targets = [
      { label: "Aria upper", selector: "#fill-ro-aria-upper", seeded: "seeded upper" },
      { label: "Aria mixed", selector: "#fill-ro-aria-mixed-input", seeded: "seeded mixed" },
      { label: "Aria inherited", selector: "#fill-ro-aria-inherited", seeded: "seeded inherited area" },
      { label: "Aria invalid", selector: "#fill-ro-aria-invalid-input", seeded: "seeded invalid" },
      { label: "Aria space false", selector: "#fill-ro-aria-space-false", seeded: "seeded space false" },
      { label: "Aria maybe", selector: "#fill-ro-aria-maybe", seeded: "seeded maybe" },
      { label: "Aria ancestor upper", selector: "#fill-ro-aria-ancestor-upper-input", seeded: "seeded ancestor upper" },
      { label: "Aria zero", selector: "#fill-ro-aria-zero", seeded: "seeded zero" },
      { label: "Aria blank", selector: "#fill-ro-aria-blank", seeded: "seeded blank" },
      { label: "Aria empty inherited", selector: "#fill-ro-aria-empty-inherited-input", seeded: "seeded empty inherited" },
    ];
    const value = async (selector) => (await device.evalValue(selector, ["value"]))[0].value;
    const before = await Promise.all(targets.map((target) => value(target.selector)));
    assert.deepEqual(before, targets.map((target) => target.seeded));
    const pointerBefore = await device.json("#pointer-out");
    const keysBefore = (await device.json("#keys-out")).length;
    const inputsBefore = device.messages.filter((msg) => msg.kind === "user_input").length;
    for (const target of targets) {
      const item = await device.object(target.label);
      const at = await device.center(target.selector);
      for (const text of ["must not appear", ""]) {
        const requests = [
          { op: "fill", object_id: item.object_id, text },
          { op: "fill", at, text },
        ];
        for (const fields of requests) {
          const reply = await device.actAt(fields);
          const label = target.selector + " " + JSON.stringify(fields);
          assert.equal(reply.status, "rejected", label + ": " + JSON.stringify(reply));
          assert.equal(reply.code, "blocked_target", label + ": " + reply.detail);
          assert.equal(reply.detail, "fill target is aria-disabled", label);
        }
      }
    }
    assert.deepEqual(await Promise.all(targets.map((target) => value(target.selector))), before);
    const pointerAfter = await device.json("#pointer-out");
    assert.equal(pointerAfter.moves, pointerBefore.moves, "a rejected fill must not move the pointer");
    assert.deepEqual(pointerAfter.buttons, pointerBefore.buttons, "a rejected fill must not press a button");
    assert.equal((await device.json("#keys-out")).length, keysBefore, "a rejected fill must not press a key");
    assert.equal(
      device.messages.filter((msg) => msg.kind === "user_input").length,
      inputsBefore,
      "a rejected fill must not report user input",
    );
  } finally {
    await device.stop();
  }
});

test("act press holds the key for hold_ms", async () => {
  const before = (await adapter.json("#keys-out")).length;
  applied(await adapter.actAt({ op: "press", text: "a", hold_ms: 80 }));
  const keys = (await adapter.json("#keys-out")).slice(before);
  assert.deepEqual(
    keys.map(([type, key]) => [type, key]),
    [
      ["keydown", "a"],
      ["keyup", "a"],
    ],
  );
  assert.ok(keys[1][2] - keys[0][2] >= 60, `held for ${keys[1][2] - keys[0][2]} ms`);
});

test("act key_down and key_up hold a key across requests", async () => {
  const before = (await adapter.json("#keys-out")).length;
  applied(await adapter.actAt({ op: "key_down", text: "Shift" }));
  assert.equal((await adapter.json("#keys-out")).length, before + 1, "the key stays down");
  applied(await adapter.actAt({ op: "key_up", text: "Shift" }));
  const keys = (await adapter.json("#keys-out")).slice(before);
  assert.deepEqual(
    keys.map(([type, key]) => [type, key]),
    [
      ["keydown", "Shift"],
      ["keyup", "Shift"],
    ],
  );
  // Nothing is held any more: a second key_up has no effect to report.
  const again = await adapter.actAt({ op: "key_up", text: "Shift" });
  assert.equal(again.status, "rejected");
  assert.equal(again.code, "not_pressed");
  assert.equal((await adapter.json("#keys-out")).length, before + 2);
});

test("act key_up on a key that is not held is rejected", async () => {
  const before = (await adapter.json("#keys-out")).length;
  const reply = await adapter.actAt({ op: "key_up", text: "Control" });
  assert.equal(reply.status, "rejected");
  assert.equal(reply.code, "not_pressed");
  assert.equal((await adapter.json("#keys-out")).length, before);
});

test("act hold_key keeps the key down until release", async () => {
  const before = (await adapter.json("#keys-out")).length;
  applied(await adapter.actAt({ op: "hold_key", text: "Shift" }));
  assert.equal((await adapter.json("#keys-out")).length, before + 1, "the key stays down");

  const released = await adapter.request("release", { keys: ["Shift"], buttons: [] });
  assert.deepEqual(released.released, ["key:Shift"]);
  let keys = (await adapter.json("#keys-out")).slice(before);
  assert.deepEqual(
    keys.map(([type, key]) => [type, key]),
    [
      ["keydown", "Shift"],
      ["keyup", "Shift"],
    ],
  );

  // The key is really up: the next key is not shifted.
  applied(await adapter.actAt({ op: "press", text: "b" }));
  keys = (await adapter.json("#keys-out")).slice(before + 2);
  assert.equal(keys[0][1], "b");
  assert.equal(keys[0][3], false);

  const again = await adapter.request("release", { keys: ["Shift"], buttons: [] });
  assert.deepEqual(again.released, []);
});

test("act hold_button keeps the button down until release", async () => {
  const item = await adapter.object("Click");
  applied(await adapter.actAt({ op: "move", object_id: item.object_id }));
  const before = (await adapter.json("#pointer-out")).buttons.length;
  const clicks = Number(await adapter.text("#click-out"));

  applied(await adapter.actAt({ op: "hold_button", text: "left" }));
  let pointer = await adapter.json("#pointer-out");
  assert.equal(pointer.buttons.length, before + 1);
  assert.deepEqual(pointer.buttons.at(-1).slice(0, 2), ["pointerdown", "click"]);
  assert.equal(Number(await adapter.text("#click-out")), clicks, "no click while the button is held");

  const released = await adapter.request("release", { keys: [], buttons: ["left"] });
  assert.deepEqual(released.released, ["button:left"]);
  pointer = await adapter.json("#pointer-out");
  assert.deepEqual(pointer.buttons.at(-1).slice(0, 2), ["pointerup", "click"]);
  assert.equal(Number(await adapter.text("#click-out")), clicks + 1);

  const bad = await adapter.actAt({ op: "hold_button", text: "sideways" });
  assert.equal(bad.status, "rejected");
  assert.equal(bad.code, "invalid_request");
});

test("a scoped release leaves holds in the other category intact", async () => {
  const item = await adapter.object("Click");
  applied(await adapter.actAt({ op: "move", object_id: item.object_id }));
  const key = { keys: ["Shift"], buttons: [] };
  const button = { keys: [], buttons: ["left"] };
  for (const first of [key, button]) {
    applied(await adapter.actAt({ op: "hold_key", text: "Shift" }));
    applied(await adapter.actAt({ op: "hold_button", text: "left" }));
    const scoped = await adapter.request("release", first);
    assert.deepEqual(scoped.released, [first === key ? "key:Shift" : "button:left"]);
    const remaining = await adapter.request("release");
    assert.deepEqual(remaining.released, [first === key ? "button:left" : "key:Shift"]);
  }
});

test("act move positions the pointer and restore puts it back", async () => {
  const target = await adapter.center("#move-area");
  applied(await adapter.actAt({ op: "move", at: target }));
  let pointer = await adapter.json("#pointer-out");
  assert.ok(Math.abs(pointer.x - target.x) <= 1 && Math.abs(pointer.y - target.y) <= 1);

  const reply = applied(await adapter.actAt({ op: "move", at: { x: 640, y: 400 }, restore: true }));
  assert.match(reply.detail, /pointer restored to/);
  pointer = await adapter.json("#pointer-out");
  assert.ok(
    Math.abs(pointer.x - target.x) <= 1 && Math.abs(pointer.y - target.y) <= 1,
    `pointer at ${pointer.x},${pointer.y}`,
  );
});

test("key history stays readable without pushing drag targets out of view", async (t) => {
  const device = await Adapter.start();
  t.after(() => device.stop());
  const viewport = (await device.scene()).viewport;
  const before = await device.evalValue("#drag-source, #drop-target", ["rect"]);
  for (let i = 0; i < 10; i++) {
    applied(await device.actAt({ op: "press", text: "a" }));
  }
  const keys = await device.json("#keys-out");
  assert.equal(keys.length, 20);
  assert.deepEqual(keys.at(-1).slice(0, 2), ["keyup", "a"]);
  const after = await device.evalValue("#drag-source, #drop-target", ["rect"]);
  assert.equal(after.length, 2);
  assert.deepEqual(after, before);
  for (const { rect } of after) assert.ok(rect.y >= 0 && rect.y + rect.h <= viewport.h);
});

test("act drag carries the pointer from the object to the destination", async () => {
  const item = await adapter.object("Drag source");
  const destination = await adapter.center("#drop-target");
  const before = (await adapter.json("#pointer-out")).buttons.length;
  applied(await adapter.actAt({ op: "drag", object_id: item.object_id, at: destination, hold_ms: 10 }));
  const pointer = await adapter.json("#pointer-out");
  assert.deepEqual(
    pointer.buttons.slice(before).map(([type, id]) => [type, id]),
    [
      ["pointerdown", "drag-source"],
      ["pointerup", "drop-target"],
    ],
  );
});

test("act drag from a coordinate carries the pointer to the destination", async () => {
  const from = await adapter.belowText("#drag-source");
  const to = await adapter.center("#drop-target");
  const before = (await adapter.json("#pointer-out")).buttons.length;
  applied(await adapter.actAt({ op: "drag", from, at: to, hold_ms: 10 }));
  const events = (await adapter.json("#pointer-out")).buttons.slice(before);
  assert.equal(events.length, 2);
  assert.deepEqual(
    events.map(([type, id]) => [type, id]),
    [
      ["pointerdown", "drag-source"],
      ["pointerup", "drop-target"],
    ],
  );
  // The button went down on the origin and came up on the destination.
  assert.ok(Math.abs(events[0][2] - from.x) <= 1 && Math.abs(events[0][3] - from.y) <= 1);
  assert.ok(Math.abs(events[1][2] - to.x) <= 1 && Math.abs(events[1][3] - to.y) <= 1);
  // The pointer moved in steps: one per 16 CSS pixels, at most 24.
  const steps = Math.min(24, Math.max(1, Math.ceil(Math.hypot(to.x - from.x, to.y - from.y) / 16)));
  assert.equal(events[1][4] - events[0][4], steps);
});

test("act drag moves the pointer in steps by distance", async (t) => {
  // Keep these ten button events out of the shared fixture's bounded text log.
  const device = await Adapter.start();
  t.after(() => device.stop());
  // Dragging over selectable text can make the next press start a native
  // text drag, which sends pointercancel instead of pointerup.
  const from = await device.belowText("#drag-source");
  // [horizontal distance, vertical distance, moves while pressed]
  const cases = [
    [10, 0, 1],
    [0, 16, 1],
    [0, 17, 2],
    [0, 40, 3],
    [1000, 0, 24], // capped
  ];
  for (const [dx, dy, steps] of cases) {
    const at = { x: from.x + dx, y: from.y + dy };
    const before = (await device.json("#pointer-out")).buttons.length;
    applied(await device.actAt({ op: "drag", from, at }));
    const pointer = await device.json("#pointer-out");
    const events = pointer.buttons.slice(before);
    assert.deepEqual(events.map(([type]) => type), ["pointerdown", "pointerup"]);
    assert.equal(events[0][1], "drag-source");
    assert.equal(events[1][4] - events[0][4], steps, `${JSON.stringify(from)} -> ${JSON.stringify(at)}`);
    // The last step lands on the destination itself.
    assert.ok(Math.abs(pointer.x - at.x) <= 1 && Math.abs(pointer.y - at.y) <= 1);
  }
});

test("act drag from a coordinate drops a draggable on its target", async () => {
  const from = await adapter.center("#draggable");
  const to = await adapter.center("#drop-zone");
  const before = (await adapter.json("#drag-out")).events.length;
  applied(await adapter.actAt({ op: "drag", from, at: to }));
  const log = await adapter.json("#drag-out");
  assert.deepEqual(log.events.slice(before), [
    ["dragstart", "draggable"],
    ["drop", "drop-zone"],
    ["dragend", "draggable"],
  ]);
  assert.ok(log.over > 0, "the target saw the drag move over it");
});

test("act drag from an object drops it, and object_id is the origin when both are given", async () => {
  const item = await adapter.object("Draggable");
  const to = await adapter.center("#drop-zone");
  const dropped = [
    ["dragstart", "draggable"],
    ["drop", "drop-zone"],
    ["dragend", "draggable"],
  ];
  let before = (await adapter.json("#drag-out")).events.length;
  applied(await adapter.actAt({ op: "drag", object_id: item.object_id, at: to }));
  assert.deepEqual((await adapter.json("#drag-out")).events.slice(before), dropped);

  // `from: null` beside an object is the object drag as it was before the
  // field existed.
  before = (await adapter.json("#drag-out")).events.length;
  applied(await adapter.actAt({ op: "drag", object_id: item.object_id, from: null, at: to }));
  assert.deepEqual((await adapter.json("#drag-out")).events.slice(before), dropped);

  // Both origins: the object is the origin and the receipt says so.
  const elsewhere = await adapter.center("#drag-source");
  before = (await adapter.json("#drag-out")).events.length;
  const reply = applied(await adapter.actAt({ op: "drag", object_id: item.object_id, from: elsewhere, at: to }));
  assert.match(reply.detail, /from ignored: object_id is the origin/);
  assert.deepEqual((await adapter.json("#drag-out")).events.slice(before), dropped);
});

test("a drag without a usable origin or destination is rejected without touching the device", async () => {
  applied(await adapter.actAt({ op: "move", at: { x: 5, y: 5 } }));
  const pointerBefore = await adapter.json("#pointer-out");
  const item = await adapter.object("Drag source");
  const centre = await adapter.center("#drag-source");
  const cases = [
    // No origin.
    [{ op: "drag", at: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag", from: null, at: { x: 600, y: 400 } }, "invalid_request"],
    // No destination.
    [{ op: "drag", from: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag" }, "invalid_request"],
    // The origin is the destination.
    [{ op: "drag", from: { x: 600, y: 400 }, at: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag", object_id: item.object_id, at: centre }, "invalid_request"],
    // Outside the viewport.
    [{ op: "drag", from: { x: 1280, y: 400 }, at: { x: 600, y: 400 } }, "out_of_viewport"],
    [{ op: "drag", from: { x: 600, y: -1 }, at: { x: 600, y: 400 } }, "out_of_viewport"],
    [{ op: "drag", from: { x: 600, y: 400 }, at: { x: 600, y: 720 } }, "out_of_viewport"],
    // `from` of the wrong type, also when `object_id` is the origin.
    [{ op: "drag", from: "600,400", at: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag", from: 600, at: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag", from: [600, 400], at: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag", from: { x: "600", y: 400 }, at: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag", from: { x: 600 }, at: { x: 600, y: 400 } }, "invalid_request"],
    [{ op: "drag", object_id: item.object_id, from: "junk", at: { x: 600, y: 400 } }, "invalid_request"],
  ];
  for (const [fields, code] of cases) {
    const reply = await adapter.actAt(fields);
    assert.equal(reply.status, "rejected", JSON.stringify(fields));
    assert.equal(reply.code, code, JSON.stringify(fields));
  }
  const pointerAfter = await adapter.json("#pointer-out");
  assert.equal(pointerAfter.moves, pointerBefore.moves, "the pointer must not move");
  assert.deepEqual([pointerAfter.x, pointerAfter.y], [pointerBefore.x, pointerBefore.y]);
  assert.equal(pointerAfter.buttons.length, pointerBefore.buttons.length, "no button event");
});

test("a drag from an object whose centre left the viewport is rejected", async () => {
  const item = await adapter.object("Far");
  const shift = await adapter.object("Shift");
  try {
    applied(await adapter.actAt({ op: "click", object_id: shift.object_id }));
    const reply = await adapter.actAt({ op: "drag", object_id: item.object_id, at: { x: 600, y: 400 } });
    assert.equal(reply.status, "rejected");
    assert.equal(reply.code, "out_of_viewport");
  } finally {
    // Put it back, whatever happened.
    applied(await adapter.actAt({ op: "click", object_id: shift.object_id }));
  }
  applied(await adapter.actAt({ op: "drag", object_id: item.object_id, at: { x: 600, y: 400 } }));
});

test("other ops ignore from", async () => {
  const item = await adapter.object("Click");
  const clicks = Number(await adapter.text("#click-out"));
  applied(await adapter.actAt({ op: "click", object_id: item.object_id, from: { x: 5000, y: 5000 } }));
  assert.equal(Number(await adapter.text("#click-out")), clicks + 1);
  applied(await adapter.actAt({ op: "click", object_id: item.object_id, from: "junk" }));
  assert.equal(Number(await adapter.text("#click-out")), clicks + 2);
  applied(await adapter.actAt({ op: "move", at: { x: 5, y: 5 }, from: { x: 600, y: 400 } }));
  const pointer = await adapter.json("#pointer-out");
  assert.ok(Math.abs(pointer.x - 5) <= 1 && Math.abs(pointer.y - 5) <= 1);
  const keys = (await adapter.json("#keys-out")).length;
  applied(await adapter.actAt({ op: "press", text: "a", from: 7 }));
  assert.equal((await adapter.json("#keys-out")).length, keys + 2);
});

test("a drag that spans a scene change stops, releases the button and is uncertain", async () => {
  const device = await Adapter.start();
  try {
    // The trap changes the title on the first pointer move after the press.
    const from = await device.belowText("#drag-trap");
    const at = { x: 800, y: 650 };
    const epoch = await device.epoch();
    const before = (await device.json("#pointer-out")).buttons.length;
    const reply = await device.request("act", { op: "drag", from, at, epoch, ttl_ms: 10_000 });
    assert.equal(reply.status, "uncertain");
    assert.equal(reply.code, "epoch_mismatch");
    const steps = Math.min(24, Math.max(1, Math.ceil(Math.hypot(at.x - from.x, at.y - from.y) / 16)));
    assert.match(reply.detail, new RegExp(`after 1 of ${steps} steps`));
    assert.match(reply.detail, /the destination was not reached/);
    assert.match(reply.detail, /the left button was released/);

    // The button went down on the trap and came up again after the first
    // step; no later step ran.
    const pointer = await device.json("#pointer-out");
    const events = pointer.buttons.slice(before);
    assert.deepEqual(
      events.map(([type, id]) => [type, id]),
      [
        ["pointerdown", "drag-trap"],
        ["pointerup", "drag-trap"],
      ],
    );
    assert.equal(events[1][4] - events[0][4], 1, "only the first step ran");
    assert.ok(pointer.x !== at.x || pointer.y !== at.y, "the pointer did not reach the destination");

    // Nothing is held any more.
    const released = await device.request("release", { keys: [], buttons: ["left"] });
    assert.deepEqual(released.released, []);

    const scene = await device.scene();
    assert.equal(scene.title, "Adapter fixture drag trap");
    assert.ok(scene.epoch > epoch);
    // The device is usable: the next act is checked against the new scene.
    const click = await device.object("Click");
    const clicks = Number(await device.text("#click-out"));
    applied(await device.actAt({ op: "click", object_id: click.object_id }));
    assert.equal(Number(await device.text("#click-out")), clicks + 1);
  } finally {
    await device.stop();
  }
});

test("an estop in the middle of a drag releases the button", async () => {
  const device = await Adapter.start();
  try {
    const from = await device.belowText("#drag-source");
    const to = await device.center("#drop-target");
    const epoch = await device.epoch();
    const before = (await device.json("#pointer-out")).buttons.length;
    const running = device.open("act", { op: "drag", from, at: to, hold_ms: 3000, epoch, ttl_ms: 60_000 });
    // The drag has arrived and is holding the button down.
    await device.until(
      async () => {
        const pointer = await device.json("#pointer-out");
        return Math.abs(pointer.x - to.x) <= 1 && Math.abs(pointer.y - to.y) <= 1;
      },
      "the drag to arrive",
    );
    device.write(JSON.stringify({ type: "estop", reason: "drag stop" }));
    const reply = await running.reply;
    assert.equal(reply.status, "uncertain");
    assert.equal(reply.code, "estop");
    await device.waitFor(
      (msg) => msg.type === "log" && /estop \(drag stop\): released button:left/.test(msg.msg),
      "estop log",
    );
    const events = (await device.json("#pointer-out")).buttons.slice(before);
    assert.deepEqual(
      events.map(([type, id]) => [type, id]),
      [
        ["pointerdown", "drag-source"],
        ["pointerup", "drop-target"],
      ],
    );
    const released = await device.request("release", { keys: [], buttons: ["left"] });
    assert.deepEqual(released.released, []);
  } finally {
    await device.stop();
  }
});

test("act scroll wheels at the point", async () => {
  const at = await adapter.center("#scroll-area");
  applied(await adapter.actAt({ op: "scroll", at, text: "0,120" }));
  const wheel = await adapter.json("#scroll-out");
  assert.equal(wheel.deltaY, 120);
  assert.equal(wheel.deltaX, 0);
  const bad = await adapter.actAt({ op: "scroll", at, text: "down" });
  assert.equal(bad.status, "rejected");
  assert.equal(bad.code, "invalid_request");
});

test("act hover moves the pointer onto the object", async () => {
  applied(await adapter.actAt({ op: "move", at: { x: 5, y: 5 } }));
  const item = await adapter.object("Hover");
  const before = Number(await adapter.text("#hover-out"));
  applied(await adapter.actAt({ op: "hover", object_id: item.object_id }));
  assert.equal(Number(await adapter.text("#hover-out")), before + 1);
});

test("act focus brings the page to the front and records the window", async () => {
  const reply = applied(await adapter.actAt({ op: "focus", window: 7 }));
  assert.match(reply.detail, /window 7/);
  const restored = applied(await adapter.actAt({ op: "focus", window: 9, restore: true }));
  assert.match(restored.detail, /window 9/);
  assert.match(restored.detail, /restore: no other page/);
  const bare = applied(await adapter.actAt({ op: "focus" }));
  assert.match(bare.detail, /window: none/);
  assert.equal((await adapter.scene()).foreground, true);
});

test("act virtual_click clicks the element without moving the pointer", async () => {
  const item = await adapter.object("Virtual");
  applied(await adapter.actAt({ op: "move", at: { x: 5, y: 5 } }));
  const pointerBefore = await adapter.json("#pointer-out");
  const before = JSON.parse(await adapter.text("#virtual-out")).count;

  const reply = applied(await adapter.actAt({ op: "virtual_click", object_id: item.object_id, window: 3 }));
  assert.match(reply.detail, /window 3/);
  const after = JSON.parse(await adapter.text("#virtual-out"));
  assert.equal(after.count, before + 1);
  assert.equal(after.trusted, false, "a DOM click is not a trusted input event");

  const pointerAfter = await adapter.json("#pointer-out");
  assert.equal(pointerAfter.moves, pointerBefore.moves);
  assert.deepEqual([pointerAfter.x, pointerAfter.y], [pointerBefore.x, pointerBefore.y]);
});

test("malformed acts are rejected without touching the device", async () => {
  const epoch = await adapter.epoch();
  const clicks = Number(await adapter.text("#click-out"));
  const cases = [
    [{ op: "click", object_id: 999999, epoch }, "unknown_object"],
    [{ op: "teleport", epoch }, "unsupported_op"],
    [{ op: "press", text: "a" }, "invalid_request"],
    [{ op: "move", at: { x: 5000, y: 5000 }, epoch }, "out_of_viewport"],
    [{ op: "click", object_id: (await adapter.object("Click")).object_id, epoch, window: -1 }, "invalid_request"],
    [{ op: "move", at: { x: 5, y: 5 }, epoch, restore: "yes" }, "invalid_request"],
  ];
  for (const [fields, code] of cases) {
    const reply = await adapter.request("act", fields);
    assert.equal(reply.status, "rejected", JSON.stringify(fields));
    assert.equal(reply.code, code, JSON.stringify(fields));
  }
  assert.equal(Number(await adapter.text("#click-out")), clicks);
});

test("an act is rejected once the scene epoch changed", async () => {
  const scene = await adapter.scene();
  const title = await adapter.object("Title");
  applied(await adapter.actAt({ op: "click", object_id: title.object_id }));

  // The title changed with that click; an act that still carries the old
  // epoch is refused, whether or not the scene event has been delivered.
  const stale = await adapter.request("act", {
    op: "click",
    object_id: title.object_id,
    epoch: scene.epoch,
    ttl_ms: 10_000,
  });
  assert.equal(stale.status, "rejected");
  assert.equal(stale.code, "epoch_mismatch");

  const event = await adapter.waitFor(
    (msg) => msg.type === "event" && msg.kind === "scene" && msg.epoch > scene.epoch,
    "scene event",
  );
  assert.match(event.title, /^Adapter fixture \d+$/);
  const current = await adapter.scene();
  assert.ok(current.epoch > scene.epoch);
  assert.equal(current.title, event.title);
  applied(await adapter.actAt({ op: "click", object_id: title.object_id }));
});

test("a rejected act leaves no trace on the device", async () => {
  const item = await adapter.object("Click");
  applied(await adapter.actAt({ op: "move", at: { x: 5, y: 5 } }));
  const pointerBefore = await adapter.json("#pointer-out");
  const clicks = Number(await adapter.text("#click-out"));
  const wheelBefore = await adapter.text("#scroll-out");
  const cases = [
    { op: "click", object_id: 999999 },
    { op: "click", object_id: item.object_id, epoch: 0 },
    { op: "drag", object_id: item.object_id, at: { x: 600, y: 400 }, epoch: 0 },
    { op: "scroll", at: { x: 600, y: 400 }, text: "0,120", epoch: 0 },
    { op: "key_up", text: "Alt" },
  ];
  for (const fields of cases) {
    const reply = await adapter.request("act", { ttl_ms: 10_000, ...fields });
    assert.equal(reply.status, "rejected", JSON.stringify(fields));
  }
  const pointerAfter = await adapter.json("#pointer-out");
  assert.equal(pointerAfter.moves, pointerBefore.moves, "the pointer must not move");
  assert.deepEqual([pointerAfter.x, pointerAfter.y], [pointerBefore.x, pointerBefore.y]);
  assert.equal(pointerAfter.buttons.length, pointerBefore.buttons.length, "no button event");
  assert.equal(Number(await adapter.text("#click-out")), clicks);
  assert.equal(await adapter.text("#scroll-out"), wheelBefore);
});

test("the epoch is checked again after the target is resolved", async () => {
  const trap = await adapter.object("Trap");
  // Arming the trap: from now on, measuring it changes the title.
  applied(await adapter.actAt({ op: "click", object_id: trap.object_id }));
  const armed = Number(await adapter.text("#trap-out"));
  const pointerBefore = await adapter.json("#pointer-out");
  const epoch = await adapter.epoch();

  // The title changes while the target is being resolved, before the first
  // device step: the act is refused and nothing is pressed.
  const reply = await adapter.request("act", {
    op: "click",
    object_id: trap.object_id,
    epoch,
    ttl_ms: 10_000,
  });
  assert.equal(reply.status, "rejected");
  assert.equal(reply.code, "epoch_mismatch");
  assert.equal(Number(await adapter.text("#trap-out")), armed);
  const pointerAfter = await adapter.json("#pointer-out");
  assert.equal(pointerAfter.moves, pointerBefore.moves);
  assert.equal(pointerAfter.buttons.length, pointerBefore.buttons.length);
  const scene = await adapter.scene();
  assert.equal(scene.title, "Adapter fixture trapped");
  assert.ok(scene.epoch > epoch);
});

test("a scene change after the first device step does not revoke the act", async () => {
  const timer = await adapter.object("Timer");
  applied(await adapter.actAt({ op: "click", object_id: timer.object_id }));
  // The title changes 600 ms after that click. The next act holds a key
  // across that moment: it is checked once, before the key goes down.
  const epoch = await adapter.epoch();
  const before = (await adapter.json("#keys-out")).length;
  const reply = await adapter.request("act", {
    op: "press",
    text: "a",
    hold_ms: 1500,
    epoch,
    ttl_ms: 60_000,
  });
  applied(reply);
  const keys = (await adapter.json("#keys-out")).slice(before);
  assert.deepEqual(
    keys.map(([type, key]) => [type, key]),
    [
      ["keydown", "a"],
      ["keyup", "a"],
    ],
  );
  const event = await adapter.waitFor(
    (msg) => msg.type === "event" && msg.kind === "scene" && msg.title === "Adapter fixture timer",
    "scene event from the timer",
  );
  assert.ok(event.epoch > epoch);
});

test("an act that waits longer than its ttl is rejected", async () => {
  const epoch = await adapter.epoch();
  const blocker = adapter.request("act", { op: "press", text: "a", hold_ms: 400, epoch, ttl_ms: 60_000 });
  const impatient = adapter.request("act", { op: "press", text: "b", epoch, ttl_ms: 50 });
  const [first, second] = await Promise.all([blocker, impatient]);
  applied(first);
  assert.equal(second.status, "rejected");
  assert.equal(second.code, "expired");
});

test("cancel withdraws acts that have not started", async () => {
  const epoch = await adapter.epoch();
  const before = (await adapter.json("#keys-out")).length;
  const running = adapter.open("act", { op: "press", text: "a", hold_ms: 800, epoch, ttl_ms: 60_000 });
  // The long act has really started once its key is down.
  await adapter.until(
    async () => (await adapter.json("#keys-out")).length > before,
    "the long act to start",
  );
  const queued = adapter.open("act", { op: "press", text: "b", epoch, ttl_ms: 60_000 });
  const cancelled = await adapter.request("cancel", { ids: [queued.id, running.id, 999999] });
  assert.deepEqual(cancelled.cancelled, [queued.id]);
  const [first, second] = await Promise.all([running.reply, queued.reply]);
  applied(first);
  assert.equal(second.status, "rejected");
  assert.equal(second.code, "cancelled");
});

test("cancel withdraws every act that has not started when the lines arrive together", async () => {
  const epoch = await adapter.epoch();
  const first = adapter.reserve();
  const second = adapter.reserve();
  const cancel = adapter.reserve();
  // One write, three lines: both acts are still waiting for their turn when
  // the cancel is handled, so both are withdrawn.
  adapter.write(
    [
      JSON.stringify({ id: first.id, type: "act", op: "press", text: "a", hold_ms: 300, epoch, ttl_ms: 60_000 }),
      JSON.stringify({ id: second.id, type: "act", op: "press", text: "b", epoch, ttl_ms: 60_000 }),
      JSON.stringify({ id: cancel.id, type: "cancel", ids: [first.id, second.id] }),
    ].join("\n") + "\n",
  );
  const [a, b, c] = await Promise.all([first.reply, second.reply, cancel.reply]);
  assert.deepEqual(c.cancelled, [first.id, second.id]);
  for (const reply of [a, b]) {
    assert.equal(reply.status, "rejected");
    assert.equal(reply.code, "cancelled");
  }
});

test("a long act does not block other requests", async () => {
  const epoch = await adapter.epoch();
  const slow = adapter.request("act", { op: "press", text: "a", hold_ms: 1500, epoch, ttl_ms: 60_000 });
  const started = Date.now();
  const scene = await adapter.scene();
  const capture = await adapter.request("capture", {
    roi: null,
    scale: "css",
    format: "jpeg",
    quality: 50,
    caret: "initial",
  });
  const elapsed = Date.now() - started;
  assert.ok(elapsed < 1000, `scene and capture took ${elapsed} ms behind a 1500 ms act`);
  assert.ok(scene.epoch >= epoch);
  assert.equal(capture.frame.format, "jpeg");
  applied(await slow);
});

test("scene, navigation, dialog and console events arrive unsolicited", async () => {
  const epoch = await adapter.epoch();
  const title = await adapter.object("Title");
  const navigate = await adapter.object("Navigate");
  const consoleButton = await adapter.object("Console");
  const dialog = await adapter.object("Dialog");
  applied(await adapter.actAt({ op: "click", object_id: title.object_id }));
  applied(await adapter.actAt({ op: "click", object_id: navigate.object_id }));
  applied(await adapter.actAt({ op: "click", object_id: consoleButton.object_id }));
  applied(await adapter.actAt({ op: "click", object_id: dialog.object_id }));

  const sceneEvent = await adapter.waitFor(
    (msg) => msg.type === "event" && msg.kind === "scene" && msg.epoch > epoch && /#step\d+$/.test(msg.url),
    "scene event after navigation",
  );
  assert.match(sceneEvent.title, /^Adapter fixture \d+$/);
  const navigation = await adapter.waitFor(
    (msg) => msg.type === "event" && msg.kind === "navigation" && /#step\d+$/.test(msg.url),
    "navigation event",
  );
  assert.equal(navigation.url, sceneEvent.url);
  const consoleEvent = await adapter.waitFor(
    (msg) => msg.type === "event" && msg.kind === "console" && msg.text === "fixture console",
    "console event",
  );
  assert.equal(consoleEvent.level, "warning");
  const dialogEvent = await adapter.waitFor(
    (msg) => msg.type === "event" && msg.kind === "dialog",
    "dialog event",
  );
  assert.equal(dialogEvent.dialog, "alert");
  assert.equal(dialogEvent.message, "fixture dialog");
  // The page is usable again: the dialog was dismissed.
  assert.equal((await adapter.scene()).visible, true);
  // The adapter's own input is never reported as someone else's.
  assert.equal(
    adapter.messages.some((msg) => msg.type === "event" && msg.kind === "user_input"),
    false,
  );
});

test("eval reads whitelisted properties of the matches", async () => {
  const value = await adapter.evalValue("button", ["tagName", "id", "disabled", "rect"]);
  assert.ok(value.length >= 8);
  assert.equal(value[0].tagName, "button");
  assert.equal(typeof value[0].id, "string");
  assert.equal(value[0].disabled, false);
  assert.ok(value[0].rect.w > 0 && value[0].rect.h > 0);
  const missing = await adapter.request("eval", { expr: "#nope", args: ["id"] });
  assert.deepEqual(missing.value, []);
  const forbidden = await adapter.request("eval", { expr: "button", args: ["ownerDocument"] });
  assert.equal(forbidden.error.code, "invalid_request");
  const badSelector = await adapter.request("eval", { expr: "button[", args: [] });
  assert.equal(badSelector.error.code, "invalid_request");
});

test("unknown requests and malformed lines are answered or logged", async () => {
  const unknown = await adapter.request("nope", { x: 1 });
  assert.equal(unknown.error.code, "unknown_type");
  adapter.write("not json");
  adapter.write(JSON.stringify({ type: "scene" }));
  await adapter.waitFor((msg) => msg.type === "log" && /malformed request/.test(msg.msg), "malformed log");
  await adapter.waitFor((msg) => msg.type === "log" && /without integer id/.test(msg.msg), "missing id log");
  // The adapter is still serving.
  const scene = await adapter.scene();
  assert.ok(scene.epoch >= 1);
});

test("estop rejects queued acts, interrupts the running one and releases held inputs", async () => {
  const device = await Adapter.start();
  try {
    const epoch = await device.epoch();
    const click = await device.object("Click");
    applied(await device.actAt({ op: "move", object_id: click.object_id }));
    applied(await device.actAt({ op: "hold_key", text: "Shift" }));
    applied(await device.actAt({ op: "hold_button", text: "left" }));
    const keysBefore = (await device.json("#keys-out")).length;
    assert.equal(keysBefore, 1);
    const pointerBefore = await device.json("#pointer-out");
    assert.deepEqual(
      pointerBefore.buttons.map(([type, id]) => [type, id]),
      [["pointerdown", "click"]],
    );
    const clicks = Number(await device.text("#click-out"));

    const running = device.open("act", { op: "press", text: "a", hold_ms: 3000, epoch, ttl_ms: 60_000 });
    const queued = device.open("act", { op: "click", object_id: click.object_id, epoch, ttl_ms: 60_000 });
    const third = device.open("act", { op: "click", object_id: click.object_id, epoch, ttl_ms: 60_000 });
    // Wait until the long act has really started.
    await device.until(
      async () => (await device.json("#keys-out")).length > keysBefore,
      "the long act to start",
    );

    device.write(JSON.stringify({ type: "estop", reason: "test stop" }));
    const [first, second, thirdReply] = await Promise.all([running.reply, queued.reply, third.reply]);
    assert.equal(first.status, "uncertain");
    assert.equal(first.code, "estop");
    for (const reply of [second, thirdReply]) {
      assert.equal(reply.status, "rejected");
      assert.equal(reply.code, "estop");
    }
    assert.ok(first.finished_ns < first.started_ns + 2_000_000_000, "estop must interrupt the hold");

    // Everything held is up: Shift was released by the estop.
    const keys = (await device.json("#keys-out")).slice(keysBefore - 1);
    assert.deepEqual(
      keys.map(([type, key]) => [type, key]),
      [
        ["keydown", "Shift"],
        ["keydown", "a"],
        ["keyup", "Shift"],
        ["keyup", "a"],
      ],
    );
    await device.waitFor((msg) => msg.type === "log" && /estop \(test stop\): released key:Shift/.test(msg.msg), "estop log");
    await device.waitFor(
      (msg) => msg.type === "log" && /released key:Shift, key:a, button:left/.test(msg.msg),
      "estop log with every held input",
    );

    // The held button was released, which the browser completes as a click on
    // the control under the pointer. The rejected acts pressed nothing.
    const pointer = await device.json("#pointer-out");
    assert.deepEqual(
      pointer.buttons.slice(pointerBefore.buttons.length).map(([type, id]) => [type, id]),
      [["pointerup", "click"]],
    );
    assert.equal(Number(await device.text("#click-out")), clicks + 1);

    // The stop latches: no further act starts, reads still work.
    const later = await device.actAt({ op: "click", object_id: click.object_id });
    assert.equal(later.status, "rejected");
    assert.equal(later.code, "estop");
    const pointerLater = await device.json("#pointer-out");
    assert.equal(pointerLater.buttons.length, pointer.buttons.length, "no press after the stop");
    assert.equal(pointerLater.moves, pointer.moves, "the pointer must not move after the stop");
    assert.ok((await device.scene()).epoch >= epoch);
  } finally {
    await device.stop();
  }
});

test("a startup exit rejects hello with the adapter diagnostic", async () => {
  await assert.rejects(Adapter.start(["--viewport", "invalid"]), /--viewport must look like/);
});

test("a failed start reports an estop with the reason", async () => {
  // A 404 is still a successful navigation. Use a non-listening port to
  // reproduce a navigation failure in loopback mode.
  const missing = server ? "http://127.0.0.1:0/" : new URL("./no-such-page.html", import.meta.url).href;
  const child = spawn(
    process.execPath,
    adapterArgs(missing),
    { stdio: ["pipe", "pipe", "pipe"] },
  );
  const messages = [];
  createInterface({ input: child.stdout }).on("line", (line) => {
    try {
      messages.push(JSON.parse(line));
    } catch (error) {
      /* not a protocol line */
    }
  });
  const exited = new Promise((resolve) => child.once("exit", (code) => resolve(code)));
  child.stdin.on("error", () => {});
  child.stdin.end();
  const code = await withTimeout(exited, "exit after a failed start", 30_000);
  assert.equal(code, 1);
  const estop = messages.find((msg) => msg.type === "estop");
  assert.ok(estop, `no estop in ${JSON.stringify(messages)}`);
  assert.match(estop.reason, /startup failed/);
});

test("bye closes the browser and the adapter exits", async () => {
  const device = await Adapter.start();
  const reply = await device.request("bye");
  assert.equal(reply.type, "bye");
  const result = await withTimeout(device.exited, "exit after bye", 15_000);
  assert.equal(result.code, 0);
});

test("the adapter exits when its input ends", async () => {
  const device = await Adapter.start();
  device.child.stdin.end();
  const result = await withTimeout(device.exited, "exit after end of input", 15_000);
  assert.equal(result.code, 0);
});

// ------------------------------------------------------------ coordinates

test("an roi must use whole CSS pixels and a capture reports its geometry", async () => {
  // The geometry of a frame is reported on the device pixel grid, so a
  // fractional rectangle is refused rather than captured and misdescribed.
  const fractional = await adapter.request("capture", {
    roi: { x: 10.5, y: 20, width: 300, height: 200 },
    scale: "css",
    format: "jpeg",
    quality: 90,
    caret: "initial",
  });
  assert.equal(fractional.error.code, "invalid_request");
  const listed = await adapter.request("candidates", { roi: { x: 0, y: 0, width: 250.5, height: 200 } });
  assert.equal(listed.error.code, "invalid_request");

  const whole = await adapter.request("capture", {
    roi: { x: 10, y: 20, width: 300, height: 200 },
    scale: "css",
    format: "jpeg",
    quality: 90,
    caret: "initial",
  });
  assert.equal(whole.error, undefined, JSON.stringify(whole.error));
  assert.deepEqual([whole.frame.w, whole.frame.h], [300, 200]);
  assert.deepEqual(whole.geometry, {
    roi: { x: 10, y: 20, width: 300, height: 200 },
    origin_dev: { x: 10, y: 20 },
    scale: "css",
    dpr: 1,
    width: 300,
    height: 200,
    viewport: { w: 1280, h: 720 },
  });
});

// Image pixels, the viewport CSS pixels a device action takes, and the
// geometry that links them, at three device pixel ratios. The viewport is
// the adapter default, 1280x720.
const COORDINATE_CASES = [
  // `full`, `roi` and `odd` are the image sizes of the whole viewport, of
  // GEO_ROI and of ODD_ROI at device scale; `origin` and `oddOrigin` are the
  // device pixels those two regions start at. `a`, `b` and `oddB` are the
  // image pixels of the centres of Geo A and Geo B in the three frames.
  // `oddLeft` and `oddRight` are the image pixels of the device pixels at
  // the left edge and at the last column of Geo B in the odd frame.
  { dpr: 1, full: [1280, 720], roi: [240, 360], origin: [780, 100], odd: [241, 241], oddOrigin: [781, 361], a: [840, 140], b: [160, 320], oddB: [159, 59], oddLeft: [119, 59], oddRight: [198, 59] },
  { dpr: 1.5, full: [1920, 1080], roi: [360, 540], origin: [1170, 150], odd: [362, 362], oddOrigin: [1172, 542], a: [1260, 210], b: [240, 480], oddB: [238, 88], oddLeft: [178, 88], oddRight: [297, 88] },
  { dpr: 2, full: [2560, 1440], roi: [480, 720], origin: [1560, 200], odd: [482, 482], oddOrigin: [1562, 722], a: [1680, 280], b: [320, 640], oddB: [318, 118], oddLeft: [238, 118], oddRight: [397, 118] },
  { dpr: 1.1, full: [1408, 792], roi: [264, 396], origin: [858, 110], odd: [265, 265], oddOrigin: [859, 397], a: [924, 154], b: [176, 352], oddB: [175, 65], oddLeft: [131, 65], oddRight: [218, 65] },
  { dpr: 1.25, full: [1600, 900], roi: [300, 450], origin: [975, 125], odd: [301, 301], oddOrigin: [976, 451], a: [1050, 175], b: [200, 400], oddB: [199, 74], oddLeft: [149, 74], oddRight: [248, 74] },
];
// The fixture places Geo A at 800,120 and Geo B at 900,400, both 80x40 CSS
// pixels, so their centres are (840, 140) and (940, 420).
const GEO_A = [800, 120, 80, 40];
const GEO_B = [900, 400, 80, 40];
const GEO_ROI = { x: 780, y: 100, width: 240, height: 360 };
// An odd origin and an odd size: at dpr 1.5 both fall between device pixels.
const ODD_ROI = { x: 781, y: 361, width: 241, height: 241 };
const VIEWPORT = { w: 1280, h: 720 };

// The contract formula (docs/COORDINATES.md), written out here so that the
// test shares no code with the adapter: image pixel px is device pixel
// origin_dev + px, and it goes to the CSS pixel that holds its centre,
// css = floor((origin_dev + px + 0.5) / k). The viewport is the only clamp:
// a frame whose last device pixel reaches past the last column converts to
// the last column.
function toViewport(geometry, px, py) {
  const k = geometry.scale === "device" ? geometry.dpr : 1;
  const x = Math.floor((geometry.origin_dev.x + Math.floor(px) + 0.5) / k);
  const y = Math.floor((geometry.origin_dev.y + Math.floor(py) + 0.5) / k);
  return { x: Math.min(x, geometry.viewport.w - 1), y: Math.min(y, geometry.viewport.h - 1) };
}

// The other direction: the device pixel under a viewport point, as an image
// pixel, kept inside the image.
function toImage(geometry, x, y) {
  const k = geometry.scale === "device" ? geometry.dpr : 1;
  const px = Math.floor(x * k) - geometry.origin_dev.x;
  const py = Math.floor(y * k) - geometry.origin_dev.y;
  return {
    x: Math.min(Math.max(px, 0), geometry.width - 1),
    y: Math.min(Math.max(py, 0), geometry.height - 1),
  };
}

// The size of a PNG image, read from its header.
function pngSize(bytes) {
  assert.equal(bytes.subarray(0, 4).toString("hex"), "89504e47");
  return [bytes.readUInt32BE(16), bytes.readUInt32BE(20)];
}

async function captureFrame(device, roi, scale) {
  const reply = await device.request("capture", { roi, scale, format: "png", quality: 90, caret: "initial" });
  assert.equal(reply.error, undefined, JSON.stringify(reply.error));
  // The image really has the size the reply reports.
  assert.deepEqual(pngSize(Buffer.from(reply.frame.bytes, "base64")), [reply.frame.w, reply.frame.h]);
  return reply;
}

for (const expected of COORDINATE_CASES) {
  const { dpr } = expected;
  test(`image pixels convert to viewport CSS pixels at device pixel ratio ${dpr}`, async () => {
    const device = await Adapter.start(["--device-scale-factor", String(dpr)]);
    try {
      // The scene reports the ratio the adapter was started with.
      const scene = await device.scene();
      assert.deepEqual([scene.viewport.w, scene.viewport.h], [VIEWPORT.w, VIEWPORT.h]);
      // A decimal ratio comes back as the single-precision value the browser
      // uses, so it is compared with a tolerance and reused as reported.
      assert.ok(Math.abs(scene.viewport.dpr - dpr) < 1e-6, `dpr ${scene.viewport.dpr}`);
      const reported = scene.viewport.dpr;

      // Image size = ROI x k, for both scales and both regions.
      const fullCss = await captureFrame(device, null, "css");
      const fullDevice = await captureFrame(device, null, "device");
      const roiCss = await captureFrame(device, GEO_ROI, "css");
      const roiDevice = await captureFrame(device, GEO_ROI, "device");
      assert.deepEqual([fullCss.frame.w, fullCss.frame.h], [1280, 720]);
      assert.deepEqual([fullDevice.frame.w, fullDevice.frame.h], expected.full);
      assert.deepEqual([roiCss.frame.w, roiCss.frame.h], [240, 360]);
      assert.deepEqual([roiDevice.frame.w, roiDevice.frame.h], expected.roi);

      // Every capture reports how its frame maps onto the viewport, and the
      // old fields are still there.
      assert.deepEqual(fullCss.geometry, {
        roi: { x: 0, y: 0, width: 1280, height: 720 },
        origin_dev: { x: 0, y: 0 },
        scale: "css",
        dpr: reported,
        width: 1280,
        height: 720,
        viewport: VIEWPORT,
      });
      assert.deepEqual(fullDevice.geometry, {
        roi: { x: 0, y: 0, width: 1280, height: 720 },
        origin_dev: { x: 0, y: 0 },
        scale: "device",
        dpr: reported,
        width: expected.full[0],
        height: expected.full[1],
        viewport: VIEWPORT,
      });
      assert.deepEqual(roiCss.geometry, {
        roi: GEO_ROI,
        origin_dev: { x: 780, y: 100 },
        scale: "css",
        dpr: reported,
        width: 240,
        height: 360,
        viewport: VIEWPORT,
      });
      assert.deepEqual(roiDevice.geometry, {
        roi: GEO_ROI,
        origin_dev: { x: expected.origin[0], y: expected.origin[1] },
        scale: "device",
        dpr: reported,
        width: expected.roi[0],
        height: expected.roi[1],
        viewport: VIEWPORT,
      });
      assert.equal(fullDevice.frame.format, "png");
      assert.ok(Number.isInteger(fullDevice.started_ns) && Number.isInteger(fullDevice.finished_ns));

      // Candidates are in viewport CSS pixels at every ratio.
      const listed = await device.request("candidates", { roi: null });
      assert.equal(listed.error, undefined, JSON.stringify(listed.error));
      const a = listed.items.find((item) => item.label === "Geo A");
      const b = listed.items.find((item) => item.label === "Geo B");
      assert.ok(a && b, "Geo A and Geo B are listed");
      assert.deepEqual([a.x, a.y, a.w, a.h], GEO_A);
      assert.deepEqual([b.x, b.y, b.w, b.h], GEO_B);
      // An roi limits the list without moving the boxes.
      const scoped = await device.request("candidates", { roi: GEO_ROI });
      const scopedB = scoped.items.find((item) => item.label === "Geo B");
      assert.ok(scoped.items.some((item) => item.label === "Geo A"));
      assert.deepEqual([scopedB.x, scopedB.y, scopedB.w, scopedB.h], GEO_B);

      // Whole viewport, device scale: the centre of Geo A is image pixel
      // (840 * dpr, 140 * dpr), which converts back to (840, 140).
      const imageA = { x: expected.a[0], y: expected.a[1] };
      const atA = toViewport(fullDevice.geometry, imageA.x, imageA.y);
      assert.deepEqual([atA.x, atA.y], [840, 140]);
      const clicksA = Number(await device.text("#geo-a-out"));
      applied(await device.actAt({ op: "click", at: atA }));
      assert.equal(Number(await device.text("#geo-a-out")), clicksA + 1);
      let pressedA = clicksA + 1;

      // The last device pixel of the frame is inside the viewport: its
      // centre, (w - 0.5) / k, lies in the last CSS pixel, and the device
      // takes that point.
      const edge = toViewport(fullDevice.geometry, fullDevice.frame.w - 1, fullDevice.frame.h - 1);
      assert.deepEqual([edge.x, edge.y], [1279, 719]);
      applied(await device.actAt({ op: "move", at: edge }));

      // The same image pixel taken for a CSS point misses the control as
      // soon as the ratio is not 1. At ratio 1 the two spaces coincide,
      // which is what hides the mistake on an ordinary display.
      if (dpr === 1) {
        applied(await device.actAt({ op: "click", at: imageA }));
        assert.equal(Number(await device.text("#geo-a-out")), clicksA + 2);
        pressedA = clicksA + 2;
      } else {
        assert.notDeepEqual(imageA, atA);
        const naive = await device.actAt({ op: "click", at: imageA });
        if (dpr === 2) {
          // (1680, 280) is not in the 1280x720 viewport at all.
          assert.equal(naive.status, "rejected");
          assert.equal(naive.code, "out_of_viewport");
        } else {
          // The image pixel is a viewport point, just not on the control.
          applied(naive);
        }
        assert.equal(
          Number(await device.text("#geo-a-out")),
          pressedA,
          "an unconverted image pixel must not press the control",
        );
      }

      // ROI, device scale: the centre of Geo B is image pixel
      // ((940 - 780) * dpr, (420 - 100) * dpr).
      const imageB = { x: expected.b[0], y: expected.b[1] };
      const atB = toViewport(roiDevice.geometry, imageB.x, imageB.y);
      assert.deepEqual([atB.x, atB.y], [940, 420]);
      const clicksB = Number(await device.text("#geo-b-out"));
      applied(await device.actAt({ op: "click", at: atB }));
      assert.equal(Number(await device.text("#geo-b-out")), clicksB + 1);
      // Unconverted, the image pixel of a cropped frame misses at every
      // ratio: the offset of the roi alone is enough.
      assert.notDeepEqual(imageB, atB);
      applied(await device.actAt({ op: "click", at: imageB }));
      assert.equal(
        Number(await device.text("#geo-b-out")),
        clicksB + 1,
        "an unconverted image pixel must not press the control",
      );

      // ROI, CSS scale: the centre of Geo A is image pixel (60, 40).
      const atCss = toViewport(roiCss.geometry, 60, 40);
      assert.deepEqual([atCss.x, atCss.y], [840, 140]);
      applied(await device.actAt({ op: "click", at: atCss }));
      assert.equal(Number(await device.text("#geo-a-out")), pressedA + 1);

      // `act.at` and the candidate boxes are the same space: the centre of
      // a candidate box, sent as it is, presses the control.
      applied(await device.actAt({ op: "click", at: { x: b.x + b.w / 2, y: b.y + b.h / 2 } }));
      assert.equal(Number(await device.text("#geo-b-out")), clicksB + 2);

      // The origin of a coordinate drag is in the same space as its
      // destination: both are converted from image pixels of the same
      // frame, and the pointer goes down on Geo A and comes up on Geo B.
      const dragBefore = (await device.json("#pointer-out")).buttons.length;
      const dragFrom = toViewport(fullDevice.geometry, expected.a[0], expected.a[1]);
      const dragTo = toViewport(
        fullDevice.geometry,
        expected.b[0] + expected.origin[0],
        expected.b[1] + expected.origin[1],
      );
      assert.deepEqual([dragFrom.x, dragFrom.y], [840, 140]);
      assert.deepEqual([dragTo.x, dragTo.y], [940, 420]);
      applied(await device.actAt({ op: "drag", from: dragFrom, at: dragTo }));
      assert.deepEqual(
        (await device.json("#pointer-out")).buttons
          .slice(dragBefore)
          .map(([type, id]) => [type, id]),
        [
          ["pointerdown", "geo-a"],
          ["pointerup", "geo-b"],
        ],
      );

      // An odd region: the frame snaps to the device pixel grid, so it
      // starts at device pixel round(781 * k), round(361 * k) and is
      // round(241 * k) pixels wide, which at dpr 1.5 is ceil(241 * 1.5).
      const oddDevice = await captureFrame(device, ODD_ROI, "device");
      assert.deepEqual([oddDevice.frame.w, oddDevice.frame.h], expected.odd);
      assert.deepEqual(oddDevice.geometry, {
        roi: ODD_ROI,
        origin_dev: { x: expected.oddOrigin[0], y: expected.oddOrigin[1] },
        scale: "device",
        dpr: reported,
        width: expected.odd[0],
        height: expected.odd[1],
        viewport: VIEWPORT,
      });
      // Its last device pixel converts into the viewport: one CSS pixel
      // past the roi when the ratio is 1.5, the last pixel of the roi
      // otherwise. The device takes that point.
      const oddEdge = toViewport(oddDevice.geometry, expected.odd[0] - 1, expected.odd[1] - 1);
      assert.deepEqual([oddEdge.x, oddEdge.y], dpr === 1.5 ? [1022, 602] : [1021, 601]);
      applied(await device.actAt({ op: "move", at: oddEdge }));
      // The centre of Geo B in that frame, converted back, presses it.
      const oddImage = toImage(oddDevice.geometry, 940, 420);
      assert.deepEqual([oddImage.x, oddImage.y], expected.oddB);
      const oddAt = toViewport(oddDevice.geometry, oddImage.x, oddImage.y);
      assert.deepEqual([oddAt.x, oddAt.y], [940, 420]);
      applied(await device.actAt({ op: "click", at: oddAt }));
      assert.equal(Number(await device.text("#geo-b-out")), clicksB + 3);
      // The device pixels at the left edge and at the last column of Geo B
      // in that frame convert to the first and the last CSS pixel of the
      // control. Both must press it: an origin one device pixel off would
      // move one of the two off the control.
      const oddLeft = toViewport(oddDevice.geometry, expected.oddLeft[0], expected.oddLeft[1]);
      const oddRight = toViewport(oddDevice.geometry, expected.oddRight[0], expected.oddRight[1]);
      assert.deepEqual([oddLeft.x, oddLeft.y], [900, 420]);
      assert.deepEqual([oddRight.x, oddRight.y], [979, 420]);
      applied(await device.actAt({ op: "click", at: oddLeft }));
      applied(await device.actAt({ op: "click", at: oddRight }));
      assert.equal(Number(await device.text("#geo-b-out")), clicksB + 5);
    } finally {
      await device.stop();
    }
  });
}

// A release must not wait behind the act that is holding the input. A long
// press keeps the key down while it sleeps; a release that arrives in that
// hold (a revoked Trigger, an aborted round) has to lift the key at once.
test("a DOM mutation emits a revision-only event without moving the scene epoch", async () => {
  const before = await adapter.scene();
  const toggle = await adapter.object("Toggle");
  applied(await adapter.actAt({ op: "click", object_id: toggle.object_id }));
  const event = await adapter.waitFor(
    (msg) =>
      msg.type === "event" &&
      msg.kind === "mutation" &&
      msg.epoch === before.epoch &&
      msg.revision > before.revision,
    "mutation event after a DOM change",
  );
  assert.ok(Number.isInteger(event.revision));
  const after = await adapter.scene();
  assert.equal(after.epoch, before.epoch, "a DOM change does not start a new generation");
  assert.ok(after.revision > before.revision);
});

test("a release during a long press lifts the key without waiting for the act", async () => {
  const device = await Adapter.start();
  try {
    const epoch = await device.epoch();
    const press = device.open("act", {
      op: "press",
      text: "Shift",
      hold_ms: 2500,
      epoch,
      ttl_ms: 60_000,
    });
    await device.until(async () => {
      const keys = await device.json("#keys-out");
      return keys.some((entry) => entry[0] === "keydown" && entry[1] === "Shift");
    }, "keydown recorded");
    const started = Date.now();
    const release = await device.request("release", { keys: ["Shift"], buttons: [] });
    assert.equal(release.error, undefined, JSON.stringify(release.error));
    assert.deepEqual(release.released, ["key:Shift"]);
    const elapsed = Date.now() - started;
    assert.ok(elapsed < 1200, `the release waited ${elapsed} ms behind the press hold`);
    await device.until(async () => {
      const keys = await device.json("#keys-out");
      return keys.some((entry) => entry[0] === "keyup" && entry[1] === "Shift");
    }, "keyup recorded");
    const keys = await device.json("#keys-out");
    const down = keys.find((entry) => entry[0] === "keydown" && entry[1] === "Shift");
    const up = keys.find((entry) => entry[0] === "keyup" && entry[1] === "Shift");
    assert.ok(up[2] - down[2] < 1500, `key was held ${up[2] - down[2]} ms after the release`);
    // The press act finishes after its (now empty) hold without pressing again.
    await press.reply;
    const after = await device.json("#keys-out");
    assert.equal(after.filter((entry) => entry[0] === "keydown").length, 1);
  } finally {
    await device.stop();
  }
});

// Explicit round-cleanup releases and estop used to race on the held sets:
// both could issue a keyup or one could falsely claim the other's release.
// Both arrival orders now share releaseChain, so exactly one path lifts and
// reports the key and the other sees it already released.
test("explicit release and estop share one physical keyup in both arrival orders", async () => {
  const races = [
    { name: "explicit first", explicitFirst: true },
    { name: "estop first", explicitFirst: false },
  ];
  for (const race of races) {
    for (let attempt = 0; attempt < 3; attempt++) {
      const device = await Adapter.start();
      try {
        const epoch = await device.epoch();
        applied(
          await device.request("act", {
            op: "hold_key",
            text: "Shift",
            epoch,
            ttl_ms: 60_000,
          }),
        );
        const reason = `release race ${race.name} ${attempt}`;
        let release;
        if (race.explicitFirst) {
          release = device.open("release", { keys: ["Shift"], buttons: [] });
          device.write(JSON.stringify({ type: "estop", reason }));
        } else {
          device.write(JSON.stringify({ type: "estop", reason }));
          release = device.open("release", { keys: ["Shift"], buttons: [] });
        }
        const log = await device.waitFor(
          (msg) => msg.type === "log" && msg.msg.startsWith(`estop (${reason}):`),
          `${race.name} estop log`,
        );
        const reply = await release.reply;
        assert.equal(reply.error, undefined, JSON.stringify(reply.error));
        const keys = await device.json("#keys-out");
        const keyups = keys.filter(([type, key]) => type === "keyup" && key === "Shift");
        assert.equal(
          keyups.length,
          1,
          `${race.name} attempt ${attempt}: the held key is physically lifted once: ${JSON.stringify(keys)}`,
        );
        if (race.explicitFirst) {
          assert.deepEqual(reply.released, ["key:Shift"], "the earlier explicit release owns the keyup");
          assert.match(log.msg, /released nothing$/, "estop must not claim a key the explicit release already lifted");
        } else {
          assert.deepEqual(reply.released, [], "explicit release sees the key already lifted by estop");
          assert.match(log.msg, /released key:Shift$/, "estop owns the keyup when it arrives first");
        }
      } finally {
        await device.stop();
      }
    }
  }
});

test("mixed held inputs split cleanup ownership without duplicate releases", async () => {
  for (const [part, keys, buttons, explicit, emergency] of [
    ["keys", ["Shift"], [], ["key:Shift"], "button:left"],
    ["buttons", [], ["left"], ["button:left"], "key:Shift"],
    ["estop first", ["Shift"], ["left"], [], "key:Shift, button:left"],
  ]) {
    const device = await Adapter.start();
    try {
      const item = await device.object("Click");
      applied(await device.actAt({ op: "move", object_id: item.object_id }));
      applied(await device.actAt({ op: "hold_key", text: "Shift" }));
      applied(await device.actAt({ op: "hold_button", text: "left" }));

      // Deliver both lines together. A partial release must leave the other
      // input for estop, even if the first physical up is still in flight.
      const slot = device.reserve();
      const release = JSON.stringify({ id: slot.id, type: "release", keys, buttons });
      const reason = `mixed ${part}`;
      const stop = JSON.stringify({ type: "estop", reason });
      device.write((part === "estop first" ? [stop, release] : [release, stop]).join("\n"));
      const [reply, log] = await Promise.all([
        slot.reply,
        device.waitFor(
          (msg) => msg.type === "log" && msg.msg.startsWith(`estop (${reason}):`),
          reason,
        ),
      ]);
      assert.equal(reply.error, undefined);
      assert.deepEqual(reply.released, explicit, part);
      assert.equal(log.msg, `estop (${reason}): released ${emergency}`);
      const retry = await device.request("release", { keys: ["Shift"], buttons: ["left"] });
      assert.deepEqual(retry.released, [], "no second owner after both releases");
      const shifts = (await device.json("#keys-out")).filter(([, key]) => key === "Shift");
      assert.deepEqual(shifts.map(([type]) => type), ["keydown", "keyup"], part);
      const pointer = await device.json("#pointer-out");
      assert.deepEqual(pointer.buttons.map(([type]) => type), ["pointerdown", "pointerup"], part);
    } finally {
      await device.stop();
    }
  }
});

// A graceful exit lifts held keys before closing the page.
test("shutdown releases a held key before the browser is closed", async () => {
  const device = await Adapter.start();
  try {
    const epoch = await device.epoch();
    applied(await device.request("act", { op: "hold_key", text: "Shift", epoch, ttl_ms: 60_000 }));
    const bye = device.open("bye");
    await device.waitFor(
      (msg) => msg.type === "event" && msg.kind === "console" && msg.text === "fixture-keyup:Shift",
      "keyup console event during shutdown",
    );
    const response = await bye.reply;
    assert.equal(response.type, "bye");
    const exited = await withTimeout(device.exited, "adapter exit", 15_000);
    assert.equal(exited.code, 0);
  } finally {
    if (device.child.exitCode === null) await device.stop();
  }
});

// R2 B1: a same-URL reload is a new document even though URL, title, viewport
// and DOM text are identical. It must advance epoch/revision; an old effect
// carrying the previous epoch is refused and the new document stays untouched.
test("a same-URL main-frame reload starts a new epoch and rejects the old act", async () => {
  const device = await Adapter.start([], RELOAD_FIXTURE);
  try {
    const before = await device.scene();
    applied(
      await device.request("act", {
        op: "click",
        at: { x: 100, y: 50 },
        epoch: before.epoch,
        revision: before.revision,
        ttl_ms: 15_000,
      }),
    );
    const navigation = await device.waitFor(
      (msg) =>
        msg.type === "event" &&
        msg.kind === "navigation" &&
        msg.url === before.url &&
        msg.epoch > before.epoch,
      "reloaded navigation event with a new epoch",
    );
    assert.ok(navigation.revision > before.revision, "reload advances revision too");
    const immediate = await device.scene();
    assert.ok(immediate.epoch > before.epoch, "the new document has a new epoch");
    assert.ok(immediate.revision > before.revision);
    assert.equal(immediate.url, before.url, "the URL is intentionally unchanged");
    assert.equal(immediate.title, before.title);

    const stale = await device.request("act", {
      op: "click",
      at: { x: 100, y: 240 },
      epoch: before.epoch,
      revision: before.revision,
      ttl_ms: 15_000,
    });
    assert.equal(stale.status, "rejected");
    assert.equal(stale.code, "epoch_mismatch");
    assert.equal(await device.text("#status"), "initial", "no click reached the reloaded document");
  } finally {
    await device.stop();
  }
});

// R2 U1: a hostile page replaces window.setTimeout before the first mutation.
// The in-page observer captured the native timer and signal binding at document
// start, so the mutation is still reported and the adapter refuses an act that
// carries the old host-planned revision.
test("mutation telemetry survives a page that replaces setTimeout and the adapter rejects a stale revision", async () => {
  const device = await Adapter.start([], MUTATOR_FIXTURE);
  try {
    await new Promise((resolve) => setTimeout(resolve, 300));
    const before = await device.scene();
    applied(
      await device.request("act", {
        op: "click",
        at: { x: 100, y: 50 },
        epoch: before.epoch,
        revision: before.revision,
        ttl_ms: 15_000,
      }),
    );
    const mutation = await device.waitFor(
      (msg) =>
        msg.type === "event" &&
        msg.kind === "mutation" &&
        msg.epoch === before.epoch &&
        msg.revision > before.revision,
      "mutation event after the click",
    );
    assert.ok(mutation.revision > before.revision);
    const after = await device.scene();
    assert.equal(after.epoch, before.epoch, "a DOM mutation keeps the epoch");
    assert.ok(after.revision > before.revision, "the revision moved despite page setTimeout=noop");
    assert.equal(await device.text("#state"), "after-mutation");

    const stale = await device.request("act", {
      op: "click",
      at: { x: 100, y: 50 },
      epoch: before.epoch,
      revision: before.revision,
      ttl_ms: 15_000,
    });
    assert.equal(stale.status, "rejected");
    assert.equal(stale.code, "revision_mismatch");

    applied(
      await device.request("act", {
        op: "click",
        at: { x: 100, y: 50 },
        epoch: after.epoch,
        revision: after.revision,
        ttl_ms: 15_000,
      }),
    );
  } finally {
    await device.stop();
  }
});
