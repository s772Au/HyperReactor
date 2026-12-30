# When does a partial transcript expire?

A speech recognizer emits a new hypothesis as audio arrives. A slower second worker scores each eligible hypothesis. To see whether a score is still useful, compare its completion time with the **next capture**, even if recognition of that capture is still in progress.

This offline example uses Python 3.10+ and its standard library. You supply durations and transcripts. No model, device, sleep or running service is required. Run the following commands from the repository root in a POSIX shell.

```sh
d=research/duplex/replay
python3 -B -m unittest discover -s "$d"
python3 "$d/replay.py" < "$d/example.json"
```

The report contains only integer times in nanoseconds and status values. The first synthetic turn demonstrates all three outcomes.

| Audio through | Speech ready | Advice ready | Status | Reason |
| --- | --- | --- | --- | --- |
| 320 ms | 420 ms | 640 ms | `stale` | The next capture wins the tie. |
| 640 ms | 745 ms | — | `skipped` | The final 26 ms of audio arrived at 666 ms. |
| 666 ms | 865 ms | 881 ms | `delivered` | The final result has no successor. |

The first turn's `final_lag_ns` is 215,000,000. The second turn starts with both workers idle and ends 95 ms after its last capture.

## Compare a recognizer that keeps only the latest waiting capture

If each recognition job can start from the complete audio so far, compare
the default queue with a single replaceable waiting slot.

```sh
python3 "$d/replay.py" --latest-speech < "$d/example.json"
```

The fixture above has no recognition backlog, so both reports match. To
create a backlog, set the first frame's `speech_us` to 400000 in a local
copy. That job runs from 320 ms to 720 ms. Both remaining captures have
arrived by then. The default queue processes both and reports a final lag
of 295 ms. With `--latest-speech`, the final replaces the waiting partial
and the lag drops to 190 ms.

A capture that arrives exactly when a waiting job could start also wins.
Replaced frames have status `coalesced` with null `heard_ns` and
`ready_ns`. A `skipped` frame completed recognition but missed its chance
to start scoring. Neither worker cancels work in progress. The final
always runs, including a closing marker at the same sample as a partial.

Use the default schedule for a streaming decoder that needs every chunk
to update its state. This comparison assumes fixed per-capture costs and
independent recognition requests. It changes only the offline replay.
The final texts stay the same. With `--revision-pair`, the selected
partial must have been delivered under the requested schedule.

## Pass only final transcripts to the offline Host

Use this option only for transcripts you intend to submit. It writes the actual text to stdout. The operator owns the ID mapping. Supply one distinct ID per turn in order.

```sh
d=research/duplex/replay
python3 "$d/replay.py" --finals < "$d/example.json" |
  cargo run --locked --manifest-path kernel/Cargo.toml --bin hr-host -- \
  voice-query --config kernel/examples/voice-query.json --stdin-json \
  --utterance-id 17 --utterance-id 9 --final
```

Expect two committed requests, first 17 then 9, and `final_committed=2` in the summary. The [voice-query operator](../../../docs/VOICE-QUERY-CLI.md) independently checks the input and request receipts. Only the two strings reach its standard input. The simulated clock, partials and advice never enter the Host. A delivered score grants no permission to interrupt a Trigger.

## Replay the last partial and its correction

To exercise a pending voice request while an independent draft continues, select one turn by its 1-based position. The selected turn must end in a partial followed by a final. Both must have been delivered. Run the following from the repository root.

```sh
d=research/duplex/replay
python3 "$d/replay.py" --revision-pair 2 < "$d/example.json" |
  cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml \
  --example duplex_intent -- --revisions
```

The pipe carries two raw UTF-8 lines, `刚才` and `刚才几点？`. Selecting turn 1 instead exits with status 2 and emits no text because the partial immediately before the final was skipped. Check the producer's exit code before using its output in a script. An earlier delivery cannot replace a late or missing correction.

The [Rust replay](../intent/README.md) uses its own clock and a busy voice lane. The queued partial is replaced by the final. Expect two commits, the older utterance 11 cancelled by the fixture, zero device effects and `defer` without weights. This exercises Host routing and receipts. It does not reproduce the source timeline or measure the delay of a running assistant.

Use either `--revision-pair TURN` or `--finals`. The former validates the entire batch and additionally requires that each selected line has 1 to 128 Unicode scalar values with at least one non-whitespace character. Control characters and U+2028 or U+2029 cannot be represented. The exporter never trims or shortens a line. Only the final pair is exported, even for turns with several earlier revisions.

## Supply a recording of your own

Use [example.json](example.json) as a local fixture template. Keep private recordings out of the repository. The entire input is a single UTF-8 JSON array of 1 to 8 independent turns, at most 1 MiB including whitespace. Close stdin after the array. Unknown fields, duplicate keys and missing or ambiguous endings fail the entire batch before any output.

Each turn has `setup_us` and 1 to 256 `frames`. Setup begins at time zero and can overlap the first capture. Each frame has the following fields.

| Field | Meaning |
| --- | --- |
| `end_sample` | Cumulative 16 kHz sample count from 1 to 480,000. Each sample contributes exactly 62,500 ns. |
| `speech_us` | Service time for this recognition step in microseconds. Include any final flush. |
| `advice_ns` | Service time in nanoseconds if scoring this revision. Skipped work consumes zero time. |
| `text` | Complete current transcript. A partial may be empty. A final must contain non-whitespace text. |
| `final` | Boolean, true exactly on the last entry. Only this entry may repeat the preceding sample count. |

Sample counts increase except for the closing marker above. All durations, including setup, are nonnegative integers bounded by 120 seconds each. Supply service times excluding queue waits. Keep durations fixed when comparing schedules, and remeasure if skipping a step changes later computation, such as cache reuse.

By default the recognizer processes every frame serially from its `capture_ns`. Each `heard_ns` includes any wait for the previous recognition. Advice can start when both the transcript and the worker are available. If the next capture has already arrived, the worker skips the score and reports a null `ready_ns`. Otherwise the worker finishes even if the score becomes stale. The final lag includes both queues. Inter-turn backlog, wire time, Host dispatch and actual playback are outside this calculation.
