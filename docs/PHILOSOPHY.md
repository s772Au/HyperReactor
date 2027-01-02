# What should an agent do while it waits for itself?

[中文设计缘起与取舍](DESIGN-COMPASS.md) · [Run the examples](../README.md) · [Ring profiles](RINGS.md)

The [roadmap](../ROADMAP.md) applies these principles to browser choice, desktop input, audiovisual streams and local specialists. When a sensor or executor changes, check the same Trigger for permissions, freshness, cancellation and receipts.

HyperReactor started with a question about video. If a model accepts images, can we give it a sequence of stills and expect it to understand motion?

Suppose it can. Ask it to catch a moving square. It can describe every frame perfectly and still miss. By the time it answers, the square has moved.

We wanted the experience of talking to an agent while it works. It can keep watching while it explains a miss, act while you're talking and hear you tell it to stop. That goal led us from how to encode a frame to who gets to start the next turn.

## Where is the square going?

| Latest frame · `raw` | Four instants · `grid` | Estimated motion · `flow` |
| --- | --- | --- |
| ![A square between two horizontal bands](figures/motion-raw.png) | ![Four timestamped frames showing the square moving right](figures/motion-grid.png) | ![Arrows on the latest frame indicating rightward motion](figures/motion-flow.png) |

The first image is consistent with movement in either direction, or none at all. The second spends spatial resolution to show time. The third keeps the latest frame at full size and draws estimated motion over it. The arrows can be wrong. They're also annotations, so the agent must never mistake them for targets.

