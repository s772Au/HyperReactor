// End-to-end tests of browser/firefox-adapter.mjs against the controlled local
// fixture in real headless Playwright Firefox. Nothing here touches the
// network beyond ephemeral 127.0.0.1 test servers. Every adapter process, test
// server and temporary Playwright profile this file starts is stopped in a
// `t.after`/`finally` hook; in the file-level `after` hook, new temporary
// profiles are asserted gone and (on Windows, where tasklist can list
// firefox.exe) any firefox.exe PID that was not present before this run is an
// assertion failure, not just a wait with a timeout.
//
// The suite hard-requires the Playwright Firefox build installed by
// `npx playwright install firefox` (or already present in the Playwright
// browser cache). Without it `firefox.launch` fails in the `before` hook and
// the whole run errors out; there are no skip/todo guards.
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { execFile, spawn, spawnSync } from "node:child_process";
import { createInterface } from "node:readline";
import { fileURLToPath, pathToFileURL } from "node:url";
import { dirname, join } from "node:path";
import { mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import http from "node:http";
import { inflateSync } from "node:zlib";
import { firefox } from "playwright-core";

const ADAPTER = fileURLToPath(new URL("./firefox-adapter.mjs", import.meta.url));
const FIXTURE_PATH = fileURLToPath(new URL("./firefox-fixture.html", import.meta.url));
const FIXTURE = pathToFileURL(FIXTURE_PATH).href;
const BROWSER_DIR = dirname(FIXTURE_PATH);
const PROTOCOL = "hyperreactor-adapter/1";
const PATIENCE_MS = 45_000;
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
const EVENTS = ["scene", "dialog", "console", "user_input", "navigation", "mutation"];
const EVAL_PROPS = [
  "tagName", "id", "className", "innerText", "textContent", "value", "checked", "disabled", "hidden",
  "href", "src", "type", "name", "placeholder", "role", "ariaLabel", "title", "visible", "rect",
];
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function withTimeout(promise, label, ms = PATIENCE_MS) {
  let timer;
  const guard = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label} timed out after ${ms} ms`)), ms);
  });
  return Promise.race([promise, guard]).finally(() => clearTimeout(timer));
}

// Firefox processes the operating system lists, or null when that cannot be
// determined. Used only to wait for the browsers this file started.
function firefoxPids() {
  if (process.platform !== "win32") return Promise.resolve(null);
  return new Promise((resolve) => {
    execFile("tasklist", ["/FI", "IMAGENAME eq firefox.exe", "/FO", "CSV", "/NH"], { windowsHide: true }, (error, stdout) => {
      if (error) return resolve(null);
      const pids = new Set();
      for (const line of stdout.split(/\r?\n/)) {
        const match = /^"[^"]*","(\d+)"/.exec(line.trim());
        if (match) pids.add(Number(match[1]));
      }
      resolve(pids);
    });
  });
}
const BROWSER_BEFORE = await firefoxPids();

// Wait for the Firefox processes started by this run to leave, then return the
// PIDs that are still alive (empty when all are gone). On platforms where the
// OS process list cannot be read this returns an empty list; the temporary
// profile assertion below still runs there. The callers assert the result.
async function leftoverFirefoxPids() {
  if (!BROWSER_BEFORE) return [];
  const deadline = Date.now() + 60_000;
  for (;;) {
    const now = await firefoxPids();
    if (!now) return [];
    const left = [...now].filter((pid) => !BROWSER_BEFORE.has(pid));
    if (left.length === 0) return [];
    if (Date.now() >= deadline) return left;
    await delay(250);
  }
}

// Temporary Playwright Firefox profiles live under the OS temp directory;
// every new one created by this test run must be gone afterwards.
const PROFILE_PREFIX = "playwright_firefoxdev_profile-";
const profileDirs = () => {
  try {
    return new Set(readdirSync(tmpdir()).filter((name) => name.startsWith(PROFILE_PREFIX)));
  } catch (error) {
    return new Set();
  }
};
const PROFILES_BEFORE = profileDirs();

function checkReceipt(msg) {
  if (msg.error) return;
  if (msg.type !== "act" && msg.type !== "capture") return;
  assert.ok(Number.isInteger(msg.started_ns) && Number.isInteger(msg.finished_ns), `timestamps must be integers: ${JSON.stringify(msg)}`);
  assert.ok(msg.started_ns > 0, `timestamps must be clock readings: ${JSON.stringify(msg)}`);
  assert.ok(msg.finished_ns >= msg.started_ns, `finished before started: ${JSON.stringify(msg)}`);
}
const applied = (reply) => {
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.equal(reply.status, "applied", JSON.stringify(reply));
  return reply;
};
const rejected = (reply, code) => {
  assert.equal(reply.error, undefined, JSON.stringify(reply));
  assert.equal(reply.status, "rejected", JSON.stringify(reply));
  assert.equal(reply.code, code, JSON.stringify(reply));
  return reply;
};

class Adapter {
  static async start(extra = [], url = FIXTURE, { allowRoot = true } = {}) {
    const args = [ADAPTER, "--url", url, "--headless", "--channel", "firefox", ...(allowRoot ? ["--allow-root", BROWSER_DIR] : []), ...extra];
    const child = spawn(process.execPath, args, { stdio: ["pipe", "pipe", "pipe"] });
    const adapter = new Adapter(child);
    try {
      await adapter.hello();
      return adapter;
    } catch (error) {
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
    this.exit = null;
    this.exited = new Promise((resolve) =>
      child.once("exit", (code, signal) => {
        this.exit = { code, signal };
        resolve(this.exit);
      }),
    );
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
        pending(msg);
      } else {
        this.messages.push(msg);
      }
    });
  }

  write(line) {
    this.child.stdin.write(line + "\n");
  }
  mark() {
    return this.messages.length;
  }
  open(type, fields = {}) {
    const slot = this.reserve();
    this.write(JSON.stringify({ id: slot.id, type, ...fields }));
    return slot;
  }
  reserve() {
    const id = this.nextId++;
    const reply = withTimeout(
      new Promise((resolve) => this.pending.set(id, resolve)),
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
    return this.request("act", { ttl_ms: 20_000, ...fields, epoch: await this.epoch() });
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
  async center(selector) {
    const [match] = await this.evalValue(selector, ["rect"]);
    assert.ok(match, `${selector} not found`);
    return { x: match.rect.x + match.rect.w / 2, y: match.rect.y + match.rect.h / 2 };
  }
  async candidates(roi = null) {
    let reply;
    for (let attempt = 0; attempt < 8; attempt += 1) {
      reply = await this.request("candidates", { roi });
      if (reply.error?.code !== "scene_changed") break;
      await delay(60);
    }
    assert.equal(reply.error, undefined, JSON.stringify(reply.error));
    return reply;
  }
  async object(label) {
    const reply = await this.candidates(null);
    const item = reply.items.find((candidate) => candidate.label === label);
    assert.ok(item, `no candidate labelled ${label}`);
    return item;
  }
  waitFor(predicate, label, from = 0, ms = 15_000) {
    return withTimeout(
      (async () => {
        for (;;) {
          const found = this.messages.slice(from).find(predicate);
          if (found) return found;
          await delay(10);
        }
      })(),
      label,
      ms,
    );
  }
  async waitForExit(label = "adapter exit", ms = 20_000) {
    if (this.exit) return this.exit;
    return withTimeout(this.exited, label, ms);
  }
  async stop() {
    if (this.exit) return this.exit;
    const bye = this.open("bye");
    await withTimeout(bye.reply, "bye reply", 10_000).catch(() => {});
    const exit = await withTimeout(this.exited, "adapter exit", 20_000).catch(() => {
      this.child.kill();
      return null;
    });
    return exit;
  }
}

// Wait until two consecutive scene reads agree. Mutation debounce (50 ms) can
// move revision shortly after the last DOM write; tests that rely on an exact
// revision or on "nothing moved" take a quiet snapshot first.
async function stableScene(adapter, quietMs = 140, timeoutMs = 6000) {
  const deadline = Date.now() + timeoutMs;
  let previous = await adapter.scene();
  for (;;) {
    await delay(quietMs);
    const next = await adapter.scene();
    if (next.epoch === previous.epoch && next.revision === previous.revision) return next;
    previous = next;
    if (Date.now() >= deadline) return next;
  }
}

async function newAdapter(t, extra = [], url = FIXTURE, options = {}) {
  const adapter = await Adapter.start(extra, url, options);
  t.after(async () => { await adapter.stop(); });
  return adapter;
}

// ------------------------------------------------------------- PNG/JPEG decode
function decodePng(bytes) {
  assert.equal(bytes[0], 0x89);
  assert.equal(bytes.toString("ascii", 1, 4), "PNG");
  let offset = 8;
  let width = 0, height = 0, bitDepth = 0, colorType = 0, interlace = 0;
  const idat = [];
  while (offset + 8 <= bytes.length) {
    const length = bytes.readUInt32BE(offset);
    const type = bytes.toString("ascii", offset + 4, offset + 8);
    const data = bytes.subarray(offset + 8, offset + 8 + length);
    if (type === "IHDR") {
      width = data.readUInt32BE(0);
      height = data.readUInt32BE(4);
      bitDepth = data[8];
      colorType = data[9];
      interlace = data[12];
    } else if (type === "IDAT") {
      idat.push(data);
    } else if (type === "IEND") {
      break;
    }
    offset += 12 + length;
  }
  assert.equal(bitDepth, 8, "test decoder expects 8-bit PNG");
  assert.equal(interlace, 0, "test decoder expects non-interlaced PNG");
  const channels = colorType === 6 ? 4 : colorType === 2 ? 3 : colorType === 0 ? 1 : colorType === 4 ? 2 : 0;
  assert.ok(channels, `unsupported PNG color type ${colorType}`);
  const raw = inflateSync(Buffer.concat(idat));
  const stride = width * channels;
  const out = Buffer.alloc(height * stride);
  let pos = 0;
  for (let y = 0; y < height; y += 1) {
    const filter = raw[pos++];
    const row = y * stride;
    for (let x = 0; x < stride; x += 1) {
      const value = raw[pos++];
      const left = x >= channels ? out[row + x - channels] : 0;
      const up = y > 0 ? out[row - stride + x] : 0;
      const upLeft = y > 0 && x >= channels ? out[row - stride + x - channels] : 0;
      let decoded;
      if (filter === 0) decoded = value;
      else if (filter === 1) decoded = (value + left) & 0xff;
      else if (filter === 2) decoded = (value + up) & 0xff;
      else if (filter === 3) decoded = (value + ((left + up) >> 1)) & 0xff;
      else if (filter === 4) {
        const p = left + up - upLeft;
        const pa = Math.abs(p - left), pb = Math.abs(p - up), pc = Math.abs(p - upLeft);
        const predictor = pa <= pb && pa <= pc ? left : pb <= pc ? up : upLeft;
        decoded = (value + predictor) & 0xff;
      } else {
        throw new Error(`unsupported PNG filter ${filter}`);
      }
      out[row + x] = decoded;
    }
  }
  return {
    width,
    height,
    pixel(x, y) {
      assert.ok(x >= 0 && x < width && y >= 0 && y < height, `pixel ${x},${y} outside ${width}x${height}`);
      const at = y * stride + x * channels;
      return [out[at], out[at + 1], out[at + 2]];
    },
  };
}
function near(actual, expected, tolerance = 8) {
  for (let i = 0; i < 3; i += 1) {
    assert.ok(Math.abs(actual[i] - expected[i]) <= tolerance, `expected ~${expected} got ${actual}`);
  }
}
function imageHeader(bytes) {
  if (bytes[0] === 0x89 && bytes[1] === 0x50) {
    return { format: "png", width: bytes.readUInt32BE(16), height: bytes.readUInt32BE(20) };
  }
  if (bytes[0] === 0xff && bytes[1] === 0xd8) {
    let offset = 2;
    while (offset + 9 < bytes.length) {
      if (bytes[offset] !== 0xff) { offset += 1; continue; }
      const marker = bytes[offset + 1];
      if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
        return { format: "jpeg", height: bytes.readUInt16BE(offset + 5), width: bytes.readUInt16BE(offset + 7) };
      }
      offset += 2 + bytes.readUInt16BE(offset + 2);
    }
  }
  throw new Error("unrecognised image header");
}

// A tiny raw HTTP helper: allowed and disallowed local origins on loopback.
async function listen(handler) {
  const server = http.createServer(handler);
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  return { server, port, origin: `http://127.0.0.1:${port}`, close: () => new Promise((resolve) => server.close(resolve)) };
}
function rawSpawn(args) {
  const child = spawn(process.execPath, [ADAPTER, ...args], { stdio: ["pipe", "pipe", "pipe"] });
  const messages = [];
  let stderr = "";
  child.stderr.on("data", (chunk) => { stderr += chunk; });
  child.stdin.on("error", () => {});
  createInterface({ input: child.stdout }).on("line", (line) => {
    try { messages.push(JSON.parse(line)); } catch (error) { messages.push({ type: "unparsed", line }); }
  });
  const exited = new Promise((resolve) => child.once("exit", (code, signal) => resolve({ code, signal })));
  return { child, messages, exited, stderr: () => stderr };
}
async function waitIn(predicate, label, ms = 15_000) {
  const deadline = Date.now() + ms;
  for (;;) {
    if (predicate()) return true;
    if (Date.now() >= deadline) return false;
    await delay(15);
  }
}

