#!/usr/bin/env node
// Playwright implementation of the HyperReactor device adapter protocol
// (docs/ARCHITECTURE.md section 7, docs/ADAPTER-PROTOCOL.md).
//
// One JSON object per line on stdin and stdout. Every request is handled in
// its own async task; only device mutations (act, release) are serialised, in
// arrival order. `cancel` and `estop` are handled the moment they arrive.
// Nothing but protocol messages is ever written to stdout.
//
// Usage: node adapter.mjs --url <url> [--headless] [--user-data-dir <dir>]
//                         [--viewport <WxH|native>] [--device-scale-factor <n>]
//                         [--channel <name>] [--allow-root <dir>]...
//                         [--allow-origin <http(s) origin>]...
import { chromium } from "playwright-core";
import { spawn } from "node:child_process";
import { realpathSync, statSync } from "node:fs";
import { basename, dirname, isAbsolute, relative, resolve } from "node:path";
import { createInterface } from "node:readline";
import { parseArgs } from "node:util";
import { fileURLToPath } from "node:url";

const PROTOCOL = "hyperreactor-adapter/1";
const VERSION = "1.0.0";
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
const BUTTONS = ["left", "right", "middle"];
// Operations that act on a point or an element.
const USES_TARGET = ["click", "dblclick", "fill", "move", "drag", "scroll", "hover", "virtual_click"];
// Operations that take a key name in `text`.
const KEY_OPS = ["press", "key_down", "key_up", "hold_key"];
const EVAL_PROPS = [
  "tagName",
  "id",
  "className",
  "innerText",
  "textContent",
  "value",
  "checked",
  "disabled",
  "hidden",
  "href",
  "src",
  "type",
  "name",
  "placeholder",
  "role",
  "ariaLabel",
  "title",
  "visible",
  "rect",
];
const MAX_CANDIDATES = 128;
const MAX_OBJECTS = 512;
const MAX_EVAL_MATCHES = 64;
const MAX_TEXT = 2000;
// A drag moves the pointer once per DRAG_STEP_PX of distance, at least once
// and at most DRAG_MAX_STEPS times.
const DRAG_STEP_PX = 16;
const DRAG_MAX_STEPS = 24;
// How long a closing browser is given to leave by itself.
const BROWSER_CLOSE_MS = 1000;
const SCENE_READ_MS = 2500;
const CLEAR_WATCH_MS = 100;
const MAX_PENDING_INPUTS = 64;
// Use the launched script path instead of import.meta so the synthetic VM
// contract tests can evaluate this module after stripping imports.
const ADAPTER_DIR = typeof dirname === "function" && typeof resolve === "function" && process.argv?.[1]
  ? dirname(resolve(process.argv[1]))
  : ".";

// Runs in the page before its own scripts, in every document of the main
// frame. It only reports what it sees; all decisions are taken here.
const INIT_SCRIPT = `(() => {
  if (globalThis !== globalThis.top) return;
  // Isolated world only (CDP worldName hr-isolated). Private closure state and
  // the isolated-only Runtime binding cannot be read or called by page scripts;
  // main-world window.__hrSignal/__hrDomPending/__hrDomEpoch no longer exist.
  const binding = globalThis.__hrIsolatedSignal;
  const defer = globalThis.setTimeout.bind(globalThis);
  const signal = (kind, payload, url, layout) => { try { binding(JSON.stringify({ kind, payload, url, layout })); } catch (error) {} };
  let own = 0;
  let dirty = false;
  let title = document.title;
  let domEpoch = 0;
  new MutationObserver(() => {
    if (document.title !== title) { title = document.title; signal("scene", "title"); }
    if (dirty) return;
    dirty = true;
    defer(() => {
      dirty = false;
      domEpoch = (domEpoch | 0) + 1;
      signal("mutation", { dom_epoch: domEpoch });
    }, 50);
  }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
  // Scrollbars can shrink the visual viewport. Only a nonidentity mapping
  // or an empty area makes the layout coordinates unusable by this adapter.
  const visual = globalThis.visualViewport;
  // A layout number is private to this isolated world. Sampling at input
  // time also catches a DPR change before the resize event reaches us.
  let viewport;
  const sample = () => {
    const w = innerWidth, h = innerHeight, dpr = devicePixelRatio;
    const mapped = Math.round(w * dpr) > 0 && Math.round(h * dpr) > 0 &&
      (!visual || (visual.width > 0 && visual.height > 0 &&
        visual.scale === 1 && visual.offsetLeft === 0 && visual.offsetTop === 0));
    if (!viewport || w !== viewport.w || h !== viewport.h || dpr !== viewport.dpr || mapped !== viewport.mapped) {
      viewport = { w, h, dpr, mapped, layout: (viewport?.layout ?? 0) + 1 };
    }
    return viewport;
  };
  let lastMapped;
  const checkVisual = (resize = false) => {
    const view = sample();
    if (resize || view.mapped !== lastMapped) {
      lastMapped = view.mapped;
      signal("scene", { mapped: view.mapped }, undefined, view.layout);
    }
  };
  visual?.addEventListener("resize", () => checkVisual());
  visual?.addEventListener("scroll", () => checkVisual());
  globalThis.addEventListener("resize", () => checkVisual(true));
  globalThis.__hrReadScene = () => {
    const view = sample();
    lastMapped = view.mapped;
    return {
      url: document.URL,
      title: document.title,
      foreground: document.hasFocus(),
      visible: document.visibilityState === "visible",
      ...view,
      domPending: dirty,
      domEpoch,
    };
  };
  globalThis.__hrSetOwn = (n) => { own = n | 0; };
  signal("document", null);
  globalThis.addEventListener("focus", () => signal("scene", "focus"));
  globalThis.addEventListener("blur", () => signal("scene", "focus"));
  document.addEventListener("visibilitychange", () => signal("scene", "visibility"));
  const user = (input) => (event) => {
    if (!event.isTrusted) return;
    if (own > 0) { own -= 1; return; }
    const view = sample();
    if (input !== "keydown" && (!view.mapped || !Number.isFinite(event.clientX) || !Number.isFinite(event.clientY) ||
        event.clientX < 0 || event.clientX >= view.w || event.clientY < 0 || event.clientY >= view.h)) return;
    signal("user_input", {
      input,
      key: event.key ?? null,
      clearStamp: input === "keydown" && event.key === "Delete" && !event.repeat && !event.isComposing &&
        !event.ctrlKey && !event.altKey && !event.shiftKey && !event.metaKey &&
        event.target === document.activeElement ? event.timeStamp : undefined,
      button: event.button ?? null,
      x: event.clientX ?? null,
      y: event.clientY ?? null,
    }, document.URL, view.layout);
  };
  for (const input of ["pointerdown", "keydown", "wheel"]) {
    globalThis.addEventListener(input, user(input), true);
  }
})();`;

function usage(message) {
  process.stderr.write(
    `adapter: ${message}\nusage: node adapter.mjs --url <url> [--headless] [--user-data-dir <dir>]\n` +
      "       [--viewport <WxH|native>] [--device-scale-factor <n>] [--channel <name>]\n" +
      "       [--allow-root <dir>]... [--allow-origin <http(s) origin>]...\n",
  );
  process.exit(2);
}

let options;
try {
  options = parseArgs({
    args: process.argv?.slice?.(2) ?? [],
    options: {
      url: { type: "string" },
      headless: { type: "boolean" },
      "user-data-dir": { type: "string" },
      viewport: { type: "string" },
      "device-scale-factor": { type: "string" },
      channel: { type: "string" },
      "allow-root": { type: "string", multiple: true },
      "allow-origin": { type: "string", multiple: true },
    },
    strict: true,
    allowPositionals: false,
  }).values;
} catch (error) {
  usage(String(error.message ?? error));
}
if (!options.url) usage("--url is required");
for (const name of ["channel", "user-data-dir"]) {
  if (options[name] !== undefined && /^\p{White_Space}*$/u.test(options[name])) usage(`--${name} must not be blank`);
}
const headless = options.headless ?? false;
const channel = options.channel ?? "chrome";
// Playwright requires deviceScaleFactor to be unset for a native viewport
// in both temporary and persistent contexts. The scene reports the real DPR.
const nativeViewport = options.viewport === "native";
if (nativeViewport && options["device-scale-factor"] !== undefined) {
  usage("--viewport native uses the browser's scale and cannot be combined with --device-scale-factor");
}
const deviceScaleFactor = nativeViewport ? undefined : Number(options["device-scale-factor"] ?? 1);
if (!nativeViewport && (!Number.isFinite(deviceScaleFactor) || deviceScaleFactor <= 0)) {
  usage("--device-scale-factor must be a positive number");
}
let viewport = { width: 1280, height: 720 };
if (nativeViewport) viewport = null;
else if (options.viewport !== undefined) {
  const match = /^(\d+)x(\d+)$/.exec(options.viewport);
  if (!match || Number(match[1]) < 1 || Number(match[2]) < 1) {
    usage("--viewport must look like 1280x720 or be `native`");
  }
  viewport = { width: Number(match[1]), height: Number(match[2]) };
}

// ---------------------------------------------------------- source policy
// Fail-closed allowlist for controlled sources. Local files must be below an
// explicit --allow-root. HTTP(S) sources must name an exact --allow-origin.
// about:blank and about:srcdoc remain available as inert startup documents for
// the adapter's protocol tests, but they cannot load another scheme.
const foldPath = (value) => (process.platform === "win32" ? value.toLowerCase() : value);
const fileRoots = [];
const allowedOrigins = new Set();
for (const raw of options["allow-root"] ?? []) {
  if (/^\p{White_Space}*$/u.test(raw)) usage("--allow-root must not be blank");
  let real;
  try {
    real = realpathSync.native(resolve(raw));
    if (!statSync(real).isDirectory()) usage(`--allow-root is not a directory: ${raw}`);
  } catch (error) {
    usage(`--allow-root cannot be used: ${raw}`);
  }
  fileRoots.push(foldPath(real));
}
if (fileRoots.length === 0 && typeof realpathSync === "function") {
  fileRoots.push(foldPath(realpathSync.native(ADAPTER_DIR)));
}
for (const raw of options["allow-origin"] ?? []) {
  if (/^\p{White_Space}*$/u.test(raw)) usage("--allow-origin must not be blank");
  let url;
  try {
    url = new URL(raw);
  } catch (error) {
    usage(`--allow-origin is not a URL: ${raw}`);
  }
  if (!["http:", "https:"].includes(url.protocol) || !url.hostname || url.username || url.password ||
      url.pathname !== "/" || url.search || url.hash) {
    usage(`--allow-origin must be an http(s) origin such as http://127.0.0.1:8080: ${raw}`);
  }
  allowedOrigins.add(url.origin);
}

