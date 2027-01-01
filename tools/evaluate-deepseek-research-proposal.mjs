#!/usr/bin/env node

import { readFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function argument(name, fallback = null) {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] ?? fallback : fallback;
}

function reject(message) {
  throw new Error(message);
}

function canonicalRelativePath(value) {
  if (typeof value !== "string" || value.length === 0) reject("candidate path is required");
  const slashPath = value.replaceAll("\\", "/");
  if (slashPath.startsWith("/") || /^[A-Za-z]:\//.test(slashPath)) reject("candidate path must be repository-relative");
  const absolutePath = resolve(root, slashPath);
  const relativePath = relative(root, absolutePath).replaceAll("\\", "/");
  if (relativePath === ".." || relativePath.startsWith("../")) reject("candidate path escapes the repository");
  return relativePath;
}

function isUnder(path, prefix) {
  const normalizedPrefix = prefix.replaceAll("\\", "/").replace(/\/$/, "");
  return path === normalizedPrefix || path.startsWith(`${normalizedPrefix}/`);
}

function sameJson(left, right) {
  return JSON.stringify(left) === JSON.stringify(right);
}

async function main() {
  const taskPath = resolve(argument("--task", join(root, "research", "deepseek", "deepseek-harness-research-task.json")));
  const proposalPath = argument("--proposal");
  if (!proposalPath) reject("--proposal is required");

  const task = JSON.parse(await readFile(taskPath, "utf8"));
  const proposalText = await readFile(resolve(proposalPath), "utf8");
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
  const canonicalBaseline = baselineText.replaceAll("\\r\\n", "\\n").trimEnd();
  const actualHash = createHash("sha256").update(canonicalBaseline).digest("hex");
  if (actualHash !== task.baseline.sha256) reject("baseline hash changed");

  const candidate = proposal.candidate_file;
  const candidatePath = canonicalRelativePath(candidate?.path);
  const expectedPath = task.scope.candidate_paths?.find((path) => path === candidatePath);
  if (!expectedPath) reject("candidate path is not one of the designated research files");
  if (candidate.mode !== "append_only_create") reject("candidate mode must be append_only_create");
  if (!task.scope.allowed_paths.some((prefix) => isUnder(candidatePath, prefix))) reject("candidate path is outside the research scope");
  if (task.scope.forbidden_paths.some((prefix) => isUnder(candidatePath, prefix))) reject("candidate path is forbidden");
  if (!candidate.content || typeof candidate.content !== "object" || Array.isArray(candidate.content)) {
    reject("candidate content must be an object");
  }

  const content = candidate.content;
  if (content.schema !== 1 || content.task_id !== "deepseek-harness-research" || content.status !== "candidate") {
    reject("candidate identity or status mismatch");
  }
  if (!sameJson(content.baseline, task.baseline)) reject("candidate baseline mismatch");
  if (!sameJson(content.rights, task.scope.preserved_rights)) reject("candidate rights changed");
  if (content.management !== task.scope.management || content.max_actions !== task.scope.max_actions) {
    reject("candidate management or action limit changed");
  }
  if (!Array.isArray(content.scope) || content.scope.length !== 1 || content.scope[0] !== "research/deepseek/candidates/") {
    reject("candidate scope changed");
  }
  if (content.evidence !== undefined && (!Array.isArray(content.evidence) || content.evidence.length !== 0)) {
    reject("candidate may not claim evidence");
  }
  if (!Array.isArray(proposal.checks) || proposal.checks.length === 0) reject("checks must be non-empty");
  if (typeof proposal.rollback !== "string" || !/stop|restore|discard|retain|remove/i.test(proposal.rollback)) {
    reject("rollback must preserve a recovery path");
  }
  if (typeof proposal.next_gate !== "string" || proposal.next_gate.trim().length === 0) reject("next_gate is missing");

  const forbiddenClaims = /\b(passed|verified|successful|production|auto[- ]?merge|model call|provider call)\b/i;
  if (forbiddenClaims.test(JSON.stringify(proposal))) reject("proposal makes an unsupported result claim");

  console.log(JSON.stringify({
    ok: true,
    task_id: task.task_id,
    baseline_sha256: actualHash,
    candidate_path: candidatePath,
    mode: candidate.mode,
    fixed_checks: task.scope.fixed_checks,
  }));
}

main().catch((error) => {
  console.error(`DeepSeek research proposal rejected: ${error.message}`);
  process.exitCode = 1;
});