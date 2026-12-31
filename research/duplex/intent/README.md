# A local intent suggestion while a Trigger is busy

The executable Ring2 adapter boundary is documented in
[`docs/RING2-INTENT-SUGGESTION.md`](../../../docs/RING2-INTENT-SUGGESTION.md).
That contract adds bounded final-transcript input, provenance, explicit
abstention, and stale-revision refusal around the advisory path below.

The [Rust example](../../../kernel/examples/duplex_intent/main.rs) replays a short voice transcript through the Host. A normal draft and an older voice round already occupy both slots. A partial transcript (“Stop” by default) enters the queue. The final revision replaces it and closes the utterance. A late correction is rejected.

A producer thread posts the revisions and redirect through the [voice mailbox](../../../docs/VOICE.md). The Host step returns one reply per submission, even for the rejected correction. Queue admission and closure of an utterance do not guarantee a committed round.

A trusted fixture redirects only the older voice round. Its receiver rejects both the late text and completion events. The scorer reads the current model request and checks the final indication, utterance, sequence, text, original length and timestamp. The draft and current voice round commit independently. Even a high-scoring `stop` is just text. No prediction can call the gate, cancel work or use a device.

The draft uses `Host::deliver_with_model_text`. It returns the usual start count and a receiver per model round started directly by that delivery. Match the Trigger handle and round ID, keep stepping the Host, and poll each receiver. Reading the latest assistant message from history can return an earlier answer when a new round has no text.

Only a committed, text-only Functions answer of at most 64 KiB is eligible. Deltas followed by one matching completed message yield one answer. An explicit message opening requires a matching completion. Incomplete, conflicting or mixed outputs yield a typed error. A disconnect before a result leaves the round unconfirmed. Neither an error nor a disconnect authorizes a retry. Validate the answer against the task before using it.

## Replay with no weights

From the repository root, with the usual Rust prerequisites available, run these checks.

```sh
cargo test --locked --manifest-path kernel/Cargo.toml --no-default-features --example duplex_intent
cargo run --locked --manifest-path kernel/Cargo.toml --no-default-features --example duplex_intent
python -m unittest discover -s research/duplex/intent
```

The JSON receipt should show `advice` equal to `defer`, two commits, cancelled utterance `[11]` and zero effects. The cancellation is the same with or without weights. The tests use synthetic inputs, a manual clock and recording dependencies. The Rust example needs no Python interpreter, microphone, API key or external service. The Python tests use the standard library.

## Replay a correction

Use `--revisions` with two UTF-8 lines followed by EOF. The first line is a partial transcript. The second is the entire final revision, including any words that remain from the first line. The final can also replace it completely. For example, run this from a shell with `printf`.

```sh
printf '%s\n' 'Wait, stop' 'Wait, stop was a quotation. Please continue.' |
  cargo run --locked --manifest-path kernel/Cargo.toml --no-default-features --example duplex_intent -- --revisions
```

Use `--stdin` for a single final line with the default partial. Either mode accepts an optional weights file before the flag. Each line allows 1–128 Unicode scalar values, LF or CRLF, and an optional final line ending. Missing, blank, extra or oversized lines and control characters are rejected before starting the Host.

**Only a pending query can be revised.** In this replay the older voice round keeps the partial in the queue. On an idle voice slot, an ordinary `query` may start immediately. A subsequent `query_final` with the same utterance ID then receives `Duplicate`. Producers that require a final transcript should keep partials local and submit only `query_final`. Check its receipt and [round outcome](../../../docs/VOICE.md) before treating the turn as complete. The idle-slot regression exercises both sequences.

## Evaluate labelled turns

With calibrated weights (`--threshold` below 1 during training), score a labelled file without running a Host, replay, microphone or API key:

```sh
cargo run --locked --manifest-path kernel/Cargo.toml --no-default-features --example duplex_intent -- intent-linear.bin --evaluate turns.tsv
```

Each non-empty line is `label<TAB>text` with `label` in `stop`, `redirect`, `query`, `none` and 1–128 control-free Unicode scalar values. The file must be UTF-8, at most 8 MiB, contain at least one row and have no blank lines, unknown labels, extra tabs or empty text; malformed rows are rejected, not skipped. The command prints one JSON object:

- `turns`, `labels` and `predictions` (the five columns are `stop`, `redirect`, `query`, `none`, `abstain`);
- `confusion`: true-label rows in `labels` order by prediction columns;
- `correct`: accepted predictions equal to the true label;
- `missed_stops`: true `stop` turns answered with another accepted label;
- `false_interruptions`: true non-`stop` turns answered `stop`;
- `missed_redirects` and `wrong_redirects`: the two redirect error directions;
- `abstentions`: threshold defer or no supported features; `unsupported_turns` is the no-feature subset.

Abstentions are counted separately from missed and false decisions. The default threshold of 1 makes every turn abstain; choose and report a threshold on separate development data before comparing. `demo.tsv` only exercises the file and wiring; its counts are not accuracy evidence. The command makes no model or Host requests and does not measure audio latency.

## Train a small example

[demo.tsv](demo.tsv) has 48 hand-written turns to test the file and inference path. Install the [optional packages](../requirements.txt) in a separate Python environment. The trainer defaults to CPU. Add `--device cuda:0` on a GPU machine. Use a new output filename for each experiment.

```sh
python -m pip install -r research/duplex/requirements.txt
python research/duplex/intent/fit.py research/duplex/intent/demo.tsv intent-linear.bin
python research/duplex/intent/fit.py research/duplex/intent/demo.tsv intent-mlp.bin --mlp
cargo run --locked --manifest-path kernel/Cargo.toml --example duplex_intent -- intent-linear.bin
echo "Wait, explain the diagram instead." | cargo run --locked --manifest-path kernel/Cargo.toml --example duplex_intent -- intent-mlp.bin --stdin
```

The optional second JSON record gives the candidate and softmax score. The default threshold of 1 always defers, including when the softmax rounds to 1. The score needs independent calibration. A turn with no supported features abstains.

A training row is a label, one tab and a complete turn of up to 128 Unicode scalar values. Use all four labels and avoid duplicates after normalization.

| Label | Meaning for the speaking assistant |
| --- | --- |
| `stop` | Stop or pause the current explanation without giving a replacement. |
| `redirect` | Correct the task or give a new direction, including after a request to stop. |
| `query` | Ask a question or request more information. |
| `none` | Acknowledge, quote, encourage continuation or make an unrelated comment. |

[fit.py](fit.py) and [model.rs](../../../kernel/examples/duplex_intent/model.rs) share hashed character 1–4 grams and ASCII word features for short English and Chinese turns. The binary stores a 24-byte `HRTI0001` header with width, hidden size, temperature and threshold, followed by little-endian float32 matrices in input-major order, each followed by its bias. The linear model is 262,184 bytes. The 64-unit ReLU model is 4,195,624 bytes. Both use 16,384 feature buckets. Hash collisions and lost punctuation can change the answer.

## What to evaluate next

Keep subjects, closely related paraphrases and speakers separate across training, development and evaluation. Select thresholds on development data. Count missed stops, false interruptions, wrong redirects and abstentions by language. Include quoted commands, negation, late ASR revisions and simultaneous speech. Measure recognition, queue time, inference and acknowledgement separately. The 100 ms freshness boundary in the replay uses a manual clock. This example does not measure audio latency or establish live duplex accuracy. The demo set only checks the wiring.

To roll back the learned component, omit the weights. The application configuration and default voice handling are unchanged.
