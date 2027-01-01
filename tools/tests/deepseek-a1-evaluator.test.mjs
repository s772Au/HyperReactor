import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
const evaluator = join(root, "tools", "evaluate-harness-proposal.mjs");
const taskPath = join(root, "docs", "tasks", "deepseek-a1-task.json");
const samplePath = join(root, "docs", "examples", "deepseek-a1-proposal.sample.json");
const task = JSON.parse(readFileSync(taskPath, "utf8"));
const sample = JSON.parse(readFileSync(samplePath, "utf8"));

function runProposal(proposal) {
  const directory = mkdtempSync(join(tmpdir(), "hyperreactor-a1-evaluator-"));
  const proposalPath = join(directory, "proposal.json");
  writeFileSync(proposalPath, JSON.stringify(proposal), "utf8");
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

test("accepts the checked-in A1 sample and normalizes Windows paths", () => {
  const proposal = structuredClone(sample);
  proposal.change_scope.paths = ["docs\\examples\\deepseek-harness-agent.json"];
  const result = JSON.parse(runProposal(proposal));
  assert.equal(result.ok, true);
  assert.deepEqual(result.paths, ["docs/examples/deepseek-harness-agent.json"]);
});

test("rejects a proposal that changes the preserved rights", () => {
  const proposal = structuredClone(sample);
  proposal.candidate.rights = ["fire"];
  assert.throws(() => runProposal(proposal), /rights differ/);
});

test("rejects file-prefix escapes and traversal outside the A1 scope", () => {
  const prefixEscape = structuredClone(sample);
  prefixEscape.change_scope.paths = ["docs/examples/deepseek-harness-agent.json/extra"];
  assert.throws(() => runProposal(prefixEscape), /outside the A1 scope/);

  const traversal = structuredClone(sample);
  traversal.change_scope.paths = ["docs/checkpoints/../package.json"];
  assert.throws(() => runProposal(traversal), /outside the A1 scope|forbidden path/);
});

test("adds only the A1 evaluator script while preserving existing test gates", () => {
  const packageJson = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  assert.equal(packageJson.scripts["agent:evaluate"], "node tools/evaluate-harness-proposal.mjs");
  assert.match(packageJson.scripts.test, /test:runtime-boundaries/);
  assert.ok(packageJson.scripts["test:host"]);
  assert.ok(packageJson.scripts["test:runtime-boundaries"]);
});
