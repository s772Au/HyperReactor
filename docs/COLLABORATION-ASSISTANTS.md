# HyperReactor collaboration assistants

This fixture defines a small, reviewable collaboration lane for the three
DeepSeek subscriptions. It is an opt-in composition of ordinary Triggers, not
an execution agent or a secret store. The machine-readable fixture is
`kernel/tests/fixtures/collaboration-assistant.json`.

## Boundaries

| stage | Trigger source | route | permitted work |
| --- | --- | --- | --- |
| navigation | external `collab.request` | `opendesign-amr-go-1` | read-only caller/file navigation and citations |
| test planning | external `collab.request` | `opendesign-amr-go-2` | read-only commands and expected evidence |
| result summary | signal `collab.approved` | `opendesign-amr-pro` | summarize reviewed reports after an explicit approval signal |

All three Triggers disable core and tail tools, expose no actions or macros,
and hold only the lifecycle and inference rights needed to produce text. The
fixture names environment variables for the three keys. It never contains key
material. The host must populate those variables locally, and the normal model
key handling removes them before child processes are started. The endpoint is
the complete Responses URL (`https://amr-link.open-design.ai/v1/responses`),
because `HttpTransport` sends to the configured endpoint without appending a
path.

`collab.request` starts the first two stages together, so navigation and test
planning can run in parallel. The summary Trigger has a different source and
cannot start until an operator or a reviewed local coordinator emits the
`collab.approved` signal. A signal payload is treated as report metadata and
does not grant execution rights.

## Pure report validation

The follow-up fixture `kernel/tests/fixtures/collaboration-validator.json`
describes a pure Program Trigger for `collab.report.submitted`. Its
`collab.validate` entry accepts only a bounded `{run_id, role, report_ref,
text}` object, rejects duplicate `run_id` values, and emits a normalized
`collab.report.validated` signal. It has no device, filesystem, or network
effect. Validation never starts the summary model. An operator still sends
`collab.approved` after reviewing the validated report. The regression
`collaboration_validator` covers normalization, duplicate and length refusal,
approval gating, audit receipts, and zero device effects.

## Cancellation, failure, and audit

The host owns cancellation. An operator stop or `Host::estop` cancels all
in-flight model streams and emits `round.aborted`; it does not retry a report.
A provider failure has the same terminal receipt with its transport reason.
The host event bus is the audit surface for `trigger.fired`, `round.started`,
`round.committed`, `round.finished`, and `round.aborted`. Consumers should
retain the run id, Trigger reference, round id, provider/model pair, and the
terminal event before presenting a summary for approval.

The deterministic regression `collaboration_assistant` uses only
`ScriptedTransport`, a recorded device, and a writable temporary directory.
It proves the two parallel read-only rounds, the approval gate, cancellation,
failure receipts, provider selection, and absence of device effects. It does
not call a live endpoint and therefore does not claim model-quality evidence.

## Enabling the real routes

Copy the provider entries into a host configuration after reviewing the target
rings and local policy. Put GO-1 in the primary `model` field, then put GO-2 and
PRO in `model_routes` with their distinct provider names. Each HTTP route uses
the complete Responses URL, the same model id, and its own `key_env` name. Keep
the keys in the process environment or an operator-managed key file. Use a
separate run id and an explicit approval step for every test batch. Do not grant
`hid`, `tts`, `run`, `signal`, `view`, or `capture` to these assistant Triggers.
