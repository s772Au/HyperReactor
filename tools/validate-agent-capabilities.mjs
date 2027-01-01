#!/usr/bin/env node

import { readFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const ledgerPath = join(root, "docs", "agent-capabilities.json");
const ledger = JSON.parse(await readFile(ledgerPath, "utf8"));

function fail(message) {
  console.error(`agent capability ledger: ${message}`);
  process.exitCode = 1;
}

if (ledger.schema !== 1) fail("unsupported schema");
if (ledger.agent?.resource_coordinator?.kind !== "hyperreactor-resource-queue"
  || ledger.agent.resource_coordinator.mode !== "read_only_observation"
  || ledger.agent.resource_coordinator.auto_renew !== false
  || ledger.agent.resource_coordinator.paid_actions !== false) {
  fail("resource coordinator must be read-only with auto-renew and paid actions disabled");
}
const levels = ledger.levels ?? [];
const ids = new Set(levels.map((level) => level.id));
if (levels.length !== 5 || !["A0", "A1", "A2", "A3", "A4"].every((id) => ids.has(id))) {
  fail("levels must contain A0 through A4 exactly once");
}
if (!ids.has(ledger.current_level)) fail(`current_level ${ledger.current_level} is unknown`);

const rank = (id) => Number(id?.slice(1));
const verified = new Set(
  levels.filter((level) => ["verified", "mvp"].includes(level.status)).map((level) => level.id),
);
if (!verified.has(ledger.current_level)) fail("current_level must be verified or MVP");
if (ledger.current_level === "A4" && ledger.maturity !== "mvp") fail("A4 current level must declare maturity=mvp until the hardening gate is complete");
for (const level of levels) {
  if (!level.id || !["verified", "planned", "mvp"].includes(level.status)) {
    fail(`invalid level record ${JSON.stringify(level)}`);
  }
}
for (const record of ledger.records ?? []) {
  if (!record.id || !ids.has(record.level) || !record.status || !Array.isArray(record.evidence)) {
    fail(`incomplete record ${JSON.stringify(record)}`);
  }
  if (record.status === "verified" && rank(record.level) > rank(ledger.current_level)) {
    fail(`record ${record.id} verifies a level above current_level`);
  }
  if (record.status === "blocked" && !record.blocked_by) {
    fail(`blocked record ${record.id} needs blocked_by`);
  }
}

const configPath = join(root, "docs", "examples", "deepseek-harness-agent.json");
const config = JSON.parse(await readFile(configPath, "utf8"));
const bridgePath = join(root, "tools", "run-deepseek-harness-agent.mjs");
await readFile(bridgePath, "utf8");
const a1TaskPath = join(root, "docs", "tasks", "deepseek-a1-task.json");
const a1Task = JSON.parse(await readFile(a1TaskPath, "utf8"));
if (rank(ledger.current_level) >= 1 && a1Task.status !== "verified") {
  fail("A1 is current but its task manifest is not verified");
}
for (const evidence of a1Task.evidence ?? []) {
  try { await readFile(join(root, evidence), "utf8"); }
  catch { fail(`missing A1 evidence ${evidence}`); }
}
const a2TaskPath = join(root, "docs", "tasks", "deepseek-a2-task.json");
const a2Task = JSON.parse(await readFile(a2TaskPath, "utf8"));
if (rank(ledger.current_level) >= 2 && a2Task.status !== "verified") {
  fail("A2 is current but its task manifest is not verified");
}
for (const evidence of a2Task.evidence ?? []) {
  try { await readFile(join(root, evidence), "utf8"); }
  catch { fail(`missing A2 evidence ${evidence}`); }
}
if (rank(ledger.current_level) >= 2) {
  try { await readFile(join(root, "tools", "compare-harness-proposals.mjs"), "utf8"); }
  catch { fail("A2 requires the independent proposal comparator"); }
}
const a3TaskPath = join(root, "docs", "tasks", "deepseek-a3-process-task.json");
const a3Task = JSON.parse(await readFile(a3TaskPath, "utf8"));
if (["blocked", "candidate"].includes(a3Task.status)) {
  if (a3Task.status === "blocked" && !a3Task.blocked_by) fail("blocked A3 task needs blocked_by");
  if (a3Task.status === "candidate" && !a3Task.hold_reason) {
    fail("candidate A3 task needs hold_reason");
  }
  if (!Array.isArray(a3Task.evidence) || a3Task.evidence.length === 0) {
    fail(`${a3Task.status} A3 task needs evidence`);
  }
  for (const evidence of a3Task.evidence ?? []) {
    try { await readFile(join(root, evidence), "utf8"); }
    catch { fail(`missing A3 evidence ${evidence}`); }
  }
}
if (config.model?.provider !== "deepseek-official" || config.model?.key_env !== "HRT_DEEPSEEK_API_KEY") {
  fail("example config must use the named DeepSeek provider and key indirection");
}
const trigger = config.triggers?.[0];
const forbidden = new Set(["run", "revoke", "renew", "hid", "tts", "hud", "virtual"]);
if (!trigger || (trigger.management !== undefined && trigger.management !== false)) {
  fail("example config must keep management disabled");
}
for (const right of trigger?.rights ?? []) if (forbidden.has(right)) fail(`unsafe right ${right}`);
if (trigger?.output?.free_text !== true) fail("design assistant must retain a textual proposal output");

if (!process.exitCode) {
  console.log(`agent capability ledger OK: ${ledger.agent.id} current=${ledger.current_level}`);
}