function canonicalPath(input) {
  let target = resolve(input);
  const tail = [];
  for (;;) {
    try {
      const real = realpathSync.native(target);
      return tail.length ? resolve(real, ...tail.reverse()) : real;
    } catch (error) {
      if (error?.code !== "ENOENT" && error?.code !== "ENOTDIR") return null;
      const parent = dirname(target);
      if (parent === target) return null;
      tail.push(basename(target));
      target = parent;
    }
  }
}
function insideRoot(root, target) {
  const rel = relative(root, target);
  return rel === "" || (!rel.startsWith("..") && !isAbsolute(rel));
}
function checkUrl(raw) {
  if (typeof raw === "string" && (raw === "about:blank" || raw.startsWith("about:blank#") ||
      raw === "about:srcdoc" || raw.startsWith("about:srcdoc#"))) {
    return { ok: true, kind: "inert", inert: true };
  }
  let url;
  try {
    url = new URL(String(raw));
  } catch (error) {
    return { ok: false, reason: "not a valid URL" };
  }
  if (url.protocol === "file:") {
    if (url.host !== "" && url.host !== "localhost") return { ok: false, reason: "remote file hosts are not allowed" };
    let rawPath;
    try {
      rawPath = fileURLToPath(url);
    } catch (error) {
      return { ok: false, reason: "file URL cannot be converted to a local path" };
    }
    const resolved = canonicalPath(rawPath);
    if (resolved === null) return { ok: false, reason: "file path could not be resolved safely (realpath failed)" };
    const target = foldPath(resolved);
    for (const root of fileRoots) if (insideRoot(root, target)) return { ok: true, kind: "file" };
    return { ok: false, reason: "file is outside every --allow-root" };
  }
  if (url.protocol === "http:" || url.protocol === "https:") {
    if (url.username || url.password) return { ok: false, reason: "credentials in URLs are not allowed" };
    if (allowedOrigins.has(url.origin)) return { ok: true, kind: "http" };
    return { ok: false, reason: `origin ${url.origin} is not in --allow-origin` };
  }
  if (url.protocol === "about:" && (url.href === "about:blank" || url.href === "about:srcdoc")) {
    return { ok: true, kind: "inert", inert: true };
  }
  return { ok: false, reason: `scheme ${url.protocol} is not allowed` };
}
const startupVerdict = checkUrl(options.url);
if (!startupVerdict.ok) usage(`--url is not an allowed source: ${startupVerdict.reason}`);

// ---------------------------------------------------------------- protocol

const nowNs = () => Number(process.hrtime.bigint());
const write = (object) => process.stdout.write(JSON.stringify(object) + "\n");
const log = (level, msg) => write({ type: "log", level, msg });

class Refused extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}
const refuse = (code, message) => {
  throw new Refused(code, message);
};
class Interrupted extends Error {}

// A drag that was stopped after it began. The button is up again, but the
// steps already taken may have had an effect: the receipt is `uncertain`.
class DragStopped extends Error {
  constructor(code, detail) {
    super(detail);
    this.code = code;
    this.detail = detail;
  }
}

const scene = {
  url: "",
  title: "",
  foreground: false,
  visible: false,
  mapped: false,
  viewport: { w: 0, h: 0, dpr: 1 },
  epoch: 0,
  revision: 0,
};
// Set when a main-frame navigation or a new document was announced, even if
// every field the scene reading compares happens to be identical (same-URL
// reload). The next syncScene still starts a new scene generation.
let pendingDocument = null;
let mappingLoss = 0;
let inputContext = null;
let inputLayout = 0;
let observedLayout = 0;
let pendingNavigation = null;
let lastDomEpoch = 0;
// Batch keyed credit: the exact debounced DOM epoch whose revision was already
// charged by a title scene. A later real mutation batch increments normally.
let creditedDomEpoch = null;
let sceneSyncTail = Promise.resolve();
const sceneFields = () => ({
  url: scene.url,
  title: scene.title,
  foreground: scene.foreground,
  visible: scene.visible,
  viewport: { ...scene.viewport },
  epoch: scene.epoch,
  revision: scene.revision,
});
const emitEvent = (fields) =>
  write({ type: "event", ...fields, epoch: scene.epoch, revision: scene.revision });

const caps = () => ({
  device: "browser",
  version: VERSION,
  protocol: PROTOCOL,
  engine: { ...engine },
  ops: OPS,
  formats: ["jpeg", "png"],
  scales: ["css", "device"],
  events: ["scene", "dialog", "console", "user_input", "navigation", "mutation"],
  eval_props: EVAL_PROPS,
  limits: { candidates: MAX_CANDIDATES, eval_matches: MAX_EVAL_MATCHES },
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

// Answers a request, or reports why it produced nothing.
function guard(id, type, work) {
  Promise.resolve()
    .then(work)
    .catch((error) => {
      const refused = error instanceof Refused;
      const message = String(error?.message ?? error);
      if (!refused) log("error", `${type} ${id} failed: ${message}`);
      write({ id, type, error: { code: refused ? error.code : "internal", message } });
    });
}

// ------------------------------------------------------------------ scene

let browser = null;
let context = null;
let page = null;
let browserPid = null;
// Filled once the browser is launched, before any request is read: the
// channel that was requested plus the engine identity it actually started.
let engine = { channel, product: "", version: "" };

async function describeEngine(started, channel) {
  const info = { channel, product: "", version: "" };
  if (!started) return info;
  try {
    info.version = started.version();
    const cdp = await started.newBrowserCDPSession();
    try {
      const version = await cdp.send("Browser.getVersion");
      if (typeof version?.product === "string") info.product = version.product;
    } finally {
      await cdp.detach().catch(() => {});
    }
  } catch (error) {
    log("warn", `engine probe failed: ${error?.message ?? error}`);
  }
  return info;
}
let closing = false;
let cdpSession = null;
let mainFrameId = null;
let isolatedContext = null;

async function setupIsolatedWorld(cdp) {
  cdpSession = cdp;
  await cdp.send("Page.enable");
  await cdp.send("Runtime.enable");
  const tree = await cdp.send("Page.getFrameTree");
  mainFrameId = tree.frameTree.frame.id;
  cdp.on("Runtime.executionContextCreated", ({ context }) => {
    if (context.name === "hr-isolated" && context.auxData?.frameId === mainFrameId) {
      isolatedContext = context;
      observedLayout = 0;
    }
  });
  cdp.on("Runtime.executionContextDestroyed", ({ executionContextId }) => {
    if (isolatedContext?.id === executionContextId) isolatedContext = null;
  });
  cdp.on("Runtime.executionContextsCleared", () => { isolatedContext = null; });
  cdp.on("Runtime.bindingCalled", (event) => {
    // Destruction of the preceding world can lag creation of its replacement.
    if (event.name !== "__hrIsolatedSignal" || !isolatedContext || event.executionContextId !== isolatedContext.id) return;
    let message;
    try { message = JSON.parse(event.payload); } catch (error) { return; }
    if (!message || typeof message.kind !== "string") return;
    if (Number.isSafeInteger(message.layout) && message.layout > observedLayout) observedLayout = message.layout;
    onSignal(message.kind, message.payload, message.url, message.layout);
  });
  // Binding is exposed ONLY to the hr-isolated world; page / main-world
  // scripts have no __hrSignal function and cannot forge batches or focus.
  await cdp.send("Runtime.addBinding", { name: "__hrIsolatedSignal", executionContextName: "hr-isolated" });
  await cdp.send("Page.addScriptToEvaluateOnNewDocument", { source: INIT_SCRIPT, worldName: "hr-isolated" });
}

async function isolatedEval(expression, timeoutMs = SCENE_READ_MS) {
  const until = Date.now() + timeoutMs;
  let lastError = null;
  while (Date.now() < until) {
    const cdp = cdpSession;
    const id = isolatedContext?.id;
    if (cdp && id !== undefined) {
      try {
        const result = await cdp.send("Runtime.evaluate", {
          expression, contextId: id, returnByValue: true, awaitPromise: true,
        });
        if (!result.exceptionDetails) return result.result?.value;
        lastError = new Error(result.exceptionDetails.text || "isolated evaluation failed");
      } catch (error) { lastError = error; }
    }
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error("isolated scene channel unavailable" + (lastError ? ": " + lastError.message : ""));
}

async function isolatedSetOwn(n) {
  try { await isolatedEval("__hrSetOwn(" + (Number(n) | 0) + ")"); } catch (error) { /* page gone */ }
}

async function readScene() {
  const info = await isolatedEval("__hrReadScene()");
  if (!info || typeof info.title !== "string" || typeof info.url !== "string") {
    throw new Error("invalid isolated scene snapshot");
  }
  const mapped = info.mapped === true && Math.round(info.w * info.dpr) > 0 && Math.round(info.h * info.dpr) > 0;
  return {
    url: info.url,
    title: info.title,
    foreground: !!info.foreground,
    visible: !!info.visible && mapped,
    mapped,
    layout: info.layout,
    w: Number(info.w),
    h: Number(info.h),
    dpr: Number(info.dpr),
    domPending: !!info.domPending,
    domEpoch: Number(info.domEpoch) | 0,
  };
}

// Applies a fresh reading. A change of URL, title, focus, visibility or
// viewport starts a new epoch and is announced once. A main-frame document
// replacement/navigation forces a new epoch even when all those fields are
// identical (same-URL reload is still a new document with new script state).
function applyScene(now, force = false) {
  const mappingChanged = now.mapped !== scene.mapped ||
    now.w !== scene.viewport.w || now.h !== scene.viewport.h || now.dpr !== scene.viewport.dpr;
  const changed =
    force ||
    now.url !== scene.url ||
    now.title !== scene.title ||
    now.foreground !== scene.foreground ||
    now.visible !== scene.visible ||
    mappingChanged;
  if (!changed) return false;
  scene.url = now.url;
  scene.title = now.title;
  scene.foreground = now.foreground;
  scene.visible = now.visible;
  if (mappingChanged) forgetPointer();
  scene.mapped = now.mapped;
  scene.viewport = { w: now.w, h: now.h, dpr: now.dpr };
  scene.epoch += 1;
  scene.revision += 1;
  emitEvent({ kind: "scene", ...sceneFields() });
  return true;
}

function flushNavigation() {
  if (pendingNavigation === null) return;
  const url = pendingNavigation;
  pendingNavigation = null;
  emitEvent({ kind: "navigation", url });
}

function documentChanged() {
  // Retire the return point immediately, even if the URL did not change
  // and the next scene read is still waiting for the isolated world.
  forgetPointer();
  if (pendingDocument) {
    clearTimeout(pendingDocument.timer);
    pendingDocument.inputs = null;
  }
  pendingDocument = { inputs: [] };
  scheduleRefresh();
}

function reportInput(payload, url, layout) {
  if (!Number.isSafeInteger(layout) || layout < 1) return;
  const pending = pendingDocument;
  if (!pending) {
    if (url !== scene.url || inputContext !== isolatedContext) return;
    if (layout !== inputLayout || layout < observedLayout) {
      // Never relabel a transitional input when the resize read completes.
      if (layout > inputLayout) scheduleRefresh();
      return;
    }
    if (scene.mapped || payload.input === "keydown") emitEvent({ kind: "user_input", ...payload });
    return;
  }
  // Share the scheduled scene read. Bound both retained input and wait time
  // even if CDP never settles. A replacement gets a separate buffer.
  if (!pending.inputs || pending.inputs.length >= MAX_PENDING_INPUTS) return;
  if (!pending.inputs.length) {
    pending.context = isolatedContext;
    pending.url = url;
    pending.deadline = nowNs() + SCENE_READ_MS * 1e6;
    pending.timer = setTimeout(() => { pending.inputs = null; }, SCENE_READ_MS);
    pending.timer.unref();
  }
  if (pending.context === isolatedContext && pending.url === url) pending.inputs.push({ payload, layout });
}

async function syncSceneOnce() {
  // Serialized + snapshot version check: read the isolated-world snapshot and
  // its private DOM batch epoch together; if a mutation signal advanced the
  // consumed epoch while this read was in flight, the snapshot is stale and
  // is discarded/re-read instead of applying an old title/revision/credit.
  for (;;) {
    const pending = pendingDocument;
    const context = isolatedContext;
    const lossAtStart = mappingLoss;
    const layoutAtStart = observedLayout;
    let next;
    try {
      next = await readScene();
      // A previous document's reply cannot acknowledge a newer navigation.
      if (pending !== pendingDocument || context !== isolatedContext || mappingLoss !== lossAtStart) continue;
      // A resize can even return to the same dimensions while this read
      // is pending. Retry only when a newer observation actually arrived.
      if (next.layout < observedLayout) {
        if (layoutAtStart < observedLayout) continue;
        throw new Error("stale isolated viewport snapshot");
      }
      // The isolated world and Playwright's frame notifications can arrive
      // in either order. Wait for another signal instead of polling a mismatch.
      if (next.url !== page.url() || (pendingNavigation !== null && pendingNavigation !== next.url)) {
        throw new Error("frame and document URLs disagree");
      }
    } catch (error) {
      if (pending) pending.inputs = null;
      throw error;
    }
    const epochAtRead = next.domEpoch;
    const pendingAtRead = next.domPending;
    // A consumed mutation newer than the snapshot means the await raced it.
    if (epochAtRead < lastDomEpoch) continue;
    pendingDocument = null;
    if (inputContext !== context || inputLayout !== next.layout || next.url !== scene.url) forgetPointer();
    inputContext = context;
    inputLayout = next.layout;
    const titleChanged = next.title !== scene.title;
    const inFlight = pendingAtRead || epochAtRead !== lastDomEpoch;
    applyScene(next, pending !== null);
    if (titleChanged && inFlight) {
      // Token-batch credit: only the exact next/observed debounced batch is
      // already charged by this title scene. page scripts cannot name it.
      creditedDomEpoch = pendingAtRead ? epochAtRead + 1 : epochAtRead;
    }
    flushNavigation();
    if (pending) {
      clearTimeout(pending.timer);
      if (!closing && pending.context === context && pending.url === next.url &&
          pending.inputs && nowNs() < pending.deadline) {
        for (const { payload, layout } of pending.inputs) reportInput(payload, pending.url, layout);
      }
    }
    return;
  }
}

function syncScene() {
  // One read/apply at a time even when capture, act, scene and refresh callers
  // overlap; every caller gets the settled result of its queued run.
  const run = sceneSyncTail.then(syncSceneOnce);
  sceneSyncTail = run.catch(() => {});
  return run;
}

// Coalesced refresh for signals that arrive in bursts.
let refreshing = null;
let refreshAgain = false;
function scheduleRefresh() {
  if (closing) return;
  if (refreshing) {
    refreshAgain = true;
    return;
  }
  refreshing = (async () => {
    do {
      refreshAgain = false;
      await syncScene();
    } while (refreshAgain);
  })().catch(error => log("warn", `scene refresh failed: ${error.message}`)).finally(() => {
    refreshing = null;
    if (refreshAgain) scheduleRefresh();
  });
}

// --------------------------------------------------------------- geometry

function rectOf(roi) {
  if (roi === undefined || roi === null) return null;
  if (typeof roi !== "object" || Array.isArray(roi)) refuse("invalid_request", "roi must be an object");
  for (const key of ["x", "y", "width", "height"]) {
    // Whole CSS pixels. The geometry of a frame is reported against an
    // integer origin, so a fractional rectangle could not be described.
    if (!Number.isInteger(roi[key])) {
      refuse("invalid_request", `roi.${key} must be a whole number of CSS pixels`);
    }
  }
  return { x: roi.x, y: roi.y, width: roi.width, height: roi.height };
}

function checkClip(clip) {
  if (!scene.mapped) refuse("roi_outside_viewport", "no usable viewport mapping");
  const { w, h } = scene.viewport;
  if (
    clip.x < 0 ||
    clip.y < 0 ||
    clip.width < 1 ||
    clip.height < 1 ||
    clip.x + clip.width > w ||
    clip.y + clip.height > h
  ) {
    refuse("roi_outside_viewport", `the rectangle is outside the ${w}x${h} viewport`);
  }
}

// Nearest integer, halves up: how Chrome snaps a clip coordinate given in
// CSS pixels to a device pixel.
const roundHalfUp = (value) => Math.floor(value + 0.5);

// The shape of a point of the request: an object with finite numbers in it.
function checkPoint(value, name) {
  if (typeof value !== "object" || value === null || !Number.isFinite(value.x) || !Number.isFinite(value.y)) {
    refuse("invalid_request", `${name} must be an object with numeric x and y`);
  }
  return { x: value.x, y: value.y };
}

function pointOf(value, name = "at") {
  const point = checkPoint(value, name);
  if (point.x < 0 || point.y < 0 || point.x >= scene.viewport.w || point.y >= scene.viewport.h) {
    refuse("out_of_viewport", `the point is outside the ${scene.viewport.w}x${scene.viewport.h} viewport`);
  }
  return point;
}

// How many pointer moves a drag from one point to another takes.
function dragSteps(from, to) {
  const distance = Math.hypot(to.x - from.x, to.y - from.y);
  return Math.min(DRAG_MAX_STEPS, Math.max(1, Math.ceil(distance / DRAG_STEP_PX)));
}

function imageSize(bytes) {
  if (bytes.length > 24 && bytes[0] === 0x89 && bytes[1] === 0x50) {
    return { width: bytes.readUInt32BE(16), height: bytes.readUInt32BE(20) };
  }
  let offset = 2;
  while (offset + 9 < bytes.length) {
    if (bytes[offset] !== 0xff) {
      offset += 1;
      continue;
    }
    const marker = bytes[offset + 1];
    if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
      return { height: bytes.readUInt16BE(offset + 5), width: bytes.readUInt16BE(offset + 7) };
    }
    offset += 2 + bytes.readUInt16BE(offset + 2);
  }
  return refuse("capture_failed", "the captured image has no readable size");
}

// ---------------------------------------------------------------- objects

// object_id -> element handle, for the current document only.
const objects = new Map();
let ids = null;
let activeActs = 0;
const trash = [];

function discard(handle) {
  trash.push(handle);
  if (activeActs === 0) flushTrash();
}
function flushTrash() {
  if (activeActs > 0) return;
  while (trash.length) trash.pop().dispose().catch(() => {});
}
function resetObjects() {
  for (const handle of objects.values()) discard(handle);
  objects.clear();
  if (ids) {
    discard(ids);
    ids = null;
  }
}
function dropObject(objectId) {
  const handle = objects.get(objectId);
  if (!handle) return;
  objects.delete(objectId);
  discard(handle);
}

async function candidates(msg) {
  await syncScene();
  // Everything in one reply belongs to this exact scene generation and
  // revision. The metadata is sampled before the listing; a change during the
  // listing makes the reply `scene_changed` instead of a mixed snapshot.
  const epoch = scene.epoch;
  const revision = scene.revision;
  const captured_ns = nowNs();
  const viewport = { ...scene.viewport };
  const roi = rectOf(msg.roi);
  const clip = roi ?? { x: 0, y: 0, width: viewport.w, height: viewport.h };
  checkClip(clip);
  if (!ids) ids = await page.evaluateHandle(() => ({ map: new WeakMap(), next: 0 }));
  const handle = await page.evaluateHandle((clip) => {
    const pointer = (e) => e && getComputedStyle(e).cursor === "pointer";
    return [...document.querySelectorAll("body *")]
      .filter((e) => {
        if (e.closest("a,iframe,form[action],[disabled]")) return false;
        const r = e.getBoundingClientRect();
        const x = r.x + r.width / 2;
        const y = r.y + r.height / 2;
        if (
          r.width < 8 ||
          r.height < 8 ||
          // The whole box must lie in the listed rectangle, not only its
          // centre: a candidate half outside an authorized ROI is not an
          // actionable member of it.
          r.x < clip.x ||
          r.y < clip.y ||
          r.x + r.width > clip.x + clip.width ||
          r.y + r.height > clip.y + clip.height
        ) {
          return false;
        }
        if (
          !e.matches(
            "button,input[type=text],input:not([type]),textarea,[role=button],[role=checkbox]",
          ) &&
          (!pointer(e) || pointer(e.parentElement))
        ) {
          return false;
        }
        const top = document.elementFromPoint(x, y);
        return (
          !!top &&
          e.contains(top) &&
          e.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }) &&
          !/^reset$/i.test(e.innerText?.trim())
        );
      })
      .slice(0, 128);
  }, clip);
  try {
    const items = await handle.evaluate((elements, ids) => {
      return elements.map((e) => {
        const r = e.getBoundingClientRect();
        const label = (
          e.innerText ||
          e.getAttribute("aria-label") ||
          e.getAttribute("alt") ||
          e.placeholder ||
          ""
        )
          .trim()
          .slice(0, 40);
        const selected =
          e.matches(
            ":checked,[aria-checked=true],[aria-pressed=true],[aria-selected=true]",
          ) || [...e.classList].some((c) => /(^|[-_])(checked|selected)$/i.test(c));
        if (!ids.map.has(e)) ids.map.set(e, ++ids.next);
        return {
          object_id: ids.map.get(e),
          kind: e.matches("input,textarea") ? "field" : e.matches("button") ? "button" : "control",
          label,
          x: Math.round(r.x),
          y: Math.round(r.y),
          w: Math.round(r.width),
          h: Math.round(r.height),
          selected,
        };
      });
    }, ids);
    const properties = await handle.getProperties();
    items.forEach((item, index) => {
      item.generation = scene.epoch;
      const element = properties.get(String(index))?.asElement();
      if (!element) return;
      const previous = objects.get(item.object_id);
      objects.set(item.object_id, element);
      if (previous) discard(previous);
    });
    while (objects.size > MAX_OBJECTS) {
      const [objectId, element] = objects.entries().next().value;
      objects.delete(objectId);
      discard(element);
    }
    await syncScene();
    if (scene.epoch !== epoch || scene.revision !== revision) {
      refuse(
        "scene_changed",
        `the scene changed while candidates were listed (${epoch}.${revision} -> ${scene.epoch}.${scene.revision})`,
      );
    }
    return { items, epoch, revision, captured_ns, viewport, roi: clip };
  } finally {
    await handle.dispose();
  }
}

