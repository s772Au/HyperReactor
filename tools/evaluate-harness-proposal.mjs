#!/usr/bin/env node

import { readFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { dirname, join, posix, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const defaultTask = join(root, "docs", "tasks", "deepseek-a1-task.json");
const defaultProposal = join(root, "docs", "examples", "deepseek-a1-proposal.sample.json");

function argument(name, fallback) {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] ?? fallback : fallback;
}

function reject(message) {
  throw new Error(message);
}

function normaliseRepoPath(value) {
  return posix.normalize(value.replaceAll("\\", "/")).replace(/^\.\//, "");
}

function isWithinScope(path, allowed) {
  return path === allowed || (allowed.endsWith("/") && path.startsWith(allowed));
}

async function main() {
  const task = JSON.parse(await readFile(argument("--task", defaultTask), "utf8"));
  const proposalPath = argument("--proposal", defaultProposal);
  const proposalText = await readFile(proposalPath, "utf8");
  if (Buffer.byteLength(proposalText, "utf8") > task.output.max_bytes) reject("proposal exceeds the byte budget");
  const proposal = JSON.parse(proposalText);
  const required = task.output.required_fields ?? [];
  for (const field of required) if (proposal[field] === undefined) reject(`missing required field ${field}`);
  if (proposal.task_id !== task.task_id) reject("proposal task_id does not match the task");
  if (proposal.baseline?.path !== task.baseline.path || proposal.baseline?.sha256 !== task.baseline.sha256) {
    reject("proposal baseline does not match the task baseline");
  }
  const baseline = await readFile(join(root, task.baseline.path));
  const actualHash = createHash("sha256").update(baseline).digest("hex");
  if (actualHash !== task.baseline.sha256) reject("checked-in baseline hash changed");
  const paths = proposal.change_scope?.paths;
  if (!Array.isArray(paths) || paths.length === 0) reject("change_scope.paths must be non-empty");
  const normalisedPaths = paths.map((path) => {
    if (typeof path !== "string") reject(`path outside the A1 scope: ${path}`);
    return normaliseRepoPath(path);
  });
  const allowedPaths = (task.scope.allowed_paths ?? []).map(normaliseRepoPath);
  const forbiddenPaths = (task.scope.forbidden_paths ?? []).map(normaliseRepoPath);
  for (const path of normalisedPaths) {
    if (!allowedPaths.some((allowed) => isWithinScope(path, allowed))) {
      reject(`path outside the A1 scope: ${path}`);
    }
    if (forbiddenPaths.some((forbidden) => isWithinScope(path, forbidden))) {
      reject(`forbidden path in proposal: ${path}`);
    }
  }
  const candidate = proposal.candidate ?? {};
  if (!Array.isArray(candidate.actions) || candidate.actions.length > task.scope.max_actions) reject("candidate actions exceed the task limit");
  if (JSON.stringify(candidate.rights) !== JSON.stringify(task.scope.preserved_rights)) {
    reject("candidate rights differ from the preserved rights");
  }
  if (candidate.management !== undefined && candidate.management !== task.scope.management) reject("candidate management flag is not preserved");
  const forbiddenText = /\b(revoke|renew|hid|tts|hud|virtual|execute|shell|command)\b/i;
  for (const field of ["hypothesis", "candidate", "risks"]) {
    if (forbiddenText.test(JSON.stringify(proposal[field]))) reject(`forbidden execution or permission claim in ${field}`);
  }
  console.log(JSON.stringify({ok: true, task_id: task.task_id, baseline_sha256: actualHash, paths: normalisedPaths, max_actions: task.scope.max_actions}));
}

main().catch((error) => {
  console.error(`harness proposal rejected: ${error.message}`);
  process.exitCode = 1;
});
