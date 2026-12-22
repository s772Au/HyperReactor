import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const page = readFileSync(new URL("./panel.html", import.meta.url), "utf8");
const script = page.match(/<script id="hrt-core">([\s\S]*?)<\/script>/)[1];
const panel = runInNewContext(script + "\napi", {});

test("trigger filters use current metadata only in raw mode and escape it", () => {
  const trigger = { kernel: 1, slot: 3, generation: 2 };
  const state = panel.project([{
    kind: "trigger.created", seq: 1, at_us: 1, trigger,
    data: { group: "Patrol", labels: ["<vision>"] },
  }]);
  const render = (filter, raw) =>
    panel.renderTriggers(panel.summary(state, 0), { filter, raw });
  assert.match(render("t4.2", false), /T4\.2/);
  assert.doesNotMatch(render("", false), /Patrol|vision/);
  assert.doesNotMatch(render("patrol", false), /T4\.2/);
  assert.match(render("patrol", true), /T4\.2/);
  assert.match(render("vision", true), /&lt;vision&gt;/);
  assert.doesNotMatch(render("", true), /<vision>/);
  panel.applyEvent(state, {
    kind: "trigger.config_changed", seq: 2, at_us: 2, trigger,
    data: { changes: [
      { path: "identity.group", after: null },
      { path: "identity.labels", after: ["new"] },
    ] },
  });
  assert.doesNotMatch(render("vision", true), /T4\.2/);
  assert.doesNotMatch(render("patrol", true), /T4\.2/);
  assert.match(render("new", true), /T4\.2/);
});