let mainAdapter = null;
before(async () => {
  mainAdapter = await Adapter.start([], FIXTURE);
});
after(async () => {
  if (mainAdapter) await mainAdapter.stop().catch(() => {});
  // Firefox processes started by this test run must be gone, not merely waited for.
  const leftBrowsers = await leftoverFirefoxPids();
  assert.deepEqual(leftBrowsers, [], "Firefox processes started by this test are still running");
  // Every temporary Playwright Firefox profile created by this run must be gone.
  const deadline = Date.now() + 15_000;
  let left = [];
  for (;;) {
    left = [...profileDirs()].filter((name) => !PROFILES_BEFORE.has(name));
    if (left.length === 0 || Date.now() >= deadline) break;
    await delay(150);
  }
  assert.deepEqual(left, [], "temporary Playwright Firefox profiles were left behind");
});

async function capturePng(adapter, fields = {}) {
  const reply = await adapter.request("capture", { format: "png", ...fields });
  assert.equal(reply.error, undefined, `capture: ${JSON.stringify(reply.error)}`);
  const bytes = Buffer.from(reply.frame.bytes, "base64");
  const image = decodePng(bytes);
  assert.equal(reply.frame.w, image.width);
  assert.equal(reply.frame.h, image.height);
  assert.equal(reply.geometry.width, image.width);
  assert.equal(reply.geometry.height, image.height);
  return { reply, image, bytes };
}

async function waitForKey(adapter, type, key, present = true, ms = 10_000) {
  const deadline = Date.now() + ms;
  for (;;) {
    const keys = await adapter.json("#keys-out");
    const found = keys.some((entry) => entry[0] === type && entry[1] === key);
    if (found === present) return keys;
    if (Date.now() >= deadline) assert.fail(`key ${type} ${key} was not ${present ? "seen" : "gone"}`);
    await delay(15);
  }
}

// ---------------------------------------------------------------- protocol

test("hello reports the running Firefox engine and honest caps", async () => {
  const reply = await mainAdapter.request("hello", { protocol: PROTOCOL, clock_ns: Number(process.hrtime.bigint()) });
  assert.equal(reply.type, "hello");
  assert.ok(Number.isInteger(reply.clock_ns) && reply.clock_ns > 0);
  const caps = reply.caps;
  assert.equal(caps.device, "browser");
  assert.equal(caps.version, "1.0.0");
  assert.equal(caps.protocol, PROTOCOL);
  assert.equal(caps.engine.channel, "firefox");
  // Independently launch the same installed Firefox and compare what it says
  // about itself with what the adapter reported from its own live browser.
  const probe = await firefox.launch({ headless: true });
  let version = "";
  let ua = "";
  try {
    version = probe.version();
    const probePage = await probe.newPage();
    ua = await probePage.evaluate(() => navigator.userAgent);
  } finally {
    await probe.close();
  }
  assert.match(version, /^\d+(\.\d+)+$/);
  assert.equal(caps.engine.version, version, "engine.version must be the real Firefox version");
  assert.equal(caps.engine.product, `Firefox/${version}`, "engine.product must name the real Firefox product");
  assert.equal(/Firefox\/([0-9A-Za-z._-]+)/.exec(ua)?.[1], version);
  assert.deepEqual(caps.ops, OPS);
  assert.deepEqual(caps.formats, ["jpeg", "png"]);
  assert.deepEqual(caps.scales, ["css", "device"]);
  assert.deepEqual(caps.events, EVENTS);
  assert.deepEqual(caps.eval_props, EVAL_PROPS);
  assert.deepEqual(caps.limits, { candidates: 128, eval_matches: 64 });
});

test("scene reports url, title, focus, visibility, viewport, epoch and revision", async () => {
  const s = await mainAdapter.scene();
  assert.equal(s.type, "scene");
  assert.equal(s.url, FIXTURE);
  assert.equal(s.title, "HyperReactor Firefox fixture");
  assert.equal(s.foreground, true);
  assert.equal(s.visible, true);
  assert.deepEqual(s.viewport, { w: 1280, h: 720, dpr: 1 });
  assert.ok(Number.isInteger(s.epoch) && s.epoch >= 1);
  assert.ok(Number.isInteger(s.revision) && s.revision >= 1);
  // the in-page reading agrees with Playwright's own view of the main frame
  const [title] = await mainAdapter.evalValue("title", ["textContent"]);
  assert.equal(title.textContent, s.title);
});

