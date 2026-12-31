// Exercise the shipped CLI without a browser download or any page outside
// the fresh profile. The normal test suite still defaults to Google Chrome.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const adapter = fileURLToPath(new URL("./adapter.mjs", import.meta.url));
const available = process.platform === "linux" && existsSync("/usr/bin/chromium");

for (const persistent of [false, true]) {
  const profile = persistent ? "persistent" : "temporary";
  test(`system Chromium answers hello and bye with a ${profile} profile`, {
    skip: !available && "requires Linux with /usr/bin/chromium",
  }, (t) => {
    const args = [adapter, "--headless", "--channel", "system-chromium", "--url", "about:blank"];
    if (persistent) {
      const dir = mkdtempSync(join(tmpdir(), "hr-chromium-"));
      t.after(() => rmSync(dir, { recursive: true, force: true }));
      args.push("--user-data-dir", dir);
    }
    const result = spawnSync(process.execPath, args, {
      input: '{"id":1,"type":"hello","protocol":"hyperreactor-adapter/1"}\n{"id":2,"type":"bye"}\n',
      encoding: "utf8",
      timeout: 30_000,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 0, result.stderr);
    const replies = result.stdout.trim().split("\n").map((line) => JSON.parse(line));
    assert.equal(replies.find((r) => r.id === 1)?.caps?.device, "browser");
    assert.equal(replies.find((r) => r.id === 2)?.type, "bye");
  });
}
