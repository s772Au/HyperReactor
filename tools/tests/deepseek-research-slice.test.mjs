import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
const evaluator = join(root, "tools", "evaluate-deepseek-research-proposal.mjs");
const taskPath = join(root, "research", "deepseek", "deepseek-harness-research-task.json");
const task = JSON.parse(readFileSync(taskPath, "utf8"));

function proposal(path = "research/deepseek/candidates/sample-1.json") {
  return {
    task_id: task.task_id,
    baseline: task.baseline,
    candidate_file: {
      path,
      mode: "append_only_create",
      content: {
        schema: 1,
        task_id: task.task_id,
        status: "candidate",
        baseline: task.baseline,
        rights: task.scope.preserved_rights,
        management: false,
        max_actions: 0,
        scope: ["research/deepseek/candidates/"],
        evidence: [],
      },
    },
    checks: ["required_fields"],
    rollback: "Discard only the candidate file and retain the baseline and controls.",
    next_gate: "Independent review of the research-only diff and the default test gate.",
  };
}

function runProposal(value) {
  const directory = mkdtempSync(join(tmpdir(), "hyperreactor-research-test-"));
  const proposalPath = join(directory, "proposal.json");
  writeFileSync(proposalPath, JSON.stringify(value), "utf8");
  try {
    return execFileSync(process.execPath, [evaluator, "--task", taskPath, "--proposal", proposalPath], {
      cwd: root,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

test("accepts repository-relative paths with Windows separators", () => {
  const result = runProposal(proposal("research\\deepseek\\candidates\\sample-1.json"));
  assert.match(result, /"ok":true/);
});

test("rejects traversal outside the research scope", () => {
  assert.throws(() => runProposal(proposal("research/deepseek/candidates/../outside.json")), /designated research files|outside/);
});

test("keeps the default runtime-boundaries gate in the package scripts", () => {
  const packageJson = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  assert.match(packageJson.scripts.test, /test:runtime-boundaries/);
  assert.ok(task.scope.forbidden_paths.includes("kernel/"));
  assert.ok(task.scope.forbidden_paths.includes("package.json"));
});