// ---------------------------------------------------------------- capture

// Playwright takes a whole CSS span. Extend it only when the centre of
// the last captured pixel still maps short of the last requested CSS pixel.
// At subunit DPR, some CSS pixels have no centre, so keep device-grid coverage.
function captureSpan(start, span, limit, originDev, k) {
  const far = start + span;
  if (k === 1 || far === limit) return span;
  const end = originDev + roundHalfUp(span * k);
  const short = k < 1
    ? end < Math.ceil(far * k - 0.5)
    : Math.floor((end - 0.5) / k) < far - 1;
  return short ? span + 1 : span;
}

async function capture(msg) {
  await syncScene();
  const epoch = scene.epoch;
  const scale = msg.scale ?? "css";
  if (!["css", "device"].includes(scale)) refuse("invalid_request", "scale must be css or device");
  const format = msg.format ?? "jpeg";
  if (!["jpeg", "png"].includes(format)) refuse("unsupported_format", `unsupported format ${format}`);
  const quality = msg.quality ?? 90;
  if (!Number.isInteger(quality) || quality < 0 || quality > 100) {
    refuse("invalid_request", "quality must be an integer from 0 to 100");
  }
  const caret = msg.caret ?? "initial";
  if (!["initial", "hide"].includes(caret)) refuse("invalid_request", "caret must be initial or hide");
  const roi = rectOf(msg.roi);
  const clip = roi ?? { x: 0, y: 0, width: scene.viewport.w, height: scene.viewport.h };
  checkClip(clip);
  // A frame is made of device pixels. Chrome snaps the clip to the device
  // pixel grid (nearest, halves up), and Playwright floors the clip size to
  // whole CSS pixels before Chrome sees it, so a clip cannot simply be
  // written in device pixels. The clip is therefore placed a quarter device
  // pixel inside the device pixel the frame must start at, where snapping
  // to the nearest or to the next pixel both land on that pixel, and its
  // size stays whole CSS pixels. At k = 1 nothing moves.
  const k = scale === "device" ? scene.viewport.dpr : 1;
  const originDev = { x: roundHalfUp(clip.x * k), y: roundHalfUp(clip.y * k) };
  const aligned = {
    x: k === 1 || originDev.x === 0 ? clip.x : (originDev.x - 0.25) / k,
    y: k === 1 || originDev.y === 0 ? clip.y : (originDev.y - 0.25) / k,
    width: captureSpan(clip.x, clip.width, scene.viewport.w, originDev.x, k),
    height: captureSpan(clip.y, clip.height, scene.viewport.h, originDev.y, k),
  };
  const shot = { type: format, clip: aligned, scale, caret };
  if (format === "jpeg") shot.quality = quality;
  const started = nowNs();
  let bytes;
  try {
    bytes = await page.screenshot(shot);
  } catch (error) {
    refuse("capture_failed", String(error?.message ?? error));
  }
  const finished = nowNs();
  await syncScene();
  // A frame belongs to one scene; a capture that spanned a change is dropped.
  if (scene.epoch !== epoch) refuse("scene_changed", "the scene changed during capture");
  const { width, height } = imageSize(bytes);
  return {
    frame: { w: width, h: height, format, bytes: bytes.toString("base64") },
    // What the frame really shows: device pixels `origin_dev` .. `origin_dev
    // + (width, height)` of the viewport, in the device pixel grid of the
    // ratio `dpr`, plus the rectangle that was asked for. The host converts
    // between the two spaces with this and never guesses.
    geometry: {
      roi: { x: clip.x, y: clip.y, width: clip.width, height: clip.height },
      origin_dev: originDev,
      scale,
      dpr: scene.viewport.dpr,
      width,
      height,
      viewport: { w: scene.viewport.w, h: scene.viewport.h },
    },
    started_ns: started,
    finished_ns: finished,
  };
}

// ------------------------------------------------------------------- eval

// A restricted DOM query, never arbitrary script: `expr` is a selector and
// `args` names the properties to read from each match. Keep the names in step
// with EVAL_PROPS.
async function evaluate(msg) {
  if (typeof msg.expr !== "string" || msg.expr === "") {
    refuse("invalid_request", "eval needs a selector in expr");
  }
  const props = msg.args ?? [];
  if (!Array.isArray(props) || props.some((name) => !EVAL_PROPS.includes(name))) {
    refuse("invalid_request", `eval args must name properties: ${EVAL_PROPS.join(", ")}`);
  }
  await syncScene();
  const value = await page.evaluate(
    ({ expr, props, limit, maxText }) => {
      const text = (s) => (typeof s === "string" ? s.slice(0, maxText) : null);
      const attr = (name) => (e) => e.getAttribute(name);
      const getters = {
        tagName: (e) => e.tagName.toLowerCase(),
        id: (e) => e.id,
        className: (e) => e.getAttribute("class"),
        innerText: (e) => text(e.innerText),
        textContent: (e) => text(e.textContent),
        value: (e) => (typeof e.value === "string" ? text(e.value) : null),
        checked: (e) => !!e.checked,
        disabled: (e) => !!e.disabled,
        hidden: (e) => !!e.hidden,
        href: (e) => e.href ?? null,
        src: (e) => e.src ?? null,
        type: attr("type"),
        name: attr("name"),
        placeholder: attr("placeholder"),
        role: attr("role"),
        ariaLabel: attr("aria-label"),
        title: attr("title"),
        visible: (e) => e.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }),
        rect: (e) => {
          const r = e.getBoundingClientRect();
          return { x: r.x, y: r.y, w: r.width, h: r.height };
        },
      };
      let matches;
      try {
        matches = [...document.querySelectorAll(expr)];
      } catch (error) {
        return null;
      }
      return matches
        .slice(0, limit)
        .map((e) => Object.fromEntries(props.map((name) => [name, getters[name](e)])));
    },
    { expr: msg.expr, props, limit: MAX_EVAL_MATCHES, maxText: MAX_TEXT },
  );
  if (value === null) refuse("invalid_request", `not a valid selector: ${msg.expr}`);
  return { value };
}

// ------------------------------------------------------------- device acts

let stopped = false;
let stopReason = "";
const stopController = new AbortController();
const held = { keys: new Set(), buttons: new Set() };
const acts = new Map();
let deviceChain = Promise.resolve();
// Releases do not queue behind a running act. A held key or button must come
// up at the next opportunity even while the act that pressed it is still
// sleeping through a long hold. This chain only orders releases among
// themselves.
let releaseChain = Promise.resolve();
// Every physical up (act key/button release, explicit release, interrupted-act
// cleanup, estop, shutdown) enters through this one ordered chain.
function queueRelease(operation) {
  const run = releaseChain.then(operation);
  releaseChain = run.catch((error) => {
    log("error", `release failed: ${String(error?.message ?? error)}`);
  });
  return run;
}

