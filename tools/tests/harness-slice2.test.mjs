import test from "node:test";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { readFile } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { normalizeCandidatePath } from "../harness-paths.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");

test("normalizes Windows separators without leaving the repository", () => {
  assert.equal(normalizeCandidatePath(root, "docs\\tasks\\deepseek-a4\\heldout-sample-1.json"), "docs/tasks/deepseek-a4/heldout-sample-1.json");
});

test("rejects absolute and traversal candidates", () => {
  assert.throws(() => normalizeCandidatePath(root, "C:\\\temp\\proposal.json"));
  assert.throws(() => normalizeCandidatePath(root, "../proposal.json"));
});


test("runner fences a real queue task around execution", async () => {
  const source = await readFile(resolve(root, "tools/run-deepseek-harness-agent.mjs"), "utf8");
  assert.match(source, /--queue-task/);
  assert.match(source, /\"claim\"/);
  assert.match(source, /\"heartbeat\"/);
  assert.match(source, /\"release\"/);
  assert.match(source, /result\\.exit_code === 0 && !executionError/);
});

test("rollback verifies candidate content before deletion", async () => {
  const source = await readFile(resolve(root, "tools/apply-self-improvement-proposal.mjs"), "utf8");
  assert.match(source, /createHash\(\"sha256\"\)/);
  assert.match(source, /candidate content hash mismatch/);
});
