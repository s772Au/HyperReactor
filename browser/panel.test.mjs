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

test("capability revocation preserves trigger running status", () => {
  const trigger = { kernel: 1, slot: 0, generation: 1 };
  const state = panel.project([
    { kind: "trigger.created", seq: 1, at_us: 1, trigger, data: { status: "running" } },
    { kind: "trigger.state_changed", seq: 2, at_us: 2, trigger, data: { to: "revoked", scope: "capabilities" } },
  ]);
  const sum = panel.summary(state, 0);
  assert.equal(sum.triggers[0].status, "running");

  panel.applyEvent(state, {
    kind: "trigger.state_changed", seq: 3, at_us: 3, trigger, data: { to: "paused" },
  });
  assert.equal(panel.summary(state, 0).triggers[0].status, "paused");
});

test("macro-step effect events merge as derived without counting as unattributed", () => {
  const trigger = { kernel: 1, slot: 0, generation: 1 };
  const attribution = {
    effect_id: 1,
    op: "click",
    origin: "macro_step",
    root_round: 3,
    parent_round: 4,
    invocation: 7,
    step: "click_ok",
    step_ticket: 42,
    stream: [2, 5],
  };
  const state = panel.project([
    { kind: "round.started", seq: 1, at_us: 10, trigger, round: 4, data: { target: "llm" } },
    { kind: "effect.queued", seq: 2, at_us: 20, trigger, round: null, data: attribution },
    { kind: "effect.dispatched", seq: 3, at_us: 30, trigger, round: null, data: { ...attribution, ticket: 99 } },
    { kind: "effect.applied", seq: 4, at_us: 40, trigger, round: null, data: { ...attribution, ticket: 99 } },
  ]);
  const sum = panel.summary(state, 0);
  assert.equal(sum.counts.effects_without_round, 0);
  assert.equal(sum.effects.length, 1);
  assert.equal(sum.effects[0].key, "macro:7:1:click_ok");
  assert.equal(sum.effects[0].derived, true);
  assert.equal(sum.effects[0].origin, "macro_step");
  assert.equal(sum.effects[0].step_ticket, 42);
  assert.deepEqual(Array.from(sum.effects[0].stream), [2, 5]);
  assert.equal(sum.effects[0].ticket, 99);
  assert.equal(sum.effects[0].status, "applied");
  assert.equal(sum.rounds[0].derived_effects, 1);
  assert.equal(sum.rounds[0].direct_effects, 0);
  assert.equal(sum.rounds[0].effects, 1);
  assert.match(panel.renderEffects(sum), /派生/);
});
