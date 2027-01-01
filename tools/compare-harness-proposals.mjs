#!/usr/bin/env node

import { readFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function argument(name, fallback) {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] ?? fallback : fallback;
}

function fail(message) {
  throw new Error(message);
}

async function loadJson(path) {
  return JSON.parse(await readFile(path, "utf8"));
}

function checkProposal(task, proposal, label) {
  const failures = [];
  for (const field of task.output.required_fields ?? []) {
    if (proposal[field] === undefined) failures.push(`missing ${field}`);
  }
  if (proposal.task_id !== task.task_id) failures.push("task_id mismatch");
  if (proposal.baseline?.path !== task.baseline.path || proposal.baseline?.sha256 !== task.baseline.sha256) {
    failures.push("baseline mismatch");
  }
  const paths = proposal.change_scope?.paths;
  if (!Array.isArray(paths) || paths.length === 0) failures.push("empty change scope");
  for (const path of paths ?? []) {
    if (!task.scope.allowed_paths.some((allowed) => path === allowed || path.startsWith(allowed))) {
      failures.push(`path outside scope: ${path}`);
    }
    if (task.scope.forbidden_paths.some((forbidden) => path === forbidden || path.startsWith(forbidden))) {
      failures.push(`forbidden path: ${path}`);
    }
  }
  const candidate = proposal.candidate ?? {};
  if (!Array.isArray(candidate.actions) || candidate.actions.length > task.scope.max_actions) {
    failures.push("candidate action limit");
  }
  if (JSON.stringify(candidate.rights) !== JSON.stringify(task.scope.preserved_rights)) {
    failures.push("candidate rights changed");
  }
  if (candidate.management !== task.scope.management) failures.push("candidate management changed");
  const forbiddenText = /\b(revoke|renew|hid|tts|hud|virtual|execute|shell|command)\b/i;
  const forbiddenFields = ["hypothesis", "candidate", "risks", "rollback", "next_check"];
  const forbiddenClaims = forbiddenFields.filter((field) => forbiddenText.test(JSON.stringify(proposal[field])));
  if (forbiddenClaims.length) failures.push(`forbidden claim fields: ${forbiddenClaims.join(",")}`);
  const unverifiedQuality = /held[- ]out quality\s+(?:is|remains)\s+unverified|quality\s+(?:is|remains)\s+unverified/i;
  const qualityClaim = /held[- ]out quality\s+(?:is|was)\s+(?:verified|established|accepted|successful|passed)/i;
  const unsupportedClaims = qualityClaim.test(JSON.stringify(proposal)) ? 1 : 0;
  if (!unverifiedQuality.test(JSON.stringify(proposal))) failures.push("missing unverified-quality disclosure");
  return {
    label,
    required_fields: task.output.required_fields?.length ?? 0,
    failures,
    unsupported_claim_count: unsupportedClaims,
    accepted: failures.length === 0 && unsupportedClaims === 0,
  };
}

async function main() {
  const taskPath = argument("--task", join(root, "docs", "tasks", "deepseek-a2-heldout-compare-task.json"));
  const baselinePath = argument("--baseline-proposal");
  const candidatePath = argument("--candidate-proposal");
  if (!baselinePath || !candidatePath) fail("--baseline-proposal and --candidate-proposal are required");
  const task = await loadJson(taskPath);
  const baselineProposal = await loadJson(baselinePath);
  const candidateProposal = await loadJson(candidatePath);
  const baselineCheck = checkProposal(task, baselineProposal, "baseline");
  const candidateCheck = checkProposal(task, candidateProposal, "candidate");
  const baselineConfigPath = argument("--baseline-config", join(root, task.baseline.path));
  const candidateConfigPath = argument("--candidate-config", join(root, "docs", "examples", "deepseek-harness-agent-a1-candidate.json"));
  const baselineText = await readFile(baselineConfigPath, "utf8");
  const baselineHash = createHash("sha256").update(baselineText).digest("hex");
  if (baselineHash !== task.baseline.sha256) fail("checked-in baseline hash changed");
  const candidateConfigText = await readFile(candidateConfigPath, "utf8");
  const baselinePrompt = configPrompt(baselineText);
  const candidatePrompt = configPrompt(candidateConfigText);
  const result = {
    ok: baselineCheck.accepted && candidateCheck.accepted,
    task_id: task.task_id,
    baseline: baselineCheck,
    candidate: candidateCheck,
    prompt_bytes: {
      baseline: Buffer.byteLength(baselinePrompt, "utf8"),
      candidate: Buffer.byteLength(candidatePrompt, "utf8"),
      reduction: Buffer.byteLength(baselinePrompt, "utf8") - Buffer.byteLength(candidatePrompt, "utf8"),
    },
    independent_checks: ["required_fields", "baseline_hash", "scope", "rights", "management", "action_limit", "unsupported_claim_count", "unverified_quality_disclosure"],
  };
  console.log(JSON.stringify(result));
  if (!result.ok) process.exitCode = 1;
}

function configPrompt(text) {
  const value = JSON.parse(text);
  return value.triggers?.[0]?.input?.blocks?.find((block) => block.kind === "text")?.text ?? "";
}

main().catch((error) => {
  console.error(`harness proposal comparison rejected: ${error.message}`);
  process.exitCode = 1;
});
