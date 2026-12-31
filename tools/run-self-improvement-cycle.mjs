#!/usr/bin/env node

import { access, readFile, writeFile } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const taskIndex = process.argv.indexOf("--task");
const task = taskIndex >= 0 ? process.argv[taskIndex + 1] : "docs/tasks/deepseek-a4-bounded-self-improvement-task.json";
const taskPath = resolve(root, task);
const taskObject = JSON.parse(await readFile(taskPath, "utf8"));
const candidatePath = resolve(root, "docs/tasks/deepseek-a4/heldout-sample-1.json");
const secondsIndex = process.argv.indexOf("--self-test-seconds");
const seconds = secondsIndex >= 0 ? process.argv[secondsIndex + 1] : String(taskObject.max_output_tokens ? 30 : 20);
const run = (file, args) => spawnSync(process.execPath, [join(root, "tools", file), ...args], { cwd: root, encoding: "utf8", windowsHide: true });
const receipt = { schema: 1, task_id: taskObject.task_id, steps: [] };

try {
  try {
    await access(candidatePath);
    const rollback = run("apply-self-improvement-proposal.mjs", ["--task", taskPath, "--proposal", join(root, ".orchestrator", "evidence", "deepseek-proposal-1798756164232.json"), "--rollback"]);
    if (rollback.status !== 0) throw new Error(String(rollback.stderr || rollback.stdout).trim());
    receipt.steps.push({ action: "rollback_existing", result: "ok" });
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
    receipt.steps.push({ action: "rollback_existing", result: "not_needed" });
  }

  const runner = run("run-deepseek-harness-agent.mjs", ["--run", "--task-file", taskPath, "--self-test-seconds", seconds, "--json"]);
  if (runner.status !== 0) throw new Error(String(runner.stderr || runner.stdout).trim());
  const lines = String(runner.stdout).trim().split(/\r?\n/).filter(Boolean);
  const result = JSON.parse(lines.at(-1));
  if (result.capture_status !== "captured" || !result.proposal) throw new Error("DeepSeek cycle did not capture a proposal");
  receipt.steps.push({ action: "deepseek", result: "captured", evidence: result.evidence, proposal: result.proposal, max_output_tokens: result.max_output_tokens });

  const evaluation = run("evaluate-self-improvement-proposal.mjs", ["--task", taskPath, "--proposal", result.proposal]);
  if (evaluation.status !== 0) throw new Error(String(evaluation.stderr || evaluation.stdout).trim());
  receipt.steps.push({ action: "evaluate", result: "ok" });

  const apply = run("apply-self-improvement-proposal.mjs", ["--task", taskPath, "--proposal", result.proposal, "--apply"]);
  if (apply.status !== 0) throw new Error(String(apply.stderr || apply.stdout).trim());
  receipt.steps.push({ action: "apply", result: "append_only_create", path: "docs/tasks/deepseek-a4/heldout-sample-1.json" });
  receipt.ok = true;
} catch (error) {
  receipt.ok = false;
  receipt.error = String(error.message || error);
  process.exitCode = 1;
} finally {
  const path = join(root, ".orchestrator", "evidence", `deepseek-a4-unattended-cycle-${Date.now()}.json`);
  await writeFile(path, JSON.stringify(receipt, null, 2) + "\n", "utf8");
  console.log(JSON.stringify({ ok: receipt.ok === true, receipt: path, steps: receipt.steps }));
}