const checkpoint = () => {
  if (stopped) throw new Interrupted();
};
function sleep(ms) {
  if (!ms) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const signal = stopController.signal;
    if (signal.aborted) return reject(new Interrupted());
    const onAbort = () => {
      clearTimeout(timer);
      reject(new Interrupted());
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

async function buttonDown(button, clickCount = 1) {
  held.buttons.add(button);
  try {
    await page.mouse.down({ button, clickCount });
  } catch (error) {
    held.buttons.delete(button);
    throw error;
  }
}
async function buttonUp(button, clickCount = 1) {
  await queueRelease(async () => {
    if (!held.buttons.has(button)) return;
    await page.mouse.up({ button, clickCount });
    held.buttons.delete(button);
  });
}
async function keyDown(key) {
  held.keys.add(key);
  try {
    await page.keyboard.down(key);
  } catch (error) {
    held.keys.delete(key);
    throw error;
  }
}
async function keyUp(key) {
  await queueRelease(async () => {
    if (!held.keys.has(key)) return;
    await page.keyboard.up(key);
    held.keys.delete(key);
  });
}

// A late move can only update the old document or viewport's position.
let pointer = { x: null, y: null };
function forgetPointer() {
  pointer = { x: null, y: null };
}
async function movePointer(x, y, options) {
  const position = pointer;
  await page.mouse.move(x, y, options);
  position.x = x;
  position.y = y;
}

// Missing evidence must not hold the device queue or delay emergency stop.
async function optionalRead(promise, timeoutMs) {
  const signal = stopController.signal;
  const result = promise.catch(() => null);
  if (signal.aborted) return null;
  let timer, stop;
  try {
    return await Promise.race([
      result,
      new Promise(resolve => {
        stop = () => resolve(null);
        timer = setTimeout(stop, timeoutMs);
        signal.addEventListener("abort", stop, { once: true });
      }),
    ]);
  } finally {
    clearTimeout(timer);
    signal.removeEventListener("abort", stop);
  }
}

function verifySceneStep() {
  if (stopped) return null;
  return optionalRead(syncScene().then(() => true), SCENE_READ_MS);
}

// Stop can release the button while the scene read is pending. Check again
// synchronously before the next movement or the drag's final release.
function checkDragStep(epoch, verified) {
  checkpoint();
  if (!verified) throw new Error("the drag scene could not be verified");
  if (scene.epoch !== epoch) refuse("epoch_mismatch", `the scene epoch is ${scene.epoch}`);
}

// Everything held goes up at once. Callers enter through releaseAll below,
// which serialises this snapshot/clear with explicit releases on releaseChain.
function releaseAllNow() {
  const keys = [...held.keys];
  const buttons = [...held.buttons];
  held.keys.clear();
  held.buttons.clear();
  return (async () => {
    const released = [];
    for (const key of keys) {
      try {
        await page.keyboard.up(key);
        released.push(`key:${key}`);
      } catch (error) {
        // Not confirmed lifted: keep it so a later release can try again.
        held.keys.add(key);
      }
    }
    for (const button of buttons) {
      try {
        await page.mouse.up({ button });
        released.push(`button:${button}`);
      } catch (error) {
        // Not confirmed lifted: keep it so a later release can try again.
        held.buttons.add(button);
      }
    }
    return released;
  })();
}

// All physical releases (explicit release messages, an interrupted act, estop
// and shutdown) share one ordered chain. Two independent callers that both
// inspect the held sets can otherwise issue duplicate keyup/mouseup, or one can
// claim a key the other is already lifting. This chain only orders releases; it
// never waits behind a running act, and estop still latches/aborts immediately.
function releaseAll() {
  return queueRelease(() => releaseAllNow());
}

async function resetOwn() {
  try {
    await isolatedSetOwn(0);
  } catch (error) {
    /* the page is gone */
  }
}

// Trusted pointerdown / keydown / wheel events this act will produce. The
// page uses the count to tell the adapter's own input from anyone else's.
function ownEvents(op, count) {
  switch (op) {
    case "click":
      return count;
    case "dblclick":
      return 2;
    case "press":
    case "key_down":
    case "hold_key":
    case "hold_button":
    case "drag":
    case "scroll":
      return 1;
    default:
      return 0;
  }
}

// Playwright clears a text field by selecting all and pressing Delete. A count
// would consume unrelated input if no key arrived. Corroborate the isolated
// event with the same event on this exact candidate, never just its position.
let clearing = null;
async function watchClear(element) {
  const pending = element.evaluateHandle(field => {
    let stamp;
    const stop = () => {
      clearTimeout(timer);
      field.removeEventListener("keydown", observe, true);
      return stamp;
    };
    const observe = event => {
      if (!event.isTrusted || event.target !== field || event.key !== "Delete") return;
      stop();
      if (field.selectionStart === 0 && field.selectionEnd === field.value.length) stamp = event.timeStamp;
    };
    // Also detach when the page survives but the control channel is gone.
    const timer = setTimeout(stop, 1500);
    field.addEventListener("keydown", observe, true);
    return stop;
  }).catch(() => null);
  const watch = await optionalRead(pending, CLEAR_WATCH_MS);
  if (!watch) pending.then(late => { if (late) stopWatchingClear(late); });
  return watch;
}

function finishClear(stamp) {
  const clear = clearing;
  clearing = null;
  if (clear?.key && clear.key.stamp !== stamp && !pendingDocument &&
      clear.context === isolatedContext && clear.epoch === scene.epoch) {
    reportInput(clear.key.payload, clear.key.url, clear.key.layout);
  }
}

async function stopWatchingClear(watch) {
  // Late cleanup owns only its handle, never a subsequent act's input.
  const stamp = await optionalRead(watch.evaluate(stop => stop()), CLEAR_WATCH_MS);
  watch.dispose().catch(() => {});
  return stamp;
}

// A coordinate fill has no object id to bind the target to. The topmost
// hit element at the point becomes a real DOM handle and is validated with
// the same checks as an object target; that exact handle is what gets filled
// (and what watchClear observes when the text is empty). Nothing is filled
// unless the element on top is a visible, enabled, unblocked text control.
async function fillTargetAt(point) {
  let handle;
  try {
    handle = await page.evaluateHandle(
      ([x, y]) => document.elementFromPoint(x, y),
      [point.x, point.y],
    );
  } catch (error) {
    refuse("target_detached", "the target at the point is no longer on the page");
  }
  const element = handle.asElement();
  if (!element) {
    discard(handle);
    refuse("not_fillable", "no text input or textarea at the point");
  }
  let info;
  try {
    info = await element.evaluate(
      (e, [x, y]) => {
        const stack = document.elementsFromPoint(x, y);
        const top = stack[0] ?? null;
        // Chrome's aria-disabled rule: the nearest element (self first) with a
        // non-empty value decides; the raw value is lowercased without trimming
        // and only exactly "false" enables. Every other value (true, whitespace,
        // zero or an invalid token) is disabled. An empty/bare attribute is
        // treated as no declaration and inheritance continues upward.
        let ariaDisabled = false;
        for (let node = e; node; node = node.parentElement) {
          const raw = node.getAttribute("aria-disabled");
          if (raw === null || raw === "") continue;
          ariaDisabled = raw.toLowerCase() !== "false";
          break;
        }
        return {
          connected: e.isConnected,
          visible: e.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }),
          hit: !!top && (e === top || e.contains(top)),
          blocked:
            !!e.closest("a,iframe,form[action],[disabled]") ||
            e.matches(":disabled") ||
            /^reset$/i.test(e.innerText?.trim() ?? ""),
          fillable: e.matches("input[type=text],input:not([type]),textarea"),
          // A text control hidden below the topmost hit is an occluded
          // target; anything else at the point is simply not fillable.
          coveredFillable: stack
            .slice(1)
            .some(other => other.matches("input[type=text],input:not([type]),textarea")),
          // Fill-only preflight: a readonly control or an effectively
          // aria-disabled control is known to refuse the text; report that
          // before Playwright waits for a fillable field.
          readonly: e.readOnly === true,
          ariaDisabled,
          inside: x >= 0 && x < innerWidth && y >= 0 && y < innerHeight,
        };
      },
      [point.x, point.y],
    );
  } catch (error) {
    discard(element);
    refuse("target_detached", "the element at the point is no longer on the page");
  }
  if (!info.connected) {
    discard(element);
    refuse("target_detached", "the element at the point left the page");
  }
  if (!info.visible) {
    discard(element);
    refuse("target_hidden", "the element at the point is not visible");
  }
  if (info.blocked) {
    discard(element);
    refuse("blocked_target", "the element at the point must not be acted on");
  }
  if (!info.inside) {
    discard(element);
    refuse("out_of_viewport", "the point is outside the viewport");
  }
  if (!info.hit) {
    discard(element);
    refuse("occluded", "another element covers the point");
  }
  if (!info.fillable) {
    discard(element);
    if (info.coveredFillable) refuse("occluded", "another element covers the text input at the point");
    refuse("not_fillable", "fill needs a text input or textarea");
  }
  if (info.readonly) {
    discard(element);
    refuse("blocked_target", "fill target is readonly");
  }
  if (info.ariaDisabled) {
    discard(element);
    refuse("blocked_target", "fill target is aria-disabled");
  }
  // The handle belongs to this act only, unlike listed object handles.
  // discard() defers disposal until no act is running.
  discard(element);
  return element;
}

