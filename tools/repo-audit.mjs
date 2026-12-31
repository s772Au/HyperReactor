#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import { existsSync, statSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const asJson = process.argv.includes("--json");
const failOnDebt = process.argv.includes("--fail-on-debt");

function runGit(args) {
  return execFileSync("git", args, {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    stdio: ["ignore", "pipe", "pipe"],
  }).trim();
}

function trackedFiles() {
  const output = execFileSync("git", ["ls-files", "-z"], {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  return output.split("\0").filter(Boolean);
}

function topLevel(file) {
  return file.split(/[\\/]/, 1)[0] || file;
}

function isGenerated(file) {
  const nestedBuildPath = /(?:^|[\\/])(?:target|node_modules)(?:[\\/]|$)/i.test(file);
  const rootGeneratedPath = /^(?:\.orchestrator|artifacts|evidence|obs|logs|runs|playwright-report|test-results)(?:[\\/]|$)/i.test(file);
  const generatedExtension = /\.(?:log|sqlite3?|tmp|temp|profraw|pdb)$/i.test(file);
  return nestedBuildPath || rootGeneratedPath || generatedExtension;
}

function summarizeFiles(files) {
  const groups = new Map();
  let bytes = 0;
  const large = [];
  for (const file of files) {
    const absolute = join(root, file);
    if (!existsSync(absolute)) continue;
    const size = statSync(absolute).size;
    bytes += size;
    const key = topLevel(file);
    const current = groups.get(key) ?? { files: 0, bytes: 0 };
    current.files += 1;
    current.bytes += size;
    groups.set(key, current);
    if (size > 200_000) large.push({ file, bytes: size });
  }
  return {
    files: files.length,
    bytes,
    groups: Object.fromEntries(
      [...groups.entries()].sort((a, b) => b[1].bytes - a[1].bytes),
    ),
    large: large.sort((a, b) => b.bytes - a.bytes),
  };
}

const files = trackedFiles();
const status = runGit(["status", "--short", "--untracked-files=all"]);
const statusLines = status ? status.split(/\r?\n/) : [];
const trackedGenerated = files.filter(isGenerated);
const report = {
  root,
  branch: runGit(["branch", "--show-current"]),
  head: runGit(["rev-parse", "--short", "HEAD"]),
  status: {
    changed: statusLines.length,
    untracked: statusLines.filter((line) => line.startsWith("??")).length,
  },
  worktrees: (runGit(["worktree", "list", "--porcelain"]).match(/^worktree /gm) ?? []).length,
  branches: runGit(["for-each-ref", "refs/heads", "--format=%(refname)"])
    .split(/\r?\n/)
    .filter(Boolean).length,
  tracked: summarizeFiles(files),
  trackedGenerated,
  canonicalPaths: [
    "AGENTS.md",
    "docs/PHILOSOPHY.md",
    "docs/DESIGN-COMPASS.md",
    "docs/TESTING.md",
    "docs/GOVERNANCE.md",
    "kernel/src",
    "kernel/src/bin/hr-host.rs",
    "browser/adapter.mjs",
    "desktop/adapter.mjs",
  ].map((file) => ({ file, present: existsSync(join(root, file)) })),
};

if (asJson) {
  console.log(JSON.stringify(report, null, 2));
} else {
  console.log(`repository ${relative(process.cwd(), root) || "."}`);
  console.log(`branch ${report.branch} @ ${report.head}`);
  console.log(`status changed=${report.status.changed} untracked=${report.status.untracked}`);
  console.log(`worktrees=${report.worktrees} local_branches=${report.branches}`);
  console.log(`tracked files=${report.tracked.files} bytes=${report.tracked.bytes}`);
  console.log("tracked bytes by top-level path:");
  for (const [name, value] of Object.entries(report.tracked.groups)) {
    console.log(`  ${name.padEnd(18)} ${String(value.files).padStart(6)} files ${String(value.bytes).padStart(12)} bytes`);
  }
  if (report.tracked.large.length > 0) {
    console.log("large tracked files:");
    for (const item of report.tracked.large.slice(0, 20)) {
      console.log(`  ${item.file} (${item.bytes} bytes)`);
    }
  }
  console.log(`tracked generated paths=${trackedGenerated.length}`);
}

const missing = report.canonicalPaths.filter((item) => !item.present);
if (failOnDebt && (missing.length > 0 || trackedGenerated.length > 0)) {
  if (missing.length > 0) console.error(`missing canonical paths: ${missing.map((item) => item.file).join(", ")}`);
  if (trackedGenerated.length > 0) console.error(`tracked generated paths: ${trackedGenerated.join(", ")}`);
  process.exitCode = 1;
}
