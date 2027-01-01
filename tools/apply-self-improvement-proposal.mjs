#!/usr/bin/env node

import { access, mkdir, readFile, unlink, writeFile } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createHash } from "node:crypto";
import { normalizeCandidatePath } from "./harness-paths.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const evidenceDir = join(root, ".orchestrator", "evidence");
await mkdir(evidenceDir, { recursive: true });
const taskIndex = process.argv.indexOf("--task");
const taskPath = taskIndex >= 0 ? process.argv[taskIndex + 1] : join(root, "docs", "tasks", "deepseek-a4-bounded-self-improvement-task.json");
if (!taskPath) throw new Error("--task needs a path");
const proposalPath = process.argv[process.argv.indexOf("--proposal") + 1];
const applying = process.argv.includes("--apply");
const rollingBack = process.argv.includes("--rollback");
if (!proposalPath) throw new Error("--proposal is required");
if (applying && rollingBack) throw new Error("choose --apply or --rollback");
const task = JSON.parse(await readFile(resolve(taskPath), "utf8"));
const proposal = JSON.parse(await readFile(resolve(proposalPath), "utf8"));
const candidateRelative = normalizeCandidatePath(root, proposal.candidate_file?.path);
const candidatePath = resolve(root, candidateRelative);
const candidatePaths = task.scope.candidate_paths ?? ["docs/tasks/deepseek-a4/heldout-sample-1.json"];
if (!candidatePaths.includes(candidateRelative) || !candidateRelative.startsWith("docs/tasks/deepseek-a4/")) {
  throw new Error("candidate path is outside the designated A4 directory");
}
const evaluator = spawnSync(process.execPath, [join(root, "tools", "evaluate-self-improvement-proposal.mjs"), "--task", resolve(taskPath), "--proposal", resolve(proposalPath)], { cwd: root, encoding: "utf8", windowsHide: true });
if (evaluator.status !== 0) throw new Error(String(evaluator.stderr || evaluator.stdout).trim());
if (rollingBack) {
  const expectedText = JSON.stringify(proposal.candidate_file.content, null, 2) + "\n";
  let actualText;
  try { actualText = await readFile(candidatePath, "utf8"); } catch (error) {
    if (error.code === "ENOENT") throw new Error("candidate does not exist, refusing rollback");
    throw error;
  }
  const expectedHash = createHash("sha256").update(expectedText, "utf8").digest("hex");
  const actualHash = createHash("sha256").update(actualText, "utf8").digest("hex");
  if (actualHash !== expectedHash) throw new Error("candidate content hash mismatch, refusing rollback");
  await unlink(candidatePath);
  await writeFile(join(evidenceDir, "deepseek-a4-rollback.json"), JSON.stringify({ schema: 1, task_id: task.task_id, action: "rollback", path: proposal.candidate_file.path, sha256: actualHash }, null, 2) + "\n", "utf8");
  console.log(JSON.stringify({ ok: true, action: "rollback", path: proposal.candidate_file.path }));
} else if (applying) {
  try { await access(candidatePath); throw new Error("candidate already exists, refusing overwrite"); } catch (error) { if (error.code !== "ENOENT") throw error; }
  await mkdir(dirname(candidatePath), { recursive: true });
  await writeFile(candidatePath, JSON.stringify(proposal.candidate_file.content, null, 2) + "\n", "utf8");
  await writeFile(join(evidenceDir, "deepseek-a4-apply.json"), JSON.stringify({ schema: 1, task_id: task.task_id, action: "append_only_create", path: proposal.candidate_file.path, evaluator: "ok" }, null, 2) + "\n", "utf8");
  console.log(JSON.stringify({ ok: true, action: "append_only_create", path: proposal.candidate_file.path }));
} else {
  console.log(JSON.stringify({ ok: true, action: "dry_run", path: proposal.candidate_file.path }));
}

