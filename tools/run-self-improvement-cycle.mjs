#!/usr/bin/env node

import { access, readdir, readFile, writeFile } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import { join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const evidenceDir = join(root, ".orchestrator", "evidence");
const argument = (name, fallback = null) => {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] ?? fallback : fallback;
};
const task = argument("--task", "docs/tasks/deepseek-a4-bounded-self-improvement-task.json");
const taskPath = resolve(root, task);
const taskObject = JSON.parse(await readFile(taskPath, "utf8"));
const candidatePath = argument("--candidate-path", taskObject.scope?.candidate_paths?.[0] ?? "docs/tasks/deepseek-a4/heldout-sample-1.json");
const candidateRelative = candidatePath.replaceAll("\\", "/").replace(/^\.\//, "");
const candidateAbsolute = resolve(root, candidateRelative);
const cycles = Number(argument("--cycles", "1"));
const seconds = argument("--self-test-seconds", String(taskObject.max_output_tokens ? 30 : 20));
const host = argument("--host", null);
const resource = argument("--resource", null);
const queueRoot = argument("--queue-root", null);
const providerConfig = argument("--provider-config", null);
if (!/^\d+$/.test(String(cycles)) || cycles < 1 || cycles > 50) throw new Error("--cycles must be an integer from 1 to 50");
if (!/^\d+$/.test(String(seconds)) || seconds < 1) throw new Error("--self-test-seconds must be a positive integer");

const run = (file, args) => spawnSync(process.execPath, [join(root, "tools", file), ...args], {
  cwd: root, encoding: "utf8", windowsHide: true,
});
const outputError = (result) => String(result.stderr || result.stdout || "command failed").trim();
const parseLastJson = (text) => {
  const lines = String(text ?? "").trim().split(/\r?\n/).filter(Boolean);
  return lines.length ? JSON.parse(lines.at(-1)) : null;
};
async function existingCandidate() {
  try { await access(candidateAbsolute); return true; } catch (error) { if (error.code === "ENOENT") return false; throw error; }
}
async function findProposalsForCandidate() {
  const names = (await readdir(evidenceDir)).filter((name) => /^deepseek-proposal-.*\.json$/.test(name));
  const candidates = [];
  for (const name of names) {
    try {
      const proposal = JSON.parse(await readFile(join(evidenceDir, name), "utf8"));
      if (proposal?.candidate_file?.path?.replaceAll("\\", "/") === candidateRelative) {
        candidates.push({ name, proposal, path: join(evidenceDir, name) });
      }
    } catch { /* retain the file, skip malformed historical evidence */ }
  }
  return candidates.reverse().map((item) => item.path);
}
async function rollbackCandidate(receipt) {
  if (!await existingCandidate()) {
    receipt.rollback = { result: "not_needed" };
    return;
  }
  const proposals = await findProposalsForCandidate();
  if (proposals.length === 0) throw new Error(`candidate exists but no retained proposal can roll it back: ${candidateRelative}`);
  let lastError = null;
  for (const proposal of proposals) {
    const rollback = run("apply-self-improvement-proposal.mjs", ["--task", taskPath, "--proposal", proposal, "--rollback"]);
    if (rollback.status === 0) {
      receipt.rollback = { result: "ok", proposal: relative(root, proposal).replaceAll("\\", "/") };
      return;
    }
    lastError = outputError(rollback);
  }
  throw new Error(lastError ?? `no retained proposal can roll back ${candidateRelative}`);
}

const receipt = {
  schema: 1,
  task_id: taskObject.task_id,
  candidate_path: candidateRelative,
  requested_cycles: cycles,
  cycles: [],
  retained_failure_evidence: [],
  ok: false,
};
try {
  for (let index = 1; index <= cycles; index += 1) {
    const cycle = { index, candidate_path: candidateRelative, rollback: null };
    await rollbackCandidate(cycle);
    const runnerArgs = [
      "--run", "--task-file", taskPath, "--candidate-path", candidateRelative,
      "--self-test-seconds", String(seconds), "--json",
    ];
    if (host) runnerArgs.push("--host", resolve(host));
    if (resource) runnerArgs.push("--resource", resource);
    if (queueRoot) runnerArgs.push("--queue-root", resolve(queueRoot));
    if (providerConfig) runnerArgs.push("--provider-config", resolve(providerConfig));
    const runner = run("run-deepseek-harness-agent.mjs", runnerArgs);
    if (runner.status !== 0) throw new Error(outputError(runner));
    const result = parseLastJson(runner.stdout);
    if (!result || result.capture_status !== "captured" || !result.proposal) {
      throw new Error("DeepSeek cycle did not capture a proposal");
    }
    cycle.deepseek = {
      result: "captured",
      evidence: result.evidence,
      proposal: result.proposal,
      max_output_tokens: result.max_output_tokens ?? null,
    };
    const evaluation = run("evaluate-self-improvement-proposal.mjs", [
      "--task", taskPath, "--proposal", resolve(root, result.proposal),
    ]);
    if (evaluation.status !== 0) throw new Error(outputError(evaluation));
    cycle.evaluate = { result: "ok" };
    const apply = run("apply-self-improvement-proposal.mjs", [
      "--task", taskPath, "--proposal", resolve(root, result.proposal), "--apply",
    ]);
    if (apply.status !== 0) throw new Error(outputError(apply));
    cycle.apply = { result: "append_only_create", path: candidateRelative };
    cycle.ok = true;
    receipt.cycles.push(cycle);
  }
  receipt.ok = true;
} catch (error) {
  receipt.error = String(error.message || error);
  receipt.failed_after_cycles = receipt.cycles.length;
  receipt.retained_failure_evidence.push("preserved in .orchestrator/evidence");
  process.exitCode = 1;
} finally {
  const prefix = taskObject.task_id === "deepseek-harness-a4-hardening" ? "deepseek-a4-hardening-cycle" : "deepseek-a4-unattended-cycle";
  const path = join(evidenceDir, `${prefix}-${Date.now()}.json`);
  await writeFile(path, JSON.stringify(receipt, null, 2) + "\n", "utf8");
  console.log(JSON.stringify({ ok: receipt.ok === true, receipt: relative(root, path).replaceAll("\\", "/"), cycles: receipt.cycles }));
}

