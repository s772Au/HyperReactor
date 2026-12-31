#!/usr/bin/env node

import { createHash } from "node:crypto";
import { readdir, readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const taskPath = process.argv.includes("--task")
  ? resolve(process.argv[process.argv.indexOf("--task") + 1])
  : join(root, "docs", "tasks", "deepseek-a4-hardening-task.json");
const task = JSON.parse(await readFile(taskPath, "utf8"));
const evidenceDir = join(root, ".orchestrator", "evidence");
const forbiddenAbsolute = /(?:D:\\|C:\\Users\\|file:\/\/\/D:\/)/i;
const fail = (message) => { throw new Error(message); };
const normalized = (value) => String(value ?? "").replaceAll("\\", "/");
const requested = process.argv.includes("--receipts")
  ? process.argv[process.argv.indexOf("--receipts") + 1].split(",").filter(Boolean)
  : (await readdir(evidenceDir)).filter((name) => /^deepseek-a4-(?:hardening|unattended)-cycle-.*\.json$/.test(name));
if (requested.length === 0) fail("no A4 cycle receipts found");

const candidatePaths = task.scope?.candidate_paths ?? [];
if (candidatePaths.length !== task.hardening_gate?.candidate_count) fail("candidate count does not match the hardening gate");
const candidateDigests = [];
for (const candidate of candidatePaths) {
  const path = join(root, candidate);
  let text;
  try { text = await readFile(path, "utf8"); }
  catch (error) { if (error.code === "ENOENT") fail(`missing candidate file: ${candidate}`); throw error; }
  const content = JSON.parse(text);
  const expectedId = task.scope.candidate_task_ids?.[candidate]
    ?? `deepseek-harness-a4-${candidate.split("/").at(-1).replace(/\.json$/, "")}`;
  if (content.schema !== 1 || content.task_id !== expectedId || content.agent_id !== task.agent_id) fail(`candidate manifest identity mismatch: ${candidate}`);
  if (content.level !== "A4" || content.status !== "candidate") fail(`candidate manifest status mismatch: ${candidate}`);
  if (JSON.stringify(content.baseline) !== JSON.stringify(task.baseline)) fail(`candidate baseline mismatch: ${candidate}`);
  if (!Array.isArray(content.evidence) || content.evidence.length !== 0) fail(`candidate claims evidence: ${candidate}`);
  candidateDigests.push({ path: candidate, sha256: createHash("sha256").update(text).digest("hex") });
}
if (new Set(candidateDigests.map((item) => item.sha256)).size !== candidateDigests.length) fail("candidate content digests are not distinct");

const receipts = [];
for (const entry of requested) {
  const path = entry.includes("\\") || entry.includes("/") ? resolve(root, entry) : join(evidenceDir, entry);
  const text = await readFile(path, "utf8");
  if (forbiddenAbsolute.test(text)) fail(`absolute path leaked in receipt ${entry}`);
  const receipt = JSON.parse(text);
  if (receipt.task_id !== task.task_id) continue;
  receipts.push({ path: normalized(entry), receipt });
}
if (receipts.length === 0) fail("no receipts belong to the hardening task");
const successful = receipts.filter(({ receipt }) => receipt.ok === true);
const counts = Object.fromEntries(candidatePaths.map((path) => [path, 0]));
let totalCycles = 0;
let rollbackReapply = true;
for (const { path, receipt } of successful) {
  if (!Array.isArray(receipt.cycles)) fail(`receipt has no cycles array: ${path}`);
  for (const cycle of receipt.cycles) {
    if (!candidatePaths.includes(normalized(cycle.candidate_path))) fail(`cycle candidate is outside the hardening task: ${path}`);
    if (!cycle.deepseek || cycle.deepseek.result !== "captured") fail(`cycle lacks DeepSeek capture: ${path}`);
    if (!cycle.evaluate || cycle.evaluate.result !== "ok") fail(`cycle lacks independent evaluation: ${path}`);
    if (!cycle.apply || cycle.apply.result !== "append_only_create") fail(`cycle lacks append-only application: ${path}`);
    if (Number(cycle.index) > 1 && cycle.rollback?.result !== "ok") rollbackReapply = false;
    counts[normalized(cycle.candidate_path)] += 1;
    totalCycles += 1;
  }
}
for (const [candidate, count] of Object.entries(counts)) {
  if (count < task.hardening_gate.min_cycles_per_candidate) fail(`${candidate} has ${count} cycles, needs ${task.hardening_gate.min_cycles_per_candidate}`);
}
if (totalCycles < task.hardening_gate.min_cycles_total) fail(`hardening has ${totalCycles} cycles, needs ${task.hardening_gate.min_cycles_total}`);
if (task.hardening_gate.require_rollback_reapply && !rollbackReapply) fail("rollback and reapply evidence is incomplete");
if (task.hardening_gate.require_failure_receipt && !receipts.some(({ receipt }) => receipt.ok === false)) fail("no retained failed cycle receipt found");
console.log(JSON.stringify({
  ok: true,
  task_id: task.task_id,
  candidates: candidateDigests,
  cycles: totalCycles,
  cycles_per_candidate: counts,
  successful_receipts: successful.length,
  failure_receipts: receipts.filter(({ receipt }) => receipt.ok === false).length,
  rollback_reapply: rollbackReapply,
}));