// Resolves and validates the target of an act without touching the device.
async function planAct(msg) {
  const op = msg.op;
  const button = msg.button ?? "left";
  if (!BUTTONS.includes(button)) refuse("invalid_request", `button must be one of ${BUTTONS.join(", ")}`);
  const hold = msg.hold_ms ?? 0;
  if (!Number.isInteger(hold) || hold < 0) refuse("invalid_request", "hold_ms must be a non-negative integer");
  const count = msg.count ?? 1;
  if (!Number.isInteger(count) || count < 1 || count > 64) {
    refuse("invalid_request", "count must be an integer from 1 to 64");
  }
  const windowId = msg.window ?? null;
  if (windowId !== null && (!Number.isInteger(windowId) || windowId < 0)) {
    refuse("invalid_request", "window must be a non-negative integer");
  }
  const restore = msg.restore ?? false;
  if (typeof restore !== "boolean") refuse("invalid_request", "restore must be a boolean");
  const key = KEY_OPS.includes(op) ? msg.text : null;
  if (key !== null && (typeof key !== "string" || key === "")) {
    refuse("invalid_request", `${op} needs a key name in text`);
  }
  const heldButton = op === "hold_button" ? msg.text : null;
  if (heldButton !== null && !BUTTONS.includes(heldButton)) {
    refuse("invalid_request", `hold_button needs text as one of ${BUTTONS.join(", ")}`);
  }
  // Nothing to release: the receipt must not claim an effect that did not happen.
  if (op === "key_up" && !held.keys.has(key)) {
    refuse("not_pressed", `the key ${key} is not held`);
  }
  let delta = null;
  if (op === "scroll") {
    const parts = typeof msg.text === "string" ? msg.text.split(",") : [];
    delta = parts.length === 2 ? parts.map(Number) : [NaN, NaN];
    if (!delta.every(Number.isFinite)) refuse("invalid_request", 'scroll needs text as "dx,dy"');
  }
  if (op === "fill" && typeof msg.text !== "string") refuse("invalid_request", "fill needs text");
  const own = ownEvents(op, count);
  // `fill` may target `at` instead of an object; `drag` and `hover` still
  // need an object_id (a coordinate drag uses `from`).
  const needsElement = ["drag", "hover"].includes(op);
  // `from` is the origin of a coordinate drag, and only `drag` reads it.
  // Its type is checked whenever it is there, also when `object_id` is the
  // origin; its value then counts for nothing.
  const hasFrom = op === "drag" && msg.from !== undefined && msg.from !== null;
  if (hasFrom) checkPoint(msg.from, "from");
  let point = null;
  let element = null;

  if (own > 0) await isolatedSetOwn(own);
  if (USES_TARGET.includes(op) && msg.object_id !== undefined && msg.object_id !== null) {
    if (!Number.isInteger(msg.object_id)) refuse("invalid_request", "object_id must be an integer");
    element = objects.get(msg.object_id) ?? null;
    if (!element) refuse("unknown_object", `object ${msg.object_id} is not listed any more`);
    // For `drag`, `at` is the destination; the object is pressed at its centre.
    const at =
      op === "drag" || msg.at === undefined || msg.at === null ? null : pointOf(msg.at);
    let info;
    try {
      info = await element.evaluate(
        (e, [x, y, own]) => {
          const r = e.getBoundingClientRect();
          const cx = r.x + r.width / 2;
          const cy = r.y + r.height / 2;
          const px = x ?? cx;
          const py = y ?? cy;
          const top = document.elementFromPoint(px, py);
          // Same Chrome rule as fillTargetAt: nearest non-empty declaration,
          // raw value lowercased without trimming; only exact "false" enables.
          let ariaDisabled = false;
          for (let node = e; node; node = node.parentElement) {
            const raw = node.getAttribute("aria-disabled");
            if (raw === null || raw === "") continue;
            ariaDisabled = raw.toLowerCase() !== "false";
            break;
          }
          return {
            connected: e.isConnected,
            visible: e.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }),
            hit: !!top && (e === top || e.contains(top)),
            blocked:
              !!e.closest("a,iframe,form[action],[disabled]") ||
              /^reset$/i.test(e.innerText?.trim() ?? ""),
            fillable: e.matches("input[type=text],input:not([type]),textarea"),
            readonly: e.readOnly === true,
            ariaDisabled,
            inside: px >= 0 && px < innerWidth && py >= 0 && py < innerHeight,
            px,
            py,
          };
        },
        [at?.x ?? null, at?.y ?? null, own],
      );
    } catch (error) {
      dropObject(msg.object_id);
      refuse("target_detached", "the object is no longer on the page");
    }
    if (!info.connected) {
      dropObject(msg.object_id);
      refuse("target_detached", "the object left the page");
    }
    if (!info.visible) refuse("target_hidden", "the object is not visible");
    if (info.blocked) refuse("blocked_target", "the object must not be acted on");
    // The origin of an object drag is the centre of the object.
    if (op === "drag" && !info.inside) {
      refuse("out_of_viewport", "the centre of the object is outside the viewport");
    }
    if (!info.hit) refuse("occluded", "another element covers the point");
    if (op === "fill" && !info.fillable) refuse("not_fillable", "fill needs a text input or textarea");
    // Readonly and aria-disabled only stop fill: the same control can still
    // be clicked, dragged or reached by the pointer like any other element.
    if (op === "fill" && info.readonly) refuse("blocked_target", "fill target is readonly");
    if (op === "fill" && info.ariaDisabled) refuse("blocked_target", "fill target is aria-disabled");
    point = { x: info.px, y: info.py };
  } else if (USES_TARGET.includes(op)) {
    if (op === "drag") {
      if (!hasFrom) refuse("invalid_request", "drag needs object_id or from as its origin");
      point = pointOf(msg.from, "from");
    } else {
      if (needsElement) refuse("invalid_request", `${op} needs object_id`);
      if (msg.at === undefined || msg.at === null) refuse("invalid_request", `${op} needs at or object_id`);
      point = pointOf(msg.at);
    }
  }
  if (op === "fill" && !element) {
    element = await fillTargetAt(point);
  }
  const plan = {
    op,
    button,
    hold,
    count,
    key,
    heldButton,
    delta,
    element,
    point,
    destination: null,
    epoch: msg.epoch,
    windowId,
    restore,
    text: msg.text,
    notes: [],
  };
  if (op === "drag") {
    if (msg.at === undefined || msg.at === null) refuse("invalid_request", "drag needs at as its destination");
    plan.destination = pointOf(msg.at);
    if (point.x === plan.destination.x && point.y === plan.destination.y) {
      refuse("invalid_request", "drag needs an origin different from its destination");
    }
    if (hasFrom && element) plan.notes.push("from ignored: object_id is the origin");
  }
  return plan;
}

// The page this adapter last brought to the front, if any.
let front = null;

async function execute(plan, began) {
  const {
    op,
    button,
    hold,
    count,
    key,
    heldButton,
    delta,
    element,
    point,
    destination,
    epoch,
    windowId,
    restore,
    text,
    notes,
  } = plan;
  const beganNow = () => {
    began.value = true;
  };
  const noteWindow = () => notes.push(windowId === null ? "window: none" : `window ${windowId}`);
  switch (op) {
    case "click":
      // Nothing may touch the device before the first checkpoint, and the
      // pointer move is already a device step.
      checkpoint();
      beganNow();
      await movePointer(point.x, point.y);
      for (let i = 0; i < count; i += 1) {
        checkpoint();
        await buttonDown(button);
        await sleep(hold);
        checkpoint();
        await buttonUp(button);
      }
      break;
    case "dblclick":
      checkpoint();
      beganNow();
      await movePointer(point.x, point.y);
      for (const clickCount of [1, 2]) {
        checkpoint();
        await buttonDown(button, clickCount);
        await sleep(hold);
        checkpoint();
        await buttonUp(button, clickCount);
      }
      break;
    case "fill":
      checkpoint();
      beganNow();
      await element.fill(text, { timeout: 1000 });
      break;
    case "press":
      checkpoint();
      beganNow();
      await keyDown(key);
      await sleep(hold);
      checkpoint();
      await keyUp(key);
      break;
    case "key_down":
      checkpoint();
      beganNow();
      await keyDown(key);
      break;
    case "key_up":
      checkpoint();
      beganNow();
      await keyUp(key);
      break;
    case "hold_key":
      checkpoint();
      beganNow();
      await keyDown(key);
      break;
    case "hold_button":
      checkpoint();
      beganNow();
      await buttonDown(heldButton);
      break;
    case "move":
    case "hover": {
      checkpoint();
      beganNow();
      const position = pointer;
      const { x, y } = position;
      await movePointer(point.x, point.y);
      if (op === "move" && restore) {
        if (x === null) {
          notes.push("restore: no known pointer position");
          break;
        }
        // The requested move succeeded. Confirm its optional return point
        // against a fresh viewport before another device step.
        const verified = position === pointer && await verifySceneStep();
        checkpoint();
        if (position !== pointer || inputContext !== isolatedContext || inputLayout < observedLayout) {
          notes.push("pointer moved; restore skipped: viewport changed or navigation observed");
        } else if (!verified) {
          forgetPointer();
          notes.push("pointer moved; restore skipped: viewport unavailable");
        } else {
          await movePointer(x, y);
          notes.push(`pointer restored to ${x},${y}`);
        }
      }
      break;
    }
    case "drag": {
      checkpoint();
      beganNow();
      await movePointer(point.x, point.y);
      checkpoint();
      await buttonDown(button);
      // The scene is read again before every further step. Whatever stops
      // the drag, the button goes up again before the receipt is written.
      const steps = dragSteps(point, destination);
      let done = 0;
      try {
        for (; done < steps; done += 1) {
          checkDragStep(epoch, await verifySceneStep());
          // The last step lands on the destination itself.
          const last = done + 1 === steps;
          await movePointer(
            last ? destination.x : point.x + ((destination.x - point.x) * (done + 1)) / steps,
            last ? destination.y : point.y + ((destination.y - point.y) * (done + 1)) / steps,
          );
        }
        await sleep(hold);
        checkDragStep(epoch, await verifySceneStep());
      } catch (error) {
        const released = await buttonUp(button).then(
          () => true,
          () => false,
        );
        if (error instanceof Refused && error.code === "epoch_mismatch") {
          throw new DragStopped(
            "epoch_mismatch",
            `the scene epoch is ${scene.epoch} after ${done} of ${steps} steps; ` +
              `the destination was ${done === steps ? "reached" : "not reached"}; ` +
              `the ${button} button was ${released ? "released" : "not released"}`,
          );
        }
        throw error;
      }
      await buttonUp(button);
      break;
    }
    case "scroll":
      checkpoint();
      beganNow();
      await movePointer(point.x, point.y);
      checkpoint();
      await page.mouse.wheel(delta[0], delta[1]);
      break;
    case "focus": {
      checkpoint();
      beganNow();
      const previous =
        front && front !== page && !front.isClosed()
          ? front
          : (context.pages().find((other) => other !== page && !other.isClosed()) ?? null);
      await page.bringToFront();
      front = page;
      noteWindow();
      if (restore) {
        if (previous) {
          await previous.bringToFront();
          front = previous;
          notes.push("focus restored to the previous page");
        } else {
          notes.push("restore: no other page");
        }
      }
      break;
    }
    case "virtual_click": {
      checkpoint();
      beganNow();
      // A DOM click at the point: the real pointer does not move.
      const clicked = await page.evaluate(([x, y]) => {
        const target = document.elementFromPoint(x, y);
        if (!target) return false;
        target.click();
        return true;
      }, [point.x, point.y]);
      if (!clicked) refuse("occluded", "no element at the point");
      noteWindow();
      break;
    }
    default:
      refuse("unsupported_op", `unsupported op ${op}`);
  }
}

