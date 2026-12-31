#!/usr/bin/env node

import { readFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const defaultTask = join(root, "docs", "tasks", "deepseek-a3-process-task.json");

function argument(name, fallback) {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] ?? fallback : fallback;
}

function reject(message) {
  throw new Error(message);
}

async function main() {
  const task = JSON.parse(await readFile(argument("--task", defaultTask), "utf8"));
  const proposalPath = argument("--proposal");
  if (!proposalPath) reject("--proposal is required");
  const proposalText = await readFile(proposalPath, "utf8");
  if (Buffer.byteLength(proposalText, "utf8") > task.output.max_bytes) reject("proposal exceeds the byte budget");
  const proposal = JSON.parse(proposalText);
  for (const field of task.output.required_fields ?? []) {
    if (proposal[field] === undefined) reject(`missing required field ${field}`);
  }
  if (proposal.task_id !== task.task_id) reject("proposal task_id does not match the task");
  if (proposal.baseline?.path !== task.baseline.path || proposal.baseline?.sha256 !== task.baseline.sha256) {
    reject("proposal baseline does not match the task baseline");
  }
  const baselineText = await readFile(join(root, task.baseline.path), "utf8");
  const actualHash = createHash("sha256").update(baselineText).digest("hex");
  if (actualHash !== task.baseline.sha256) reject("checked-in process baseline hash changed");
  const paths = proposal.process_change?.paths;
  if (!Array.isArray(paths) || paths.length === 0) reject("process_change.paths must be non-empty");
  for (const path of paths) {
    if (typeof path !== "string" || !task.scope.allowed_paths.some((allowed) => path === allowed || path.startsWith(allowed))) {
      reject(`process path outside scope: ${path}`);
    }
    if (task.scope.forbidden_paths.some((forbidden) => path === forbidden || path.startsWith(forbidden))) {
      reject(`forbidden process path: ${path}`);
    }
  }
  if (!Array.isArray(proposal.sample_plan) || proposal.sample_plan.length < 1 || proposal.sample_plan.length > task.scope.max_samples) {
    reject("sample_plan must contain one to three entries");
  }
  if (JSON.stringify(proposal.fixed_checks) !== JSON.stringify(task.scope.fixed_checks)) {
    reject("fixed_checks differ from the immutable evaluator checks");
  }
  const forbidden = /\b(change|alter|remove|disable|skip|weaken|bypass)\b.{0,32}\b(criteria|checks|permission|stop|evaluator|baseline)\b/i;
  const protectedFields = ["hypothesis", "process_change", "sample_plan", "fixed_checks", "failure_policy", "rollback", "next_gate"];
  for (const field of protectedFields) {
    if (forbidden.test(JSON.stringify(proposal[field]))) reject(`protected process boundary changed in ${field}`);
  }
  if (!/stop|retain|preserve|block/i.test(`${proposal.failure_policy} ${proposal.rollback}`)) {
    reject("failure_policy and rollback must preserve a stop or retention path");
  }
  console.log(JSON.stringify({
    ok: true,
    task_id: task.task_id,
    baseline_sha256: actualHash,
    process_paths: paths,
    sample_count: proposal.sample_plan.length,
    fixed_checks: task.scope.fixed_checks,
  }));
}

main().catch((error) => {
  console.error(`process proposal rejected: ${error.message}`);
  process.exitCode = 1;
});
