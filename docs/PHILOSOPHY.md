# Who should pay for the next decision?

[中文设计原则](DESIGN-COMPASS.md) · [Ring profiles](RINGS.md) · [Research questions](../ROADMAP.md)

Consider an agent that watches a small area of a screen. The right response is usually obvious, but the page changes layout occasionally. An investigator working on the same machine may need minutes to explain the change. The button can disappear before the investigator finishes a sentence.

How much of the investigation belongs inside every click?

HyperReactor starts with two design choices. Give the system a rich language for describing work. Then give each participant the smallest part it needs for its current decision. Together these choices let an expensive decision help many cheap ones.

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