// Both checks can be waiting behind an older read. A late scene update
// cannot resume this act once either check rejects it.
function rejectBeforeAct(id, msg, verified) {
  let refusal;
  if (stopped) {
    refusal = ["estop", `the device is stopped: ${stopReason}`];
  } else if (!verified) {
    refusal = ["internal", "the action scene could not be verified"];
  } else if (msg.epoch !== scene.epoch) {
    refusal = ["epoch_mismatch", `the scene epoch is ${scene.epoch}`];
  } else if (msg.revision !== undefined && msg.revision !== null && msg.revision !== scene.revision) {
    refusal = ["revision_mismatch", `the scene revision is ${scene.revision}`];
  } else {
    return false;
  }
  const at = nowNs();
  writeAct(id, "rejected", ...refusal, at, at);
  return true;
}

async function runAct(job) {
  const { id, msg } = job;
  if (job.state !== "queued") return;
  job.state = "running";
  activeActs += 1;
  const began = { value: false };
  // Set once the page holds a count of this act's own input events.
  let armed = false;
  let applied = false;
  let clearWatch;
  let started = nowNs();
  try {
    if (stopped) return writeAct(id, "rejected", "estop", `the device is stopped: ${stopReason}`, started, started);
    if (!OPS.includes(msg.op)) return writeAct(id, "rejected", "unsupported_op", `unsupported op ${msg.op}`, started, started);
    if (!Number.isInteger(msg.epoch)) return writeAct(id, "rejected", "invalid_request", "epoch is required", started, started);
    const ttl = msg.ttl_ms;
    if (ttl !== undefined && ttl !== null && (!Number.isInteger(ttl) || ttl < 0)) {
      return writeAct(id, "rejected", "invalid_request", "ttl_ms must be a non-negative integer", started, started);
    }
    if (ttl !== undefined && ttl !== null && started - job.received > ttl * 1e6) {
      const waited = Math.round((started - job.received) / 1e6);
      return writeAct(id, "rejected", "expired", `the request waited ${waited} ms for ${ttl} ms`, started, started);
    }
    if (rejectBeforeAct(id, msg, await verifySceneStep())) return;
    if (!scene.mapped && (USES_TARGET.includes(msg.op) || msg.op === "hold_button")) {
      refuse("out_of_viewport", "no usable viewport mapping");
    }
    let plan;
    try {
      plan = await planAct(msg);
    } catch (error) {
      await resetOwn();
      throw error;
    }
    armed = true;
    if (plan.op === "fill" && plan.text === "") clearWatch = await watchClear(plan.element);
    // Resolving the target took a round trip. The scene is read again, so
    // that a change up to here is caught before the first device step.
    if (rejectBeforeAct(id, msg, await verifySceneStep())) return;
    started = nowNs();
    if (clearWatch) clearing = { context: isolatedContext, epoch: scene.epoch };
    await execute(plan, began);
    applied = true;
    const finished = nowNs();
    if (clearWatch) {
      if (clearing) clearing.closed = true;
      finishClear(await stopWatchingClear(clearWatch));
      clearWatch = null;
    }
    return writeAct(id, "applied", null, plan.notes.join("; "), started, finished);
  } catch (error) {
    if (clearWatch) finishClear();
    const finished = nowNs();
    if (error instanceof Interrupted) {
      await releaseAll();
      return writeAct(id, began.value ? "uncertain" : "rejected", "estop", "interrupted by estop", started, finished);
    }
    if (error instanceof DragStopped) {
      return writeAct(id, "uncertain", error.code, error.detail, started, finished);
    }
    if (error instanceof Refused) {
      return writeAct(id, "rejected", error.code, error.message, started, finished);
    }
    const message = String(error?.message ?? error);
    log("error", `act ${id} failed: ${message}`);
    // A failure after the first device step leaves the effect unknown.
    return writeAct(id, began.value ? "uncertain" : "rejected", "internal", message, started, finished);
  } finally {
    if (clearWatch) stopWatchingClear(clearWatch);
    // An act that did not run leaves no count of its own input behind.
    if (armed && !applied) await resetOwn();
    job.state = "done";
    acts.delete(id);
    activeActs -= 1;
    flushTrash();
  }
}

function enqueueAct(id, msg) {
  const job = { id, msg, state: "queued", received: nowNs() };
  acts.set(id, job);
  deviceChain = deviceChain
    .then(() => runAct(job))
    .catch((error) => log("error", `act ${id}: ${String(error?.message ?? error)}`));
}

function enqueueRelease(id, msg) {
  releaseChain = releaseChain
    .then(async () => {
      const keys = Array.isArray(msg.keys) ? msg.keys : [...held.keys];
      const buttons = Array.isArray(msg.buttons) ? msg.buttons : [...held.buttons];
      const released = [];
      for (const key of keys) {
        if (typeof key === "string" && held.keys.has(key)) {
          // Delete only after the browser accepted the key-up. A failed
          // release stays in the held set and is reported as an error.
          await page.keyboard.up(key);
          held.keys.delete(key);
          released.push(`key:${key}`);
        }
      }
      for (const button of buttons) {
        if (BUTTONS.includes(button) && held.buttons.has(button)) {
          await page.mouse.up({ button });
          held.buttons.delete(button);
          released.push(`button:${button}`);
        }
      }
      write({ id, type: "release", released });
    })
    .catch((error) => {
      const message = String(error?.message ?? error);
      log("error", `release ${id} failed: ${message}`);
      write({ id, type: "release", error: { code: "internal", message } });
    });
}

// Handled on arrival, never behind queued acts. Only acts that have not
// started can be withdrawn.
function cancel(id, msg) {
  const at = nowNs();
  const cancelled = [];
  for (const target of Array.isArray(msg.ids) ? msg.ids : []) {
    const job = acts.get(target);
    if (!job || job.state !== "queued" || !Number.isInteger(target)) continue;
    job.state = "done";
    acts.delete(target);
    cancelled.push(target);
    writeAct(target, "rejected", "cancelled", "cancelled before start", at, at);
  }
  write({ id, type: "cancel", cancelled });
}

// Latches until the adapter exits: no further act starts, everything held is
// released at once, and an act already under way is interrupted.
async function estop(reason) {
  if (!stopped) {
    stopped = true;
    stopReason = reason;
    stopController.abort();
    finishClear();
    const at = nowNs();
    for (const job of [...acts.values()]) {
      if (job.state !== "queued") continue;
      job.state = "done";
      acts.delete(job.id);
      writeAct(job.id, "rejected", "estop", `estop: ${reason}`, at, at);
    }
  }
  const released = await releaseAll();
  log("warn", `estop (${reason}): released ${released.join(", ") || "nothing"}`);
}

// --------------------------------------------------------------- lifecycle

let shutdownPromise = null;
function shutdown(code) {
  if (shutdownPromise) return shutdownPromise;
  closing = true;
  clearInterval(pollTimer);
  setTimeout(() => process.exit(code), 30_000).unref();
  shutdownPromise = (async () => {
    await releaseAll();
    try {
      await context?.close();
    } catch (error) {
      /* already gone */
    }
    // Ask the browser which processes it has while it still answers.
    const tree = (await browserProcesses()).map((entry) => entry.id).filter(Number.isInteger);
    // Chrome does not always answer Browser.close. Never wait on it for
    // long: if it does not finish, the browser process tree is killed and
    // the adapter leaves only once it is gone.
    await Promise.race([
      Promise.resolve(browser?.close()).catch(() => {}),
      new Promise((resolve) => setTimeout(resolve, BROWSER_CLOSE_MS)),
    ]);
    await killBrowser(tree);
    // Let stdout drain before leaving.
    await new Promise((resolve) => {
      if (process.stdout.write("")) resolve();
      else process.stdout.once("drain", resolve);
    });
    process.exit(code);
  })();
  return shutdownPromise;
}

// The browser's own view of its processes, for the case where it will not
// close by itself.
async function browserProcesses() {
  try {
    const session = await browser.newBrowserCDPSession();
    const reply = await Promise.race([
      session.send("SystemInfo.getProcessInfo"),
      new Promise((resolve) => setTimeout(() => resolve(null), 1000)),
    ]);
    await session.detach().catch(() => {});
    return reply?.processInfo ?? [];
  } catch (error) {
    return [];
  }
}

async function findBrowserPid() {
  browserPid = (await browserProcesses()).find((entry) => entry.type === "browser")?.id ?? null;
}

function pidAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === "EPERM";
  }
}

function killPids(pids) {
  return new Promise((resolve) => {
    if (pids.length === 0) return resolve();
    if (process.platform !== "win32") {
      for (const pid of pids) {
        try {
          process.kill(pid, "SIGKILL");
        } catch (error) {
          /* already gone */
        }
      }
      return resolve();
    }
    const args = ["/F"];
    for (const pid of pids) args.push("/PID", String(pid));
    const killer = spawn("taskkill", args, { stdio: "ignore", windowsHide: true });
    killer.once("exit", () => resolve());
    killer.once("error", () => {
      for (const pid of pids) {
        try {
          process.kill(pid);
        } catch (error) {
          /* already gone */
        }
      }
      resolve();
    });
  });
}