test("eval is a restricted DOM query and candidates list actionable controls in CSS viewport pixels", async () => {
  const [out] = await mainAdapter.evalValue("#click-out", ["tagName", "id", "textContent", "visible", "rect"]);
  assert.equal(out.tagName, "output");
  assert.equal(out.id, "click-out");
  assert.match(out.textContent, /^\d+$/);
  assert.equal(out.visible, true);
  assert.ok(out.rect.w > 0 && out.rect.h > 0);
  const missing = await mainAdapter.request("eval", { expr: "#nope", args: ["id"] });
  assert.deepEqual(missing.value, []);
  const forbidden = await mainAdapter.request("eval", { expr: "button", args: ["ownerDocument"] });
  assert.equal(forbidden.error.code, "invalid_request");
  const badSelector = await mainAdapter.request("eval", { expr: "button[", args: [] });
  assert.equal(badSelector.error.code, "invalid_request");
  const noExpr = await mainAdapter.request("eval", { args: ["id"] });
  assert.equal(noExpr.error.code, "invalid_request");

  const scene = await mainAdapter.scene();
  const listing = await mainAdapter.candidates(null);
  assert.equal(listing.type, "candidates");
  assert.equal(listing.epoch, scene.epoch);
  assert.ok(listing.revision >= scene.revision);
  assert.ok(Number.isInteger(listing.captured_ns) && listing.captured_ns > 0);
  assert.deepEqual(listing.viewport, { w: 1280, h: 720, dpr: 1 });
  assert.deepEqual(listing.roi, { x: 0, y: 0, width: 1280, height: 720 });
  assert.ok(listing.items.length >= 15 && listing.items.length <= 128);
  for (const item of listing.items) {
    assert.ok(Number.isInteger(item.object_id) && item.object_id > 0);
    assert.ok(["button", "field", "control"].includes(item.kind));
    assert.equal(typeof item.label, "string");
    assert.equal(typeof item.selected, "boolean");
    assert.equal(item.generation, listing.epoch);
    assert.ok(item.x >= 0 && item.y >= 0 && item.x + item.w <= 1280 && item.y + item.h <= 720, JSON.stringify(item));
  }
  const click = listing.items.find((item) => item.label === "Click");
  const dragSource = listing.items.find((item) => item.label === "Drag source");
  const field = listing.items.find((item) => item.label === "Type here");
  const toggle = listing.items.find((item) => item.label === "Toggle");
  assert.equal(click.kind, "button");
  assert.equal(field.kind, "field");
  assert.equal(dragSource.kind, "control");
  assert.equal(toggle.selected, false);
  // Candidate boxes are absolute viewport CSS pixels, matching the element rect.
  const [rect] = await mainAdapter.evalValue("#click", ["rect"]);
  assert.ok(Math.abs(click.x - Math.round(rect.rect.x)) <= 1);
  assert.ok(Math.abs(click.y - Math.round(rect.rect.y)) <= 1);
  assert.ok(Math.abs(click.w - Math.round(rect.rect.w)) <= 1);
  // Stable ids within the same document.
  const again = await mainAdapter.candidates(null);
  assert.equal(again.items.find((item) => item.label === "Click").object_id, click.object_id);
  // ROI: every returned box lies wholly inside the requested rectangle.
  const strip = await mainAdapter.candidates({ x: 200, y: 100, width: 400, height: 110 });
  assert.deepEqual(strip.roi, { x: 200, y: 100, width: 400, height: 110 });
  assert.ok(strip.items.length > 0);
  for (const item of strip.items) {
    assert.ok(item.x >= 200 && item.y >= 100 && item.x + item.w <= 600 && item.y + item.h <= 210, JSON.stringify(item));
  }
  assert.ok(strip.items.some((item) => item.label === "Click"));
  assert.ok(!strip.items.some((item) => item.label === "Drag source"));
  const fractional = await mainAdapter.request("candidates", { roi: { x: 0, y: 0, width: 10.5, height: 10 } });
  assert.equal(fractional.error.code, "invalid_request");
  const outside = await mainAdapter.request("candidates", { roi: { x: 1270, y: 0, width: 20, height: 10 } });
  assert.equal(outside.error.code, "roi_outside_viewport");
});

// ------------------------------------------------------------------- acts

test("click, dblclick, hover, virtual_click and focus are applied and observable", async () => {
  const a = mainAdapter;
  const clickBefore = Number(await a.text("#click-out"));
  applied(await a.actAt({ op: "click", at: await a.center("#click") }));
  assert.equal(Number(await a.text("#click-out")), clickBefore + 1);
  const dblBefore = Number(await a.text("#dblclick-out"));
  applied(await a.actAt({ op: "dblclick", at: await a.center("#dblclick") }));
  assert.equal(Number(await a.text("#dblclick-out")), dblBefore + 1);
  const hoverBefore = Number(await a.text("#hover-out"));
  const hoverObj = await a.object("Hover");
  applied(await a.actAt({ op: "hover", object_id: hoverObj.object_id }));
  assert.equal(Number(await a.text("#hover-out")), hoverBefore + 1);
  const virtualBefore = await a.json("#virtual-out");
  applied(await a.actAt({ op: "virtual_click", at: await a.center("#virtual") }));
  const virtualAfter = await a.json("#virtual-out");
  assert.equal(virtualAfter.count, virtualBefore.count + 1);
  assert.equal(virtualAfter.trusted, false);
  const focus = applied(await a.actAt({ op: "focus", window: 7 }));
  assert.match(focus.detail, /window 7/);
  const focusRestore = applied(await a.actAt({ op: "focus", restore: true }));
  assert.match(focusRestore.detail, /window: none/);
  assert.match(focusRestore.detail, /restore: no other page/);
  // Button count=2 and an occluded target check.
  const clickBefore2 = Number(await a.text("#click-out"));
  applied(await a.actAt({ op: "click", at: await a.center("#click"), count: 2, hold_ms: 5 }));
  assert.equal(Number(await a.text("#click-out")), clickBefore2 + 2);
});

test("press, key_down, key_up, hold_key and hold_button match the held state", async () => {
  const a = mainAdapter;
  applied(await a.actAt({ op: "press", text: "a", hold_ms: 10 }));
  let keys = await a.json("#keys-out");
  assert.deepEqual(keys.slice(-2), [["keydown", "a"], ["keyup", "a"]]);
  applied(await a.actAt({ op: "key_down", text: "b" }));
  keys = await a.json("#keys-out");
  assert.deepEqual(keys.at(-1), ["keydown", "b"]);
  applied(await a.actAt({ op: "key_up", text: "b" }));
  keys = await a.json("#keys-out");
  assert.deepEqual(keys.at(-1), ["keyup", "b"]);
  rejected(await a.actAt({ op: "key_up", text: "b" }), "not_pressed");
  applied(await a.actAt({ op: "hold_key", text: "c" }));
  keys = await a.json("#keys-out");
  assert.deepEqual(keys.at(-1), ["keydown", "c"]);
  let rel = await a.request("release", { keys: ["c"] });
  assert.equal(rel.type, "release");
  assert.deepEqual(rel.released, ["key:c"]);
  keys = await a.json("#keys-out");
  assert.deepEqual(keys.at(-1), ["keyup", "c"]);
  assert.deepEqual((await a.request("release", { keys: ["c"] })).released, []);
  applied(await a.actAt({ op: "hold_key", text: "d" }));
  assert.deepEqual((await a.request("release", { keys: [] })).released, []);
  rel = await a.request("release", { keys: null });
  assert.deepEqual(rel.released, ["key:d"]);
  applied(await a.actAt({ op: "hold_button", text: "left" }));
  assert.deepEqual((await a.json("#pointer-out")).buttons, [0]);
  rel = await a.request("release", { buttons: ["left"] });
  assert.deepEqual(rel.released, ["button:left"]);
  assert.deepEqual((await a.json("#pointer-out")).buttons, []);
  assert.deepEqual((await a.request("release", {})).released, []);
  rejected(await a.actAt({ op: "hold_button", text: "thumb" }), "invalid_request");
  rejected(await a.actAt({ op: "press", text: "" }), "invalid_request");
});

test("fill, scroll and move/restore are applied and observable", async () => {
  const a = mainAdapter;
  const field = await a.object("Type here");
  const clickObj = await a.object("Click");
  applied(await a.actAt({ op: "fill", object_id: field.object_id, text: "hello firefox" }));
  assert.equal(await a.text("#field-out"), "hello firefox");
  assert.equal((await a.evalValue("#field", ["value"]))[0].value, "hello firefox");
  applied(await a.actAt({ op: "fill", object_id: field.object_id, text: "" }));
  assert.equal(await a.text("#field-out"), "");
  rejected(await a.actAt({ op: "fill", object_id: clickObj.object_id, text: "x" }), "not_fillable");
  const scrollBefore = await a.json("#scroll-out");
  applied(await a.actAt({ op: "scroll", at: await a.center("#scroll-area"), text: "12,90" }));
  await delay(120);
  const scrollAfter = await a.json("#scroll-out");
  assert.equal(scrollAfter.deltaX, 12);
  assert.equal(scrollAfter.deltaY, 90);
  applied(await a.actAt({ op: "move", at: { x: 300, y: 520 } }));
  let pointer = await a.json("#pointer-out");
  assert.equal(pointer.x, 300);
  assert.equal(pointer.y, 520);
  const restored = applied(await a.actAt({ op: "move", at: { x: 420, y: 520 }, restore: true }));
  assert.match(restored.detail, /pointer restored to 300,520/);
  pointer = await a.json("#pointer-out");
  assert.equal(pointer.x, 300);
  assert.equal(pointer.y, 520);
  rejected(await a.actAt({ op: "move", at: { x: 1280, y: 10 } }), "out_of_viewport");
  rejected(await a.actAt({ op: "scroll", at: { x: 100, y: 100 }, text: "10" }), "invalid_request");
});

