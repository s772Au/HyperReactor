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
mutate a grant, write a file or send a provider request. The integration point
is a Program Trigger that validates the record and emits a receipt or a typed
refusal. It can forward a valid suggestion to a Ring1/Ring0 decision path, but
it cannot turn the suggestion into an effect on its own.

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