// Last resort: kill the browser and everything it started, so that nothing
// is left running once the adapter is gone.
async function killBrowser(tree) {
  const pid = browserPid;
  browserPid = null;
  if (!pid) return;
  if (pidAlive(pid)) {
    // The browser goes first, so that it cannot start new processes while
    // its children are being killed.
    await killPids([pid]);
    for (let i = 0; i < 20 && pidAlive(pid); i += 1) {
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
  await killPids(tree.filter((entry) => entry !== pid));
  await new Promise((resolve) => setTimeout(resolve, 200));
}

// The device can no longer be driven: say so, then leave.
function emergency(reason) {
  if (closing) return;
  write({ type: "estop", reason });
  shutdown(1);
}

function violation(reason) {
  if (closing) return;
  const detail = `source policy: ${reason}`;
  log("error", detail);
  write({ type: "estop", reason: detail });
  shutdown(1);
}

function requestVerdict(request) {
  const verdict = checkUrl(request.url());
  if (!verdict.ok) return verdict;
  let prior = request.redirectedFrom();
  while (prior) {
    const earlier = checkUrl(prior.url());
    if (!earlier.ok) return { ok: false, reason: `redirect chain started outside the allowlist (${earlier.reason})` };
    prior = prior.redirectedFrom();
  }
  return verdict;
}

async function handleRoute(route) {
  const request = route.request();
  let verdict;
  try {
    verdict = requestVerdict(request);
  } catch (error) {
    verdict = { ok: false, reason: String(error?.message ?? error) };
  }
  if (verdict.ok) {
    await route.continue().catch(() => {});
    return;
  }
  const reason = `blocked request outside the allowed sources: ${request.url()} (${verdict.reason})`;
  if (request.isNavigationRequest()) {
    violation(reason);
  } else {
    log("warn", `${reason} [request aborted]`);
  }
  await route.abort("blockedbyclient").catch(() => {});
}

function guardFrame(frame) {
  let url = "";
  try {
    url = frame.url();
  } catch (error) {
    return false;
  }
  const verdict = checkUrl(url);
  if (!verdict.ok) {
    violation(`${frame === page?.mainFrame() ? "main-frame navigation" : "subframe navigation"} outside the allowed sources: ${url} (${verdict.reason})`);
    return false;
  }
  return true;
}

function onSignal(kind, payload, url, layout) {
  if (closing) return;
  switch (kind) {
    case "document":
      // A new document (including a same-URL reload) is a new identity. The
      // next syncScene forces epoch++, even if the fields are unchanged.
      lastDomEpoch = 0;
      creditedDomEpoch = null;
      resetObjects();
      documentChanged();
      break;
    case "scene":
      // An isolated observation can go unusable and recover while a CDP
      // read is blocked. Retire the last confirmed mapping immediately so
      // the host can release held input. Only a fresh read can restore it.
      if (payload?.mapped === false) {
        mappingLoss += 1;
        if (pendingDocument) pendingDocument.inputs = null;
        if (scene.mapped) applyScene({ ...scene, ...scene.viewport, visible: false, mapped: false });
      }
      scheduleRefresh();
      break;
    case "mutation": {
      if (!payload || !Number.isInteger(payload.dom_epoch)) break;
      const batch = payload.dom_epoch;
      // Signals come only from the isolated binding. Ignore an older/equal
      // duplicate batch; a real newer batch increments unless its exact epoch
      // was already charged by the title scene.
      if (batch <= lastDomEpoch) break;
      lastDomEpoch = batch;
      if (creditedDomEpoch === batch) {
        creditedDomEpoch = null;
      } else {
        creditedDomEpoch = null;
        scene.revision += 1;
      }
      emitEvent({ kind: "mutation" });
      break;
    }
    case "user_input": {
      // Keep at most one provisional event. Preserve both on overlap, in
      // arrival order. Never let a pending clear follow a new document.
      if (clearing?.key) finishClear();
      if (payload.key === "Delete") {
        const stamp = payload.clearStamp;
        delete payload.clearStamp;
        if (Number.isFinite(stamp) && clearing && !clearing.closed && !pendingDocument &&
            clearing.context === isolatedContext && clearing.epoch === scene.epoch &&
            url === scene.url && layout === inputLayout && layout === observedLayout) {
          clearing.key = { stamp, payload, url, layout };
          break;
        }
      }
      reportInput(payload, url, layout);
      break;
    }
    default:
      break;
  }
}

function handle(msg) {
  if (!msg || typeof msg !== "object" || Array.isArray(msg)) {
    return log("warn", "request is not an object");
  }
  const { id, type } = msg;
  if (type === "estop") return void estop(typeof msg.reason === "string" ? msg.reason : "");
  if (!Number.isInteger(id)) return log("warn", `request without integer id: ${String(type)}`);
  switch (type) {
    case "hello":
      return guard(id, "hello", async () => {
        if (msg.protocol !== PROTOCOL) refuse("unsupported_protocol", `this adapter speaks ${PROTOCOL}`);
        write({ id, type: "hello", caps: caps(), clock_ns: nowNs() });
      });
    case "scene":
      return guard(id, "scene", async () => {
        await syncScene();
        write({ id, type: "scene", ...sceneFields() });
      });
    case "capture":
      return guard(id, "capture", async () => {
        write({ id, type: "capture", ...(await capture(msg)) });
      });
    case "candidates":
      return guard(id, "candidates", async () => {
        write({ id, type: "candidates", ...(await candidates(msg)) });
      });
    case "act":
      return enqueueAct(id, msg);
    case "release":
      return enqueueRelease(id, msg);
    case "eval":
      return guard(id, "eval", async () => {
        write({ id, type: "eval", ...(await evaluate(msg)) });
      });
    case "cancel":
      return cancel(id, msg);
    case "bye":
      write({ id, type: "bye" });
      return void shutdown(0);
    default:
      return write({
        id,
        type,
        error: { code: "unknown_type", message: `unknown request type ${String(type)}` },
      });
  }
}

let pollTimer = null;

async function main() {
  if (options["user-data-dir"]) {
    context = await chromium.launchPersistentContext(options["user-data-dir"], {
      channel,
      headless,
      viewport,
      deviceScaleFactor,
    });
    browser = context.browser();
    page = context.pages()[0] ?? (await context.newPage());
  } else {
    browser = await chromium.launch({ channel, headless });
    context = await browser.newContext({ viewport, deviceScaleFactor });
    page = await context.newPage();
  }
  // Install the source policy before navigating the controlled page so an
  // unapproved redirect or subframe is aborted before it can commit.
  if (typeof context.route === "function") await context.route("**/*", handleRoute);
  engine = await describeEngine(browser, channel);

  const cdp = await context.newCDPSession(page);
  await setupIsolatedWorld(cdp);

  if (typeof context.on === "function") context.on("page", (other) => {
    if (other === page || closing) return;
    let url = "unknown";
    try { url = other.url(); } catch (error) { /* closing */ }
    violation(`the page opened another window (${url}); only one controlled page is supported`);
    other.close().catch(() => {});
  });

  page.on("console", (message) => {
    emitEvent({ kind: "console", level: message.type(), text: message.text().slice(0, MAX_TEXT) });
  });
  page.on("pageerror", (error) => log("warn", `page error: ${error.message}`));
  page.on("dialog", (dialog) => {
    emitEvent({
      kind: "dialog",
      dialog: dialog.type(),
      message: dialog.message().slice(0, MAX_TEXT),
      default_value: dialog.defaultValue(),
    });
    // Never confirm anything on the page's behalf.
    dialog.dismiss().catch(() => {});
  });
  page.on("framenavigated", (frame) => {
    if (closing || !guardFrame(frame)) return;
    if (frame !== page.mainFrame()) return;
    // Report the navigation only after the forced scene refresh has assigned
    // the new document epoch/revision. This covers same-URL reloads and
    // same-document history navigations alike.
    pendingNavigation = frame.url();
    // Do not reset object handles here: framenavigated also fires for
    // same-document history/#hash navigations where existing candidates stay
    // valid. A real new document resets them in its "document" init signal.
    documentChanged();
  });
  page.on("request", (request) => {
    if (closing) return;
    let verdict;
    try {
      verdict = requestVerdict(request);
    } catch (error) {
      verdict = { ok: false, reason: String(error?.message ?? error) };
    }
    if (!verdict.ok) violation(`blocked request outside the allowed sources: ${request.url()} (${verdict.reason})`);
  });
  page.on("websocket", (ws) => {
    if (!closing) violation(`WebSocket connections are not allowed: ${ws.url()}`);
  });
  page.on("download", (download) => {
    log("warn", `download blocked: ${download.suggestedFilename()}`);
    download.cancel().catch(() => {});
  });
  page.on("crash", () => emergency("the page crashed"));
  page.on("close", () => emergency("the page was closed"));
  browser?.on("disconnected", () => emergency("the browser disconnected"));

  await findBrowserPid();
  await page.goto(options.url, { waitUntil: "load" });
  const finalVerdict = checkUrl(page.url());
  if (!finalVerdict.ok) {
    violation(`the page ended at a source outside the allowlist: ${page.url()} (${finalVerdict.reason})`);
    return;
  }
  await syncScene();
  // Safety net for anything the in-page signals do not report.
  pollTimer = setInterval(scheduleRefresh, 1000);
  pollTimer.unref();

  const lines = createInterface({ input: process.stdin });
  lines.on("line", (line) => {
    const text = line.trim();
    if (!text) return;
    let msg;
    try {
      msg = JSON.parse(text);
    } catch (error) {
      return log("warn", `malformed request: ${text.slice(0, 80)}`);
    }
    handle(msg);
  });
  lines.on("close", () => shutdown(0));
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    process.on(signal, () => shutdown(0));
  }
  process.on("uncaughtException", (error) => {
    log("error", `uncaught: ${error?.stack ?? error}`);
    emergency(`adapter failure: ${error?.message ?? error}`);
  });
  process.on("unhandledRejection", (reason) => {
    log("error", `unhandled rejection: ${reason?.stack ?? reason}`);
  });
}

main().catch((error) => {
  process.stderr.write(`adapter: ${error?.stack ?? error}\n`);
  // The host must learn why the device never came up, even if a shutdown is
  // already under way.
  write({ type: "estop", reason: `startup failed: ${error?.message ?? error}` });
  shutdown(1);
});