test("drag applied: step count, pointerdown/up targets and the destination are observed", async () => {
  const a = mainAdapter;
  const source = await a.center("#drag-source");
  const dest = await a.center("#drop-zone");
  const steps = Math.min(24, Math.max(1, Math.ceil(Math.hypot(dest.x - source.x, dest.y - source.y) / 16)));
  assert.equal(steps, 8);
  const before = await a.json("#drag-out");
  const reply = applied(await a.actAt({ op: "drag", from: source, at: dest, button: "left", hold_ms: 0 }));
  assert.equal(reply.detail, "");
  const after = await a.json("#drag-out");
  assert.equal(after.downs.length, before.downs.length + 1);
  assert.deepEqual(after.downs.at(-1).slice(0, 1), ["drag-source"]);
  assert.equal(after.ups.length, before.ups.length + 1);
  const up = after.ups.at(-1);
  assert.equal(up[3], "drop-zone");
  assert.equal(up[2], 0, "the pointerup must carry no held buttons");
  assert.ok(Math.abs(up[0] - dest.x) <= 1 && Math.abs(up[1] - dest.y) <= 1);
  assert.equal(after.moves - before.moves, steps, "one held pointer move per drag step");
  assert.deepEqual((await a.json("#pointer-out")).buttons, []);
  assert.deepEqual((await a.request("release", {})).released, []);
  // Object origin wins over `from` and the receipt says so.
  const sourceObj = await a.object("Drag source");
  const before2 = await a.json("#drag-out");
  const reply2 = applied(await a.actAt({ op: "drag", object_id: sourceObj.object_id, from: { x: 10, y: 10 }, at: dest, button: "left" }));
  assert.match(reply2.detail, /from ignored: object_id is the origin/);
  const after2 = await a.json("#drag-out");
  assert.equal(after2.downs.length, before2.downs.length + 1);
  assert.equal(after2.downs.at(-1)[0], "drag-source");
  assert.equal(after2.ups.at(-1)[3], "drop-zone");
});

test("drag request validation rejects before touching the device", async () => {
  const a = mainAdapter;
  const source = await a.center("#drag-source");
  const dest = await a.center("#drop-zone");
  const sourceObj = await a.object("Drag source");
  const pointerBefore = await a.json("#pointer-out");
  const dragBefore = await a.json("#drag-out");
  const cases = [
    [{ at: dest }, "invalid_request"],
    [{ from: source }, "invalid_request"],
    [{ from: source, at: source }, "invalid_request"],
    [{ from: { x: -1, y: 10 }, at: dest }, "out_of_viewport"],
    [{ from: source, at: { x: 1280, y: 100 } }, "out_of_viewport"],
    [{ from: "nope", at: dest }, "invalid_request"],
    [{ object_id: sourceObj.object_id, from: { x: "bad", y: 1 }, at: dest }, "invalid_request"],
  ];
  for (const [fields, code] of cases) {
    rejected(await a.request("act", { op: "drag", ttl_ms: 20_000, ...fields, epoch: await a.epoch() }), code);
  }
  const pointerAfter = await a.json("#pointer-out");
  const dragAfter = await a.json("#drag-out");
  assert.equal(pointerAfter.moves, pointerBefore.moves);
  assert.equal(pointerAfter.downs, pointerBefore.downs);
  assert.equal(pointerAfter.ups, pointerBefore.ups);
  assert.deepEqual(dragAfter, dragBefore);
});

test("object actions: object click, occluded target, unknown object, toggle selection", async () => {
  const a = mainAdapter;
  const clickObj = await a.object("Click");
  const clickBefore = Number(await a.text("#click-out"));
  applied(await a.actAt({ op: "click", object_id: clickObj.object_id }));
  assert.equal(Number(await a.text("#click-out")), clickBefore + 1);
  const pointerBefore = await a.json("#pointer-out");
  rejected(await a.actAt({ op: "click", object_id: clickObj.object_id, at: { x: 1000, y: 30 } }), "occluded");
  assert.equal(Number(await a.text("#click-out")), clickBefore + 1);
  assert.equal((await a.json("#pointer-out")).moves, pointerBefore.moves);
  rejected(await a.actAt({ op: "click", object_id: 999999 }), "unknown_object");
  const toggleBefore = (await a.candidates(null)).items.find((item) => item.label === "Toggle");
  assert.equal(toggleBefore.selected, false);
  applied(await a.actAt({ op: "click", object_id: toggleBefore.object_id }));
  const toggleAfter = (await a.candidates(null)).items.find((item) => item.label === "Toggle");
  assert.equal(toggleAfter.selected, true);
  assert.equal(toggleAfter.object_id, toggleBefore.object_id);
  assert.equal(await a.text("#toggle-out"), "on");
});

// --------------------------------------------------------- epoch / revision

test("a DOM mutation advances revision without advancing epoch; a stale revision act is rejected untouched", async () => {
  const a = mainAdapter;
  const before = await stableScene(a);
  const mutateObj = await a.object("Mutate");
  const clickObj = await a.object("Click");
  const mark = a.mark();
  applied(await a.actAt({ op: "click", object_id: mutateObj.object_id }));
  const mutation = await a.waitFor(
    (m) => m.type === "event" && m.kind === "mutation" && m.epoch === before.epoch && m.revision > before.revision,
    "mutation event",
    mark,
  );
  assert.ok(mutation.revision > before.revision);
  assert.equal(mutation.epoch, before.epoch);
  const after = await stableScene(a);
  assert.equal(after.epoch, before.epoch, "DOM text changes must not advance epoch");
  assert.ok(after.revision > before.revision);
  assert.match(await a.text("#mutate-out"), /^mutated \d+$/);
  const clickOut = await a.text("#click-out");
  const pointerBefore = await a.json("#pointer-out");
  rejected(await a.request("act", {
    op: "click", at: await a.center("#click"), epoch: after.epoch, revision: before.revision, ttl_ms: 20_000,
  }), "revision_mismatch");
  assert.equal(await a.text("#click-out"), clickOut);
  const pointerAfter = await a.json("#pointer-out");
  assert.equal(pointerAfter.downs, pointerBefore.downs);
  assert.equal(pointerAfter.moves, pointerBefore.moves);
  // A fresh revision still works.
  const fresh = await stableScene(a);
  applied(await a.request("act", {
    op: "click", object_id: clickObj.object_id, epoch: fresh.epoch, revision: fresh.revision, ttl_ms: 20_000,
  }));
  assert.equal(Number(await a.text("#click-out")), Number(clickOut) + 1);
});

test("a title change advances epoch; an act with the old epoch is rejected untouched", async () => {
  const a = mainAdapter;
  const before = await stableScene(a);
  const titleObj = await a.object("Title");
  const mark = a.mark();
  applied(await a.actAt({ op: "click", object_id: titleObj.object_id }));
  const sceneEvent = await a.waitFor(
    (m) => m.type === "event" && m.kind === "scene" && typeof m.title === "string" && m.title.startsWith("HyperReactor Firefox fixture title "),
    "title scene event",
    mark,
  );
  assert.ok(sceneEvent.epoch > before.epoch);
  const after = await stableScene(a);
  assert.ok(after.epoch > before.epoch);
  assert.notEqual(after.title, before.title);
  const clickOut = await a.text("#click-out");
  const pointerBefore = await a.json("#pointer-out");
  rejected(await a.request("act", { op: "click", at: await a.center("#click"), epoch: before.epoch, ttl_ms: 20_000 }), "epoch_mismatch");
  assert.equal(await a.text("#click-out"), clickOut);
  const pointerAfter = await a.json("#pointer-out");
  assert.equal(pointerAfter.downs, pointerBefore.downs);
  assert.equal(pointerAfter.moves, pointerBefore.moves);
});

test("dialog and console events arrive unsolicited; the adapter's own input is not reported as user_input", async () => {
  const a = mainAdapter;
  const consoleObj = await a.object("Console");
  const dialogObj = await a.object("Dialog");
  const mark = a.mark();
  const consoleBefore = Number(await a.text("#console-out"));
  applied(await a.actAt({ op: "click", object_id: consoleObj.object_id }));
  const consoleEvent = await a.waitFor((m) => m.type === "event" && m.kind === "console" && m.text === "firefox fixture console", "console event", mark);
  assert.equal(consoleEvent.level, "warning");
  assert.equal(Number(await a.text("#console-out")), consoleBefore + 1);
  const dialogMark = a.mark();
  applied(await a.actAt({ op: "click", object_id: dialogObj.object_id }));
  const dialogEvent = await a.waitFor((m) => m.type === "event" && m.kind === "dialog", "dialog event", dialogMark);
  assert.equal(dialogEvent.dialog, "alert");
  assert.equal(dialogEvent.message, "firefox fixture dialog");
  assert.equal((await a.scene()).visible, true, "the dialog must have been dismissed");
  const leaked = a.messages.filter((m) => m.type === "event" && m.kind === "user_input");
  assert.deepEqual(leaked, [], "adapter input must not be reported as user_input");
});

test("unknown requests and malformed lines are answered or logged without hurting the device", async () => {
  const a = mainAdapter;
  const mark = a.mark();
  const unknown = await a.request("nope", { x: 1 });
  assert.equal(unknown.error.code, "unknown_type");
  a.write("not json");
  a.write(JSON.stringify({ type: "scene" }));
  await a.waitFor((m) => m.type === "log" && /malformed request/.test(m.msg), "malformed log", mark);
  await a.waitFor((m) => m.type === "log" && /without integer id/.test(m.msg), "missing id log", mark);
  assert.ok((await a.scene()).epoch >= 1);
});

// ---------------------------------------------------------------- capture