These are actual outputs from [the encoder](../kernel/src/media/encode.rs). The same eight synthetic frames show the square moving ten pixels to the right per frame. Reproduce them in the repository root. Each directory contains the inputs, `out.ppm` and timing metadata. The PNGs above preserve the RGB pixels.

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --example encode_dump -- raw target/raw motion
cargo run --locked --manifest-path kernel/Cargo.toml --example encode_dump -- grid target/grid motion
cargo run --locked --manifest-path kernel/Cargo.toml --example encode_dump -- flow target/flow motion
```

Reading a number calls for sharp text. Estimating a trajectory calls for evidence across time. An agent's question can change mid-task. A Trigger's pre-input configuration decides which time window and encoding shall shape its next request; when authorized, a model can adjust that configuration through the generic Trigger config editing path.

```json
{"window":{"preroll_ms":300,"fps":10},"formats":["flow"]}
```

For a turn due at time `T`, the host prepares samples near `T−300 ms`, `T−200 ms`, `T−100 ms` and `T`. Starting the recorder at `T` would add a whole window of delay and show a different interval. Assembly checks the encoded images, actual sample times and completeness markers. The configured observation informs the next request without pretending that every branch sees the same provisional adjustment.

## When does a decision become obsolete?

Imagine a new observation every 100 ms and a fixed delay of 300 ms to the first actionable output. Assume enough capacity to overlap requests.

```text
time (ms)   0         100       200       300       400       500
turn A      see ─────────────────────────→ act?
turn B                see ─────────────────────────→ act?
turn C                          see ─────────────────────────→ act?
turn D                                    see ─────────────────────→
```

After the first 300 ms, an answer could arrive every 100 ms. Each answer would still be 300 ms old. The agent has increased its decision rate without reducing the age of a single decision.

Cancel the previous turn on every new observation and **no action ever survives**. Try the [controlled-clock experiment](../kernel/tests/freshness.rs). With a 450 ms age limit and ten ticks it records seven first-action samples by the end of the test. Now let B finish before A. What should happen to A's late click?

In [the host test](../kernel/tests/host_llm.rs) named `w76_ten_hz_newer_success_skips_only_conflicting_old_actions`, the Trigger requests `skip_after_newer_success`.

| What B did first | What happens to A's click |
| --- | --- |
| Clicked successfully on a conflicting resource | The host skips the older click. |
| Tried to click and the device refused | The attempt doesn't disqualify A. Other checks still apply. |
| Spoke successfully | Speech leaves the pointer decision alone. |

The queue introduces another interval of uncertainty. The target may exist when the model answers and disappear while another task holds the pointer. This is why a [change of scene while waiting](../kernel/tests/acceptance_strict.rs) matters at the point of action.

The same reasoning can eliminate unnecessary waits. “I'm still looking” can be spoken while the device owes us a click receipt. “I've clicked it” depends on that receipt. Both sentences use the same voice. Only the latter needs an explicit dependency. Compare `w35_independent_resources` and `w35_explicit_after` in the [stream tests](../kernel/tests/w3_stream.rs).

Even the end of a model response can be an unnecessary wait. The [Chrome test](../kernel/tests/fixtures/chrome.rs) sends one bound symbol, `X`, and withholds the end of the stream until the host reports that the click took effect. A host that buffers the whole answer would deadlock until the test times out. This is a real browser with a scripted model. It tests ordering. Measuring provider latency and evaluating autonomous macro design require separate experiments.

## How a loop turns into a tree

With several turns in flight, it becomes awkward to ask where the agent is in *the* loop. Instead, ask what would justify starting one more turn.

A retry can wake on a timer. An observer can wake on a change in a region of the screen. A tracker can signal a model when two objects cross and it loses confidence. A conversation can continue from the last committed answer. Each of these choices fits in a **Trigger**. The same scheduler can start a model turn or call a local function. An operator can trace either kind of work back to what started it and stop the source.

Delegation now has finer boundaries. Can an observer change its sampling rate? Enlarge the region it can see? Pass a single frame to another program? Give that program access to all future frames? These choices have very different consequences. [Field-level permissions](CONTRACT.md) let a planner delegate part of the job of changing a Trigger.

One more choice changes the character of the whole system. Where should the next turn start thinking?

- Give two observers the same committed prefix and different views. Neither has to wait for the other to finish writing.
- Always return to that prefix with fresh evidence and you get a detector.
- Follow each new commit and you get a conversation.
- Follow for a few turns, then return to the anchor and you get short-term continuity with bounded growth.
- Derive an edited branch and another worker can pick up the relevant evidence without changing what the first worker saw.

In the [five-turn experiment](../kernel/tests/trigger_wiring.rs), `follow: true` and `rewind_after: 2` yield request input lengths of `1, 2, 1, 2, 1`. The three-turn control yields `1, 2, 3`. These are counts of input items. Provider cache reuse needs a provider receipt. An edit has a separate failure path. For example, if the archive cannot yet see the committed prefix, the host can report `context.edit.refused` and keep the unedited prefix. Inspect what actually went into the next request.

There is a catch. The anchor might still say “click once when the target appears”. If we return there after clicking, what tells the worker that the click already happened? Receipts, state or a deduplication rule have to survive that choice. **Rewinding a conversation cannot rewind the world.**

## How a missed click becomes a design decision

Maybe the square never appeared in the frames the model saw. Maybe the pointer was busy. Maybe a previous turn had already clicked and the next one had lost that fact. A recording of the final screen could make all three failures look alike.

A different sampling window could fix the first. A different resource policy might fix the second. The third calls for a better handoff. Giving the same worker one more attempt at clicking won't necessarily change any of those conditions.

That's the connection between real-time operation and recursive self-improvement at the harness layer. **Describe the whole job. Expose only what each decision needs.** An agent with time to investigate should be able to change how subsequent attempts are organized. A worker with milliseconds to spare may need to choose a single prepared macro. A reliable decision could eventually run as a local function. If its assumptions break, a model should be able to take the question back.

We want many small decisions to compose into a capable system without requiring each participant to understand the entire tree. The six principles below explain what to preserve when changing one part of it.

## D1. Give different kinds of work a common lifecycle

A trigger describes the source of work, relevant observations, execution target, schedule, budget and limits. A cheap program and a model can take different paths through the runtime while remaining subject to admission, revocation and stopping rules. This makes a change of implementation easier to reason about.

Imagine a detector that has become reliable enough to run locally. Moving it out of a model call should save inference cost. If that change also bypasses cancellation or loses attribution, the new detector changes the contract. A reviewer should ask which of those differences the task actually requires.

## D2. Expose capabilities in proportion to the decision

Time is one constraint on intelligence. A planner can afford to read a full Trigger definition, reason about interactions and design a macro. A worker with a brief opportunity to act may only need a choice among approved macros. A local coordinator can translate between the two.

We use four separate questions when changing a profile.

1. What can the underlying system express?
2. What does this model see in this request?
3. What does the host authorize at the moment of use?
4. Which participant pays the extra latency and memory cost?

Shrinking a tool menu helps with the second and fourth questions. Enforcement still belongs to the host. [Current profiles and compatibility](RINGS.md) describe where today's defaults differ from this goal.

## D3. Measure the useful action

For a streaming reaction, the important interval can end before the last token arrives. Record the observation time, dispatch, first actionable output, final validation, effect and receipt. A fast answer based on a stale frame may have no value.

Precomputing an image earlier gives the encoder more time and can increase observation age. A static button and a moving target justify different choices. Always report rejected and missing observations alongside latency. When adding concurrency, keep the number of completed heavy jobs and the longest wait visible.

## D4. Separate history, working context and provider reuse

An event that already happened remains part of the record. The next model call may use a shorter branch. A provider may reuse some computation for an identical prefix. Each of these statements needs its own evidence.

A proposed fast-worker policy is to return to a fixed cache point after a count or length threshold. A coordinator might occasionally replace an expensive prefix. A long-horizon planner could compare several branches. These policies should preserve the ability to explain an earlier effect and must never replay an action solely because the input was rewound.

Measure actual request bytes, reported cached tokens where available, time to the first useful output, cost and task success. A shared local object alone tells us nothing about a remote cache hit.

## D5. Make delegation reversible

A procedure can become a program after repeated success. A layout change may require returning the decision to a model. Both directions matter. Pin the version being delegated, restrict its effects, set limits and make withdrawal observable. A revoked grant must still stop a queued effect. A physical effect already applied has its own consequences.

This also shapes collaboration among contributors. A change that improves throughput for a batch worker should include a case where an urgent task and a stop signal arrive while that worker is busy.

## D6. Evaluate the process that proposes improvements

Our ambition is recursive self-improvement at the harness layer. The software around a model can observe mistakes, revise a procedure, and evaluate future changes. Model weights can stay fixed.

A useful first experiment would keep a baseline task set and a separate set of unfamiliar layouts. Compare two versions of a delegation policy under the same compute and time budgets. Count correct effects, missed opportunities, unauthorized attempts, intervention time and cost. Preserve failures. Roll back a policy if independent checks regress.

A stronger experiment would compare two ways of *finding* better policies over several iterations. Do later iterations produce more transferable improvements for the same budget? Keep the evaluator, permissions and holdout set outside the candidate's control. The existing runtime provides parts of this experiment. Sustained improvement remains a hypothesis.
