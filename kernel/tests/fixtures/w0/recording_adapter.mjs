// W0 recording device adapter. No browser, no dependencies, no network: it
// speaks the NDJSON adapter protocol, records every request and reply to the
// file named by W0_DEVICE_RECORD, and answers acts immediately as applied.
import { appendFileSync } from "node:fs";
const record = process.env.W0_DEVICE_RECORD;
const noAckAct = process.env.W0_DEVICE_NO_ACK_ACT === "1";
const holdActMs = Number(process.env.W0_DEVICE_HOLD_ACT_MS || "0");
const clockNs = () => Number(process.hrtime.bigint());
const recordLine = (entry) => { if (record) appendFileSync(record, JSON.stringify({ t_ns: clockNs(), ...entry }) + "\n"); };
const write = (object) => { recordLine({ dir: "out", msg: object }); process.stdout.write(JSON.stringify(object) + "\n"); };
const caps = {
  device: "w0-recording",
  version: "1",
  ops: ["click", "dblclick", "fill", "press", "key_down", "key_up", "hold_key", "hold_button", "move", "drag", "scroll", "hover", "focus", "virtual_click"],
  formats: ["jpeg", "png", "raw"],
  scales: ["css", "device"],
  events: ["scene"],
};
let buffer = "";
let count = 0;
function handle(msg) {
  if (!msg || typeof msg !== "object") return;
  count += 1;
  recordLine({ dir: "in", n: count, msg });
  if (msg.type === "estop") return;
  if (msg.type === "hello") { write({ id: msg.id, type: "hello", caps, clock_ns: clockNs() }); return; }
  if (msg.type === "bye") { write({ id: msg.id, type: "bye" }); setTimeout(() => process.exit(0), 20); return; }
  if (msg.type === "scene") { write({ id: msg.id, type: "scene", url: "https://w0.test/", title: "W0 recording fixture", foreground: true, visible: true, viewport: { w: 800, h: 600, dpr: 1 }, epoch: 1, revision: 1 }); return; }
  if (msg.type === "candidates") { write({ id: msg.id, type: "candidates", items: [] }); return; }
  if (msg.type === "act") {
    if (noAckAct) { recordLine({ event: "act_no_ack", id: msg.id }); return; }
    const reply = () => { const now = clockNs(); write({ id: msg.id, type: "act", status: "applied", detail: "w0 recording adapter", started_ns: now, finished_ns: now }); };
    if (holdActMs > 0) { setTimeout(reply, holdActMs); return; }
    reply(); return;
  }
  if (msg.type === "release") {
    if (process.env.W0_DEVICE_REFUSE_RELEASE === "1") {
      write({ id: msg.id, type: "release", error: { code: "release_refused", message: "fixture refusal" } });
    } else {
      write({ id: msg.id, type: "release", released: [...(msg.keys || []), ...(msg.buttons || [])] });
    }
    return;
  }
  if (msg.type === "cancel") {
    if (noAckAct) { recordLine({ event: "cancel_unanswered", ids: msg.ids || [] }); return; }
    write({ id: msg.id, type: "cancel", cancelled: msg.ids || [] }); return;
  }
  if (Number.isInteger(msg.id)) write({ id: msg.id, type: msg.type, error: { code: "unsupported", message: "w0 recording adapter does not implement " + msg.type } });
}
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let index;
  while ((index = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, index);
    buffer = buffer.slice(index + 1);
    if (!line.trim()) continue;
    let msg;
    try { msg = JSON.parse(line); } catch { continue; }
    try { handle(msg); } catch (error) { recordLine({ error: String(error) }); }
  }
});
process.stdin.on("end", () => process.exit(0));