test("capture: geometry, ROI crops, pixel colours, JPEG header and validation", async () => {
  const a = mainAdapter;
  const full = await capturePng(a, { roi: null, scale: "css" });
  assert.equal(full.image.width, 1280);
  assert.equal(full.image.height, 720);
  assert.equal(full.reply.frame.format, "png");
  assert.deepEqual(full.reply.geometry, {
    roi: { x: 0, y: 0, width: 1280, height: 720 }, origin_dev: { x: 0, y: 0 },
    scale: "css", dpr: 1, width: 1280, height: 720, viewport: { w: 1280, h: 720 },
  });
  near(full.image.pixel(10, 10), [200, 30, 40]);
  near(full.image.pixel(110, 10), [20, 180, 60]);
  near(full.image.pixel(10, 110), [30, 60, 220]);

  const red = await capturePng(a, { roi: { x: 0, y: 0, width: 60, height: 60 }, scale: "css" });
  assert.deepEqual(red.reply.geometry, {
    roi: { x: 0, y: 0, width: 60, height: 60 }, origin_dev: { x: 0, y: 0 },
    scale: "css", dpr: 1, width: 60, height: 60, viewport: { w: 1280, h: 720 },
  });
  near(red.image.pixel(0, 0), [200, 30, 40]);
  near(red.image.pixel(59, 59), [200, 30, 40]);

  const green = await capturePng(a, { roi: { x: 100, y: 0, width: 100, height: 100 }, scale: "device" });
  assert.deepEqual(green.reply.geometry, {
    roi: { x: 100, y: 0, width: 100, height: 100 }, origin_dev: { x: 100, y: 0 },
    scale: "device", dpr: 1, width: 100, height: 100, viewport: { w: 1280, h: 720 },
  });
  near(green.image.pixel(0, 0), [20, 180, 60]);
  near(green.image.pixel(99, 99), [20, 180, 60]);

  const blue = await capturePng(a, { roi: { x: 0, y: 100, width: 100, height: 100 }, scale: "css" });
  near(blue.image.pixel(0, 0), [30, 60, 220]);
  near(blue.image.pixel(99, 99), [30, 60, 220]);

  // Odd ROI: the 1 CSS px blue block sits at (781, 361). Round-half-up puts
  // origin_dev at the same place (dpr 1), and the frame covers it.
  const odd = await capturePng(a, { roi: { x: 781, y: 361, width: 8, height: 8 }, scale: "device" });
  assert.deepEqual(odd.reply.geometry, {
    roi: { x: 781, y: 361, width: 8, height: 8 }, origin_dev: { x: 781, y: 361 },
    scale: "device", dpr: 1, width: 8, height: 8, viewport: { w: 1280, h: 720 },
  });
  near(odd.image.pixel(0, 0), [0, 0, 255], 24);
  near(odd.image.pixel(7, 7), [0, 0, 255], 24);

  const jpeg = await a.request("capture", { roi: { x: 0, y: 0, width: 200, height: 100 }, scale: "device", format: "jpeg", quality: 85 });
  assert.equal(jpeg.error, undefined, JSON.stringify(jpeg.error));
  const jpegBytes = Buffer.from(jpeg.frame.bytes, "base64");
  assert.equal(jpegBytes[0], 0xff);
  assert.equal(jpegBytes[1], 0xd8);
  assert.deepEqual(imageHeader(jpegBytes), { format: "jpeg", width: 200, height: 100 });
  assert.equal(jpeg.frame.w, 200);
  assert.equal(jpeg.frame.h, 100);
  assert.equal(jpeg.frame.format, "jpeg");
  assert.equal(jpeg.geometry.width, 200);
  assert.equal(jpeg.geometry.height, 100);

  const hide = await capturePng(a, { roi: { x: 0, y: 0, width: 20, height: 20 }, caret: "hide" });
  assert.equal(hide.image.width, 20);
  assert.equal((await a.request("capture", { format: "raw" })).error.code, "unsupported_format");
  assert.equal((await a.request("capture", { scale: "device2" })).error.code, "invalid_request");
  assert.equal((await a.request("capture", { format: "jpeg", quality: 101 })).error.code, "invalid_request");
  assert.equal((await a.request("capture", { caret: "steady" })).error.code, "invalid_request");
  assert.equal((await a.request("capture", { roi: { x: 0.5, y: 0, width: 10, height: 10 } })).error.code, "invalid_request");
  assert.equal((await a.request("capture", { roi: { x: 1270, y: 0, width: 20, height: 10 } })).error.code, "roi_outside_viewport");
  assert.equal((await a.request("capture", { roi: { x: 0, y: 0, width: 0, height: 10 } })).error.code, "roi_outside_viewport");
  assert.equal((await a.request("capture", { roi: { x: -1, y: 0, width: 10, height: 10 } })).error.code, "roi_outside_viewport");
});

test("capture spanning a scene change returns scene_changed", async () => {
  const a = mainAdapter;
  await stableScene(a);
  const churnObj = await a.object("Churn");
  applied(await a.actAt({ op: "click", object_id: churnObj.object_id }));
  // The fixture changes its title and DOM every 15 ms for 500 ms. A capture
  // that overlaps the churn must be dropped with scene_changed rather than
  // labelled with the wrong epoch; retry a couple of times while it lasts.
  let sawSceneChanged = false;
  for (let attempt = 0; attempt < 3 && !sawSceneChanged; attempt += 1) {
    const reply = await a.request("capture", { roi: null, scale: "css", format: "png" });
    if (reply.error?.code === "scene_changed") sawSceneChanged = true;
    else assert.equal(reply.error, undefined, JSON.stringify(reply.error));
  }
  assert.ok(sawSceneChanged, "capture never reported scene_changed during a title/DOM churn");
  const quiet = await stableScene(a, 150, 10_000);
  assert.ok(quiet.epoch >= 1);
});

// ------------------------------------------------------------- navigation

