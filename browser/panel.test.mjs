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

async function pollingPanel() {
  const nodes = {};
  const requests = [];
  let tick;
  runInNewContext(script, {
    document: { getElementById: id => nodes[id] ??= { dataset: {}, value: "" } },
    setInterval(fn) { tick = fn; },
    fetch(url) {
      const response = Promise.withResolvers();
      requests.push({ url, ...response });
      return response.promise;
    },
  });
  function takePoll(done, since = 0) {
    const [summary, batch] = requests.splice(0, 2);
    assert.equal(summary.url, "/summary");
    assert.equal(batch.url, `/events?since=${since}`);
    return {
      reply(history, dropped = 0) {
        const host = panel.summary(panel.project(history), dropped);
        const events = history.filter(event => event.seq > since);
        summary.resolve({ ok: true, json: () => host });
        batch.resolve({ ok: true, json: () => ({ since, latest: host.seq, dropped, events }) });
        return done;
      },
      fail() {
        summary.resolve({ ok: false });
        batch.resolve({ ok: false });
        return done;
      },
    };
  }
  // Finish the poll issued by boot() before triggering the timer and button.
  takePoll().reply([]);
  await new Promise(resolve => setImmediate(resolve));
  return { nodes, timer: since => takePoll(tick(), since), manual: since => takePoll(nodes.refresh.onclick(), since) };
}

const click = { kind: "effect.applied", seq: 1, at_us: 10, round: 1, data: { effect_id: 1, op: "click" } };
const end = { kind: "round.finished", seq: 2, at_us: 20, round: 1, data: {} };

for (const order of ["oldest first", "newest first"]) {
  test(`overlapping panel polls count each event once (${order})`, async () => {
    const { nodes, timer, manual } = await pollingPanel();
    const older = timer();
    const newer = manual();
    if (order === "newest first") {
      await newer.reply([click, end]);
      await older.reply([click]);
    } else {
      await older.reply([click]);
      await newer.reply([click, end]);
    }
    assert.match(nodes.sub.textContent, /序号 2 .* 2 个事件/);
    assert.match(nodes.metrics.innerHTML, /1 次成功提交/);
    assert.deepEqual(nodes.events.innerHTML.match(/effect\.applied|round\.finished/g), ["effect.applied", "round.finished"]);
    const next = { kind: "round.started", seq: 3, at_us: 30, round: 2, data: {} };
    await timer(2).reply([click, end, next]);
    assert.match(nodes.sub.textContent, /序号 3 .* 3 个事件/);
  });
}

test("a superseded poll cannot roll back the host summary or connection status", async () => {
  const { nodes, timer, manual } = await pollingPanel();
  const slow = timer();
  const failed = timer();
  await manual().reply([end], 1);
  await slow.reply([click]);
  await failed.fail();
  assert.match(nodes.sub.textContent, /序号 2 .*使用宿主汇总/);
  assert.equal(nodes.state.dataset.kind, "ok");
  await timer(2).fail();
  assert.equal(nodes.state.dataset.kind, "bad");
});

test("a successful idle refresh supersedes older failures at the same cursor", async () => {
  const { nodes, timer, manual } = await pollingPanel();
  await timer().reply([click]);
  const older = timer(1);
  await manual(1).reply([click]);
  await older.fail();
  assert.equal(nodes.state.dataset.kind, "ok");
  assert.match(nodes.sub.textContent, /序号 1 .* 1 个事件/);

  // A newer failure still matters, even if an earlier request just succeeded.
  const idle = timer(1);
  const current = manual(1);
  await idle.reply([click]);
  await current.fail();
  assert.equal(nodes.state.dataset.kind, "bad");
});

test("an older poll can still deliver the first event after an idle refresh", async () => {
  const { nodes, timer, manual } = await pollingPanel();
  const older = timer();
  await manual().reply([]);
  await older.reply([click]);
  assert.match(nodes.sub.textContent, /序号 1 .* 1 个事件/);
  assert.match(nodes.metrics.innerHTML, /1 次成功提交/);
});
