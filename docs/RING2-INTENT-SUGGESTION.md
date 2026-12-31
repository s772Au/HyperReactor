# Ring2 text-intent suggestion contract

This contract is the first executable boundary for a low-latency text and voice
Ring2 path. A final transcript enters on `voice.transcript.final`. A bounded
Program Trigger emits an advisory `intent.suggestion` signal with a stable model
revision and the source input revision.

The current fixture is intentionally credential-free and uses a deterministic
rule adapter. It proves the orchestration boundary before a learned head or a
DeepSeek call is selected. The adapter accepts at most 4096 UTF-8 bytes of text
and 128 bytes of utterance identity. Empty, control-bearing, malformed, and
over-sized input is refused. A transcript whose `input_revision` differs from
the upstream `current_revision` is stale and is refused before a suggestion is
emitted.

## Output and abstention

Each suggestion carries `utterance_id`, `label`, `confidence`, `abstained`,
`source`, `model_revision`, `input_revision`, and `captured_at_us`. Labels are
`stop`, `redirect`, `query`, and `abstain`. Low confidence is represented by an
explicit `abstain` label and `abstained: true`, rather than an implicit guess.

The signal is advisory. It has no device, filesystem, or network capability.
An executor that maps a suggestion to a Trigger call, cancellation, or device
effect must independently check the current input revision, policy, approval,
and effect receipt. A suggestion never authorizes an effect by itself.

## Replacing the rule adapter

The `model_revision` field is part of the replay contract. A learned classifier,
local ASR post-processor, or DeepSeek-assisted Trigger can replace the rule
body while retaining the same input and output schema. Every replacement must
publish a new revision, preserve explicit abstention, keep the input bounds,
and pass the fixture tests before it is connected to an effectful executor.

The executable fixture is
`kernel/tests/intent_suggestion.rs`, with the public shape in
`kernel/tests/fixtures/intent-suggestion.json`.