test("same-URL reload, same-document history and a new-URL document each force a new epoch and reject old acts", async (t) => {
  const a = await newAdapter(t);
  const start = await stableScene(a);
  assert.equal(start.url, FIXTURE);

  // 1. Same-URL reload: URL/title/viewport/text are identical, but it is a new document.
  const reloadObj = await a.object("Reload");
  let mark = a.mark();
  applied(await a.actAt({ op: "click", object_id: reloadObj.object_id }));
  const reloadNav = await a.waitFor(
    (m) => m.type === "event" && m.kind === "navigation" && m.url === FIXTURE && m.epoch > start.epoch,
    "reload navigation event", mark,
  );
  assert.ok(reloadNav.revision > start.revision, "a reload also advances revision");
  const afterReload = await stableScene(a);
  assert.equal(afterReload.url, FIXTURE);
  assert.ok(afterReload.epoch > start.epoch, "the reloaded document has a new epoch");
  assert.ok(afterReload.revision > start.revision);
  const clickAfterReload = await a.text("#click-out");
  assert.equal(clickAfterReload, "0", "the reloaded document starts fresh");
  rejected(await a.request("act", { op: "click", at: await a.center("#click"), epoch: start.epoch, ttl_ms: 20_000 }), "epoch_mismatch");
  assert.equal(await a.text("#click-out"), "0", "no click reached the reloaded document");

  // 2. Same-document history navigation (hash).
  const hashObj = await a.object("Hash");
  mark = a.mark();
  applied(await a.actAt({ op: "click", object_id: hashObj.object_id }));
  const hashNav = await a.waitFor(
    (m) => m.type === "event" && m.kind === "navigation" && /#step1$/.test(m.url) && m.epoch > afterReload.epoch,
    "hash navigation event", mark,
  );
  assert.ok(hashNav.epoch > afterReload.epoch);
  const afterHash = await stableScene(a);
  assert.ok(afterHash.url.endsWith("#step1"));
  assert.ok(afterHash.epoch > afterReload.epoch);
  const clickOutAtHash = await a.text("#click-out");
  rejected(await a.request("act", { op: "click", at: await a.center("#click"), epoch: afterReload.epoch, ttl_ms: 20_000 }), "epoch_mismatch");
  assert.equal(await a.text("#click-out"), clickOutAtHash);
  assert.equal(await a.text("#hash-out"), "1", "the same document survived the hash navigation");

  // 3. A different URL is a new document again.
  const queryObj = await a.object("Query");
  mark = a.mark();
  applied(await a.actAt({ op: "click", object_id: queryObj.object_id }));
  const queryNav = await a.waitFor(
    (m) => m.type === "event" && m.kind === "navigation" && /\?page=2(#step1)?$/.test(m.url) && m.epoch > afterHash.epoch,
    "new URL navigation event", mark,
  );
  assert.ok(queryNav.epoch > afterHash.epoch);
  const afterQuery = await stableScene(a);
  assert.ok(afterQuery.url.includes("?page=2"));
  assert.ok(afterQuery.epoch > afterHash.epoch);
  rejected(await a.request("act", { op: "click", at: await a.center("#click"), epoch: afterHash.epoch, ttl_ms: 20_000 }), "epoch_mismatch");
  assert.equal(await a.text("#click-out"), "0", "the new document stayed untouched");
});

// --------------------------------------------------------- DPR geometry

test("DPR 1.5: scene, measured Firefox crop geometry and pixel mapping", async (t) => {
  const a = await newAdapter(t, ["--device-scale-factor", "1.5"]);
  const s = await a.scene();
  assert.deepEqual(s.viewport, { w: 1280, h: 720, dpr: 1.5 });
  const full = await capturePng(a, { roi: null, scale: "device" });
  assert.equal(full.image.width, 1920);
  assert.equal(full.image.height, 1080);
  assert.deepEqual(full.reply.geometry, {
    roi: { x: 0, y: 0, width: 1280, height: 720 }, origin_dev: { x: 0, y: 0 },
    scale: "device", dpr: 1.5, width: 1920, height: 1080, viewport: { w: 1280, h: 720 },
  });
  near(full.image.pixel(10, 10), [200, 30, 40]);

  // 100 CSS px at DPR 1.5 -> 150 image columns (Firefox floors the crop size).
  const red = await capturePng(a, { roi: { x: 0, y: 0, width: 100, height: 100 }, scale: "device" });
  assert.deepEqual(red.reply.geometry, {
    roi: { x: 0, y: 0, width: 100, height: 100 }, origin_dev: { x: 0, y: 0 },
    scale: "device", dpr: 1.5, width: 150, height: 150, viewport: { w: 1280, h: 720 },
  });
  near(red.image.pixel(0, 0), [200, 30, 40]);
  near(red.image.pixel(149, 149), [200, 30, 40]);

  // Offset ROI: origin_dev = round_half_up(roi * dpr); size from the actual header.
  const green = await capturePng(a, { roi: { x: 100, y: 0, width: 50, height: 20 }, scale: "device" });
  assert.deepEqual(green.reply.geometry, {
    roi: { x: 100, y: 0, width: 50, height: 20 }, origin_dev: { x: 150, y: 0 },
    scale: "device", dpr: 1.5, width: 75, height: 30, viewport: { w: 1280, h: 720 },
  });
  near(green.image.pixel(0, 0), [20, 180, 60]);
  near(green.image.pixel(74, 29), [20, 180, 60]);

  // Odd ROI measured on this machine: (781, 361, 241, 241) device at DPR 1.5
  // comes back 361x361 (floor(241 * 1.5)), not the 362x362 a Chromium snap
  // would produce; origin_dev is round_half_up(781*1.5, 361*1.5) = (1172, 542).
  const odd = await capturePng(a, { roi: { x: 781, y: 361, width: 241, height: 241 }, scale: "device" });
  assert.deepEqual(odd.reply.geometry, {
    roi: { x: 781, y: 361, width: 241, height: 241 }, origin_dev: { x: 1172, y: 542 },
    scale: "device", dpr: 1.5, width: 361, height: 361, viewport: { w: 1280, h: 720 },
  });
  // the 1 CSS px blue block at (781,361) is visible at the image origin
  near(odd.image.pixel(0, 0), [0, 0, 255], 40);

  // Small odd ROI: floor(8 * 1.5) = 12 columns, origin (1172, 542).
  const small = await capturePng(a, { roi: { x: 781, y: 361, width: 8, height: 8 }, scale: "device" });
  assert.deepEqual(small.reply.geometry, {
    roi: { x: 781, y: 361, width: 8, height: 8 }, origin_dev: { x: 1172, y: 542 },
    scale: "device", dpr: 1.5, width: 12, height: 12, viewport: { w: 1280, h: 720 },
  });
  near(small.image.pixel(0, 0), [0, 0, 255], 40);

  // CSS scale reports origin_dev in CSS pixels (k = 1) and dpr for context.
  const oddCss = await capturePng(a, { roi: { x: 781, y: 361, width: 8, height: 8 }, scale: "css" });
  assert.deepEqual(oddCss.reply.geometry, {
    roi: { x: 781, y: 361, width: 8, height: 8 }, origin_dev: { x: 781, y: 361 },
    scale: "css", dpr: 1.5, width: 8, height: 8, viewport: { w: 1280, h: 720 },
  });
  near(oddCss.image.pixel(0, 0), [0, 0, 255], 40);
});

test("DPR 2 and a custom viewport: scene, full-frame size, ROI geometry and host image-to-CSS mapping", async (t) => {
  const a = await newAdapter(t, ["--viewport", "1000x700", "--device-scale-factor", "2"]);
  const s = await a.scene();
  assert.deepEqual(s.viewport, { w: 1000, h: 700, dpr: 2 });
  const full = await capturePng(a, { roi: null, scale: "device" });
  assert.deepEqual(full.reply.geometry, {
    roi: { x: 0, y: 0, width: 1000, height: 700 }, origin_dev: { x: 0, y: 0 },
    scale: "device", dpr: 2, width: 2000, height: 1400, viewport: { w: 1000, h: 700 },
  });
  near(full.image.pixel(199, 199), [200, 30, 40]);
  near(full.image.pixel(200, 0), [20, 180, 60]);

  // ROI around Geo A at CSS (820, 420, 80, 40): origin_dev = (1560, 760),
  // size 440x240. Convert the control centre through the documented host
  // formulas and prove that the converted CSS point hits it, while the raw
  // image pixel used as a CSS coordinate does not.
  const roi = { x: 780, y: 380, width: 220, height: 120 };
  const part = await capturePng(a, { roi, scale: "device" });
  assert.deepEqual(part.reply.geometry, {
    roi, origin_dev: { x: 1560, y: 760 }, scale: "device", dpr: 2, width: 440, height: 240, viewport: { w: 1000, h: 700 },
  });
  const center = await a.center("#geo-a");
  assert.ok(Math.abs(center.x - 860) < 1 && Math.abs(center.y - 440) < 1, JSON.stringify(center));
  const imagePx = { x: Math.floor(center.x * 2) - 1560, y: Math.floor(center.y * 2) - 760 };
  assert.deepEqual(imagePx, { x: 160, y: 120 });
  assert.ok(imagePx.x >= 0 && imagePx.x < part.reply.geometry.width && imagePx.y >= 0 && imagePx.y < part.reply.geometry.height);
  const cssFromImage = {
    x: Math.floor((part.reply.geometry.origin_dev.x + imagePx.x + 0.5) / 2),
    y: Math.floor((part.reply.geometry.origin_dev.y + imagePx.y + 0.5) / 2),
  };
  assert.deepEqual(cssFromImage, { x: 860, y: 440 });
  const before = Number(await a.text("#geo-a-out"));
  applied(await a.actAt({ op: "click", at: imagePx }));
  assert.equal(Number(await a.text("#geo-a-out")), before, "raw image pixels are not CSS coordinates");
  applied(await a.actAt({ op: "click", at: cssFromImage }));
  assert.equal(Number(await a.text("#geo-a-out")), before + 1, "the host-converted CSS point hits Geo A");
});

// ------------------------------------------- release / cancel / ttl / estop

test("release beats holds, cancel only removes queued acts, ttl expires in the queue, estop latches and releases", async (t) => {
  const a = await newAdapter(t);
  const clickCenter = await a.center("#click");
  const clickOutBefore = await a.text("#click-out");
  const pointerBefore = await a.json("#pointer-out");

  // release must not wait behind a 1500 ms hold
  const ep0 = await a.epoch();
  const press = a.open("act", { op: "press", text: "a", hold_ms: 1500, epoch: ep0, ttl_ms: 20_000 });
  await waitForKey(a, "keydown", "a");
  const releaseStart = Date.now();
  const released = await a.request("release", { keys: ["a"] });
  const releaseMs = Date.now() - releaseStart;
  assert.deepEqual(released.released, ["key:a"]);
  assert.ok(releaseMs < 900, `release waited ${releaseMs} ms behind the hold`);
  await waitForKey(a, "keyup", "a");
  applied(await press.reply);

  // cancel removes a queued act; a running act and unknown ids are untouched
  const ep = await a.epoch();
  const runHold = a.open("act", { op: "press", text: "q", hold_ms: 700, epoch: ep, ttl_ms: 20_000 });
  await waitForKey(a, "keydown", "q");
  const queued = a.open("act", { op: "click", at: clickCenter, epoch: ep, ttl_ms: 20_000 });
  const expiring = a.open("act", { op: "click", at: clickCenter, epoch: ep, ttl_ms: 100 });
  const cancel = await a.request("cancel", { ids: [queued.id, runHold.id, 987654] });
  assert.deepEqual(cancel.cancelled, [queued.id]);
  rejected(await queued.reply, "cancelled");
  rejected(await expiring.reply, "expired");
  applied(await runHold.reply);
  await waitForKey(a, "keyup", "q");
  assert.equal(await a.text("#click-out"), clickOutBefore, "cancelled and expired acts never touched the page");
  let pointer = await a.json("#pointer-out");
  assert.equal(pointer.downs, pointerBefore.downs);
  assert.equal(pointer.moves, pointerBefore.moves);

  // estop: latch, reject queued, interrupt an in-flight hold and release everything
  applied(await a.actAt({ op: "hold_key", text: "z" }));
  await waitForKey(a, "keydown", "z");
  const ep2 = await a.epoch();
  const holding = a.open("act", { op: "press", text: "y", hold_ms: 5000, epoch: ep2, ttl_ms: 20_000 });
  await waitForKey(a, "keydown", "y");
  const queuedClick = a.open("act", { op: "click", at: clickCenter, epoch: ep2, ttl_ms: 20_000 });
  const estopStart = Date.now();
  a.write(JSON.stringify({ type: "estop", reason: "test-estop" }));
  const queuedReply = await queuedClick.reply;
  assert.equal(queuedReply.status, "rejected");
  assert.equal(queuedReply.code, "estop");
  const holdingReply = await holding.reply;
  const estopMs = Date.now() - estopStart;
  assert.equal(holdingReply.status, "uncertain", JSON.stringify(holdingReply));
  assert.equal(holdingReply.code, "estop");
  assert.ok(estopMs < 2000, `estop waited ${estopMs} ms for a 5000 ms hold`);
  await waitForKey(a, "keyup", "z");
  await waitForKey(a, "keyup", "y");
  assert.deepEqual((await a.request("release", {})).released, []);
  rejected(await a.actAt({ op: "click", at: clickCenter }), "estop");
  assert.equal(await a.text("#click-out"), clickOutBefore, "act after estop never touched the page");
  assert.ok((await a.scene()).epoch >= 1, "read-only requests keep working after estop");
  assert.equal((await a.hello()).caps.protocol, PROTOCOL);
  assert.equal(a.messages.some((m) => m.type === "event" && m.kind === "user_input"), false);
});

// ------------------------------------------------------ drag interruptions

test("drag interrupted by a same-document navigation is uncertain, releases the button and stops moving", async (t) => {
  const a = await newAdapter(t);
  const before = await stableScene(a);
  const source = await a.center("#drag-nav");
  const dest = { x: 1180, y: 430 };
  const pointerBefore = await a.json("#pointer-out");
  const dragBefore = await a.json("#drag-out");
  const mark = a.mark();
  const reply = await a.actAt({ op: "drag", from: source, at: dest, button: "left", hold_ms: 0 });
  assert.equal(reply.status, "uncertain", JSON.stringify(reply));
  assert.equal(reply.code, "epoch_mismatch");
  const steps = /after (\d+) of (\d+) steps/.exec(reply.detail);
  assert.ok(steps, reply.detail);
  assert.equal(Number(steps[2]), 5);
  const done = Number(steps[1]);
  assert.ok(done >= 1 && done < 5, reply.detail);
  assert.match(reply.detail, /destination was not reached/);
  assert.match(reply.detail, /left button was released/);
  const nav = await a.waitFor(
    (m) => m.type === "event" && m.kind === "navigation" && /#drag-nav$/.test(m.url) && m.epoch > before.epoch,
    "navigation during drag", mark,
  );
  assert.ok(nav.epoch > before.epoch);
  const after = await stableScene(a);
  assert.ok(after.url.endsWith("#drag-nav"));
  assert.ok(after.epoch > before.epoch);
  const pointerAfter = await a.json("#pointer-out");
  const dragAfter = await a.json("#drag-out");
  assert.equal(pointerAfter.downs, pointerBefore.downs + 1);
  assert.equal(pointerAfter.ups, pointerBefore.ups + 1, "the held button was physically released");
  assert.deepEqual(pointerAfter.buttons, []);
  assert.equal(dragAfter.ups.length, dragBefore.ups.length + 1);
  assert.equal(dragAfter.ups.at(-1)[2], 0, "pointerup arrived with no buttons held");
  assert.equal(dragAfter.moves - dragBefore.moves, done, "exactly the completed steps moved the pointer");
  const movesAtReply = dragAfter.moves;
  await delay(150);
  const dragLater = await a.json("#drag-out");
  assert.equal(dragLater.moves, movesAtReply, "no drag steps followed the receipt");
  assert.equal((await a.json("#pointer-out")).ups, pointerAfter.ups);
  assert.deepEqual((await a.request("release", {})).released, []);
});

test("estop during a drag hold releases the button, reports steps/reached/released and is uncertain", async (t) => {
  const a = await newAdapter(t);
  await stableScene(a);
  const source = await a.center("#drag-source");
  const dest = { x: 1180, y: 190 };
  const dragBefore = await a.json("#drag-out");
  const pointerBefore = await a.json("#pointer-out");
  const drag = a.open("act", { op: "drag", from: source, at: dest, button: "left", hold_ms: 4000, epoch: await a.epoch(), ttl_ms: 20_000 });
  const deadline = Date.now() + 8000;
  let walking;
  for (;;) {
    walking = await a.json("#drag-out");
    if (walking.moves - dragBefore.moves >= 5) break;
    if (Date.now() >= deadline) assert.fail(`the drag never reached its five steps: ${JSON.stringify(walking)}`);
    await delay(15);
  }
  assert.equal(walking.ups.length, dragBefore.ups.length, "the button is still down during the hold");
  assert.equal((await a.json("#pointer-out")).buttons.length, 1);
  const estopStart = Date.now();
  a.write(JSON.stringify({ type: "estop", reason: "drag-estop" }));
  const reply = await drag.reply;
  const estopMs = Date.now() - estopStart;
  assert.equal(reply.status, "uncertain", JSON.stringify(reply));
  assert.equal(reply.code, "estop");
  assert.match(reply.detail, /interrupted by estop/);
  assert.match(reply.detail, /after 5 of 5 steps/);
  assert.match(reply.detail, /destination was reached/);
  assert.match(reply.detail, /left button was released/);
  assert.ok(estopMs < 2000, `estop waited ${estopMs} ms for a 4000 ms drag hold`);
  const dragAfter = await a.json("#drag-out");
  const pointerAfter = await a.json("#pointer-out");
  assert.equal(dragAfter.ups.length, dragBefore.ups.length + 1);
  assert.equal(dragAfter.ups.at(-1)[2], 0);
  assert.equal(pointerAfter.ups, pointerBefore.ups + 1);
  assert.deepEqual(pointerAfter.buttons, []);
  assert.deepEqual((await a.request("release", {})).released, []);
  rejected(await a.actAt({ op: "click", at: await a.center("#click") }), "estop");
  assert.ok((await a.scene()).epoch >= 1);
});

// ------------------------------------------------------ source policy

test("startup refuses missing/blank URLs, disallowed file/http sources and bad options before launching", () => {
  const docsDir = join(BROWSER_DIR, "..", "docs");
  const cases = [
    { args: ["--headless"], stderr: /--url is required/ },
    { args: ["--url", "   ", "--headless"], stderr: /--url is required/ },
    { args: ["--headless", "--url", FIXTURE, "--allow-root", docsDir], stderr: /outside every --allow-root/ },
    { args: ["--headless", "--url", FIXTURE, "--allow-root", join(BROWSER_DIR, "does-not-exist")], stderr: /--allow-root cannot be used/ },
    { args: ["--headless", "--url", "http://127.0.0.1:9/"], stderr: /not in --allow-origin/ },
    { args: ["--headless", "--url", FIXTURE, "--viewport", "native"], stderr: /viewport/ },
    { args: ["--headless", "--url", FIXTURE, "--allow-root", BROWSER_DIR, "--allow-origin", "http://127.0.0.1:9/x"], stderr: /allow-origin/ },
    { args: ["--headless", "--url", FIXTURE, "--channel", "chromium"], stderr: /must be firefox/ },
    { args: ["--headless", "--headed", "--url", FIXTURE, "--allow-root", BROWSER_DIR], stderr: /cannot be combined/ },
    { args: ["--headless", "--url", pathToFileURL(join(BROWSER_DIR, "..", "package.json")).href], stderr: /outside every --allow-root/ },
  ];
  for (const { args, stderr } of cases) {
    const result = spawnSync(process.execPath, [ADAPTER, ...args], { encoding: "utf8", timeout: 20_000, windowsHide: true });
    assert.equal(result.status, 2, `${args.join(" ")}: ${result.stderr}`);
    assert.equal(result.stdout, "", `a refused startup must not speak the protocol: ${result.stdout}`);
    assert.match(result.stderr, stderr);
  }
});

// A link inside an allowed root that resolves outside it must not be admitted,
// and canonicalPath must fail closed on realpath errors that are not ENOENT /
// ENOTDIR instead of trusting the literal path.
test("startup refuses links that resolve outside --allow-root and realpath failures fail closed", (t) => {
  const root = mkdtempSync(join(tmpdir(), "hr-ff-root-"));
  const outside = mkdtempSync(join(tmpdir(), "hr-ff-real-outside-"));
  t.after(() => {
    rmSync(root, { recursive: true, force: true });
    rmSync(outside, { recursive: true, force: true });
  });
  writeFileSync(join(outside, "outside.html"), "<!doctype html><title>outside</title>");
  writeFileSync(join(root, "inside.html"), "<!doctype html><title>inside</title>");
  const linkType = process.platform === "win32" ? "junction" : "dir";
  let linked = true;
  try {
    symlinkSync(outside, join(root, "escape"), linkType);
  } catch (error) {
    linked = false;
    t.diagnostic(`directory link could not be created (${error.code}); the link escape case is omitted here`);
  }
  if (linked) {
    // The literal URL is under root; realpath lands in the outside directory.
    const linkedUrl = pathToFileURL(join(root, "escape", "outside.html")).href;
    const linkedResult = spawnSync(process.execPath, [ADAPTER, "--url", linkedUrl, "--headless", "--allow-root", root], { encoding: "utf8", timeout: 20_000, windowsHide: true });
    assert.equal(linkedResult.status, 2, `${linkedUrl}: ${linkedResult.stderr}`);
    assert.equal(linkedResult.stdout, "");
    assert.match(linkedResult.stderr, /outside every --allow-root/);
  }
  // A realpath failure that is not ENOENT/ENOTDIR (here a NUL byte, which Node
  // rejects with ERR_INVALID_ARG_VALUE) must fail closed. Falling back to the
  // literal path would have accepted this URL because it is lexically inside
  // --allow-root; the adapter must refuse it with exit 2 before any browser.
  const nulUrl = `file:///${root.replace(/\\/g, "/")}/bad%00name.html`;
  const nulResult = spawnSync(process.execPath, [ADAPTER, "--url", nulUrl, "--headless", "--allow-root", root], { encoding: "utf8", timeout: 20_000, windowsHide: true });
  assert.equal(nulResult.status, 2, `${nulUrl}: ${nulResult.stderr}`);
  assert.equal(nulResult.stdout, "");
  assert.match(nulResult.stderr, /could not be resolved safely/);
});

test("without --allow-root only the adapter's own fixture directory is allowed; bye exits cleanly", async () => {
  const child = spawn(process.execPath, [ADAPTER, "--url", FIXTURE, "--headless"], { stdio: ["pipe", "pipe", "pipe"] });
  const a = new Adapter(child);
  try {
    const hello = await a.hello();
    assert.equal(hello.caps.engine.channel, "firefox");
    const s = await a.scene();
    assert.equal(s.url, FIXTURE);
    const exit = await a.stop();
    assert.equal(exit.code, 0, `exit ${JSON.stringify(exit)} stderr=${a.stderr}`);
  } finally {
    if (!a.exit) child.kill();
  }
});

// ------------------------------------------------------ source policy, live

test("a file navigation outside --allow-root stops the adapter at once (detected on framenavigated)", async (t) => {
  const outsideDir = mkdtempSync(join(tmpdir(), "hr-ff-outside-"));
  const outsidePath = join(outsideDir, "outside.html");
  writeFileSync(outsidePath, "<!doctype html><title>outside fixture</title><p>outside</p>");
  t.after(() => rmSync(outsideDir, { recursive: true, force: true }));
  const outUrl = pathToFileURL(outsidePath).href;
  const a = await Adapter.start([], `${FIXTURE}?out=${encodeURIComponent(outUrl)}`);
  t.after(() => a.stop());
  const leave = await a.object("Leave");
  const epoch = await a.epoch();
  const mark = a.mark();
  const act = a.open("act", { op: "click", object_id: leave.object_id, epoch, ttl_ms: 20_000 });
  act.reply.catch(() => {});
  const estop = await a.waitFor((m) => m.type === "estop", "file violation estop", mark, 15_000);
  assert.match(estop.reason, /source policy/);
  assert.match(estop.reason, /outside every --allow-root/);
  assert.match(estop.reason, /outside\.html/);
  const exit = await a.waitForExit("adapter exit after file violation", 20_000);
  assert.equal(exit.code, 1);
});

test("HTTP allow-origin: the allowed page is driven and a navigation to a non-allowlisted origin is aborted before the network", async (t) => {
  const hits = { allowed: 0, disallowed: 0 };
  const disallowed = await listen((req, res) => {
    hits.disallowed += 1;
    res.writeHead(200, { "content-type": "text/html" });
    res.end("<!doctype html><title>disallowed</title>");
  });
  const allowed = await listen((req, res) => {
    hits.allowed += 1;
    const path = new URL(req.url, "http://placeholder").pathname;
    if (path === "/firefox-fixture.html") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(readFileSync(FIXTURE_PATH));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  t.after(async () => { await allowed.close(); await disallowed.close(); });
  const pageUrl = `${allowed.origin}/firefox-fixture.html?out=${encodeURIComponent(disallowed.origin + "/secret")}`;
  const a = await newAdapter(t, ["--allow-origin", allowed.origin], pageUrl);
  const s = await a.scene();
  assert.equal(s.url, pageUrl);
  assert.equal(s.title, "HyperReactor Firefox fixture");
  const clickBefore = Number(await a.text("#click-out"));
  applied(await a.actAt({ op: "click", at: await a.center("#click") }));
  assert.equal(Number(await a.text("#click-out")), clickBefore + 1);
  assert.ok(hits.allowed >= 1);
  const leave = await a.object("Leave");
  const mark = a.mark();
  const act = a.open("act", { op: "click", object_id: leave.object_id, epoch: await a.epoch(), ttl_ms: 20_000 });
  act.reply.catch(() => {});
  const estop = await a.waitFor((m) => m.type === "estop", "http violation estop", mark, 15_000);
  assert.match(estop.reason, /source policy: blocked request outside the allowed sources/);
  assert.ok(estop.reason.includes(disallowed.origin), estop.reason);
  const exit = await a.waitForExit("adapter exit after http violation", 20_000);
  assert.equal(exit.code, 1);
  assert.equal(hits.disallowed, 0, "the disallowed origin must never be contacted");
});

test("an allowed same-origin redirect is followed and the final URL is reported", async (t) => {
  const server = await listen((req, res) => {
    const path = new URL(req.url, "http://placeholder").pathname;
    if (path === "/redir-ok") {
      res.writeHead(302, { Location: "/firefox-fixture.html" });
      res.end();
      return;
    }
    if (path === "/firefox-fixture.html") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(readFileSync(FIXTURE_PATH));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  t.after(() => server.close());
  const a = await newAdapter(t, ["--allow-origin", server.origin], `${server.origin}/redir-ok`);
  const s = await a.scene();
  assert.equal(s.url, `${server.origin}/firefox-fixture.html`);
  assert.equal(s.title, "HyperReactor Firefox fixture");
  const clickBefore = Number(await a.text("#click-out"));
  applied(await a.actAt({ op: "click", at: await a.center("#click") }));
  assert.equal(Number(await a.text("#click-out")), clickBefore + 1);
  assert.equal(a.messages.some((m) => m.type === "estop"), false);
});

test("a redirect hop to a non-allowlisted origin is caught at once and stops the adapter", async () => {
  let disallowedHits = 0;
  const disallowed = await listen((req, res) => {
    disallowedHits += 1;
    res.writeHead(200, { "content-type": "text/html" });
    res.end("<!doctype html><title>bad redirect target</title>");
  });
  const allowed = await listen((req, res) => {
    const path = new URL(req.url, "http://placeholder").pathname;
    if (path === "/redir") {
      res.writeHead(302, { Location: disallowed.origin + "/secret" });
      res.end();
      return;
    }
    res.writeHead(404);
    res.end();
  });
  try {
    const raw = rawSpawn(["--url", `${allowed.origin}/redir`, "--headless", "--allow-origin", allowed.origin, "--allow-root", BROWSER_DIR]);
    try {
      assert.ok(await waitIn(() => raw.messages.some((m) => m.type === "estop"), "redirect estop", 20_000), `no estop; stderr=${raw.stderr()}`);
      const estop = raw.messages.find((m) => m.type === "estop");
      // Firefox follows a navigation redirect hop without calling the route, so
      // the hop may already have reached the server. It must be reported at
      // once and stop all driving (documented residual, not a silent success).
      assert.match(estop.reason, /source policy/);
      assert.match(estop.reason, /outside the allowed sources/);
      assert.ok(estop.reason.includes(disallowed.origin), estop.reason);
      const exit = await withTimeout(raw.exited, "redirect violation exit", 20_000);
      assert.equal(exit.code, 1);
      assert.ok(disallowedHits <= 1, `the redirect target was contacted ${disallowedHits} times`);
    } finally {
      if (raw.child.exitCode === null) {
        await Promise.race([raw.exited, delay(8000)]);
      }
      if (raw.child.exitCode === null) raw.child.kill();
    }
  } finally {
    await allowed.close();
    await disallowed.close();
  }
});

test("a subframe navigation outside --allow-origin is aborted and stops startup", async () => {
  let disallowedHits = 0;
  const disallowed = await listen((req, res) => {
    disallowedHits += 1;
    res.writeHead(200, { "content-type": "text/html" });
    res.end("<!doctype html><title>bad frame</title>");
  });
  const allowed = await listen((req, res) => {
    const path = new URL(req.url, "http://placeholder").pathname;
    if (path === "/firefox-fixture.html") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(readFileSync(FIXTURE_PATH));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  try {
    const url = `${allowed.origin}/firefox-fixture.html?frame=${encodeURIComponent(disallowed.origin + "/sub")}`;
    const raw = rawSpawn(["--url", url, "--headless", "--allow-origin", allowed.origin, "--allow-root", BROWSER_DIR]);
    try {
      assert.ok(await waitIn(() => raw.messages.some((m) => m.type === "estop"), "subframe estop", 20_000), `no estop; stderr=${raw.stderr()}`);
      const estop = raw.messages.find((m) => m.type === "estop");
      assert.match(estop.reason, /blocked request outside the allowed sources/);
      const exit = await withTimeout(raw.exited, "subframe violation exit", 20_000);
      assert.equal(exit.code, 1);
      assert.equal(disallowedHits, 0);
    } finally {
      if (raw.child.exitCode === null) {
        await Promise.race([raw.exited, delay(8000)]);
      }
      if (raw.child.exitCode === null) raw.child.kill();
    }
  } finally {
    await allowed.close();
    await disallowed.close();
  }
});

test("a subframe inside the allowed origin loads and the main document stays drivable", async (t) => {
  const server = await listen((req, res) => {
    const path = new URL(req.url, "http://placeholder").pathname;
    if (path === "/firefox-fixture.html") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(readFileSync(FIXTURE_PATH));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  t.after(() => server.close());
  const url = `${server.origin}/firefox-fixture.html?frame=${encodeURIComponent(server.origin + "/firefox-fixture.html")}`;
  const a = await newAdapter(t, ["--allow-origin", server.origin], url);
  const frame = await a.evalValue("#frame", ["tagName", "visible"]);
  assert.ok(frame.length === 1 && frame[0].tagName === "iframe");
  assert.equal(frame[0].visible, true);
  const s = await stableScene(a);
  assert.equal(s.url, url);
  const clickBefore = Number(await a.text("#click-out"));
  applied(await a.actAt({ op: "click", at: await a.center("#click") }));
  assert.equal(Number(await a.text("#click-out")), clickBefore + 1);
  assert.equal(a.messages.some((m) => m.type === "estop"), false);
});

