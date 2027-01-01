# Model adapter contract for HyperReactor Trigger

The trained files in this directory are research artifacts. A Trigger may use
their output as a bounded suggestion through
`hyperreactor.trigger.model-advice/1`.

Each record carries the input revision, utterance identity, observation time,
model revision, confidence and an explicit status. Partial transcripts,
stale revisions, old observations, low confidence and conflicting text/audio
votes become `defer` or `abstain`. A suggestion always has
`execution_authorized: false`.

The Host remains responsible for subscription, rights, freshness, cancellation,
receipt ownership and emergency stop. A Ring2 adapter must not call a device,
mutate a grant, write a file or send a provider request. A future integration point could be a Program Trigger that validates the record and emits a receipt or a typed refusal. It could forward a valid suggestion to a Ring1/Ring0 decision path, but it could not turn the suggestion into an effect on its own.

## Current caller boundary

At baseline `e995dc8161ba4b45ec143f3dcc5e65fc0cff379f`, this schema is research-only. The implemented callers are `specialist_observation_adapter.py` (`observe` and `run_observation_contract_tests`) and `test_specialist_observation_adapter.py`. No production Host or `ProgramCtx` code parses `hyperreactor.trigger.specialist-observation/1`.

The existing Rust `kernel/tests/local_specialist.rs` regression is a separate Host/ProgramCtx path. It reads an authorized ROI and emits the older `local.ocr.result` signal to a downstream model Trigger. Its rights, freshness, cancellation, receipt and device assertions do not make it a caller of this schema.

Until a separate bridge is implemented, an envelope is data-only advisory input. `execution_authorized` is fixed to `false` and must not be accepted as an effect grant, coordinate grant or downstream permission. Any future bridge must prove that the downstream Host still owns rights, receipts, cancellation and emergency-stop checks.

`trigger_adapter_contract.py` contains six offline checks for final, partial,
stale, conflicting, low-confidence and effect-free cases. The model results
remain advisory until real microphone, speaker-overlap, revision and Host
receipt evidence exists.

`trigger_model_adapter.py` is the concrete frozen-fusion bridge. It records the
two trained HyperReactor fixture checkpoint revisions, requires audio and text
candidate agreement before emitting a suggestion, and delegates partial,
conflicting and stale cases to the same `defer` or `abstain` rules.

`host-voice-fixture.json` is a minimal formal Host
configuration for the voice lane. Its headless self-test keeps the Trigger
effect-free and records zero model requests until a trusted local indication is
delivered.

## Specialist observations

Local OCR, object detection and motion forecasts use `specialist_observation_adapter.py` and the `hyperreactor.trigger.specialist-observation/1` schema. The envelope carries the specialist source and kind, model and input revisions, observation time, payload digest and lifecycle status. Incomplete results defer. Stale revisions, freshness failures, revocation, cancellation and low confidence abstain. These observations remain advisory and always set `execution_authorized=false`.

The adapter does not map a target box, OCR region or forecast directly to a device action. A trusted Host or downstream Trigger must perform rights, receipt, cancellation and emergency-stop checks before any separate policy decision.
