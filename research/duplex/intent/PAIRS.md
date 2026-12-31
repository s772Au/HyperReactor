# Does a pending revision change the advice for the right reason?

Use [pairs.py](pairs.py) to check a local [duplex_intent](../../../kernel/examples/duplex_intent/main.rs) executable. One listener says “Please stop talking.” Then the listener either changes their mind or quotes another person's request. Both final transcripts end in exactly the same words, “Keep going as before.” An answer based only on the last phrase will fail the quotation.

## Run the four example pairs

Run these commands from the repository root with Python 3.10 or newer. The paths assume Cargo's default target directory. On Windows use the executable with the `.exe` extension.

```sh
cargo build --locked --offline --no-default-features --manifest-path kernel/Cargo.toml --example duplex_intent
d=research/duplex/intent
python3 -B -m unittest discover -s "$d"
python3 "$d/pairs.py" kernel/target/debug/examples/duplex_intent "$d/pairs.tsv"
```

The first argument names a trusted local executable that you built. The supplied [pairs.tsv](pairs.tsv) is a wiring check. Without weights all eight replays should defer. To check an existing [local classifier](README.md#train-a-small-example), add `--weights intent-linear.bin`. A threshold of 1 also defers every turn, even with a confident candidate. Choose any lower threshold on separate development data.

## Wait for a decision after both requests

The listener might say “Please stop talking. Keep going as before.” before explaining which request counts. Replay [tail.tsv](tail.tsv) with the same four request pairs and new endings.

```sh
python3 "$d/pairs.py" kernel/target/debug/examples/duplex_intent "$d/tail.tsv" --link-last
```

Both runs queue the exact same two requests as one partial transcript. Only the final transcript adds “I take back the first request.” or “That second request was just a quote.” The first ending selects B, the second selects A. Without weights expect all eight replays to defer again. Keep the two reports separate since the position and wording of the links both change.

## Write a pair

Use UTF-8 with six tab-separated fields per row, no header or empty lines. The suite accepts 1 to 64 pairs and at most 64 KiB. Each row supplies two different labels, two requests and two alternative spoken links, in the order below.

| Column | Example |
| --- | --- |
| 1. First intent | `stop` |
| 2. Second intent | `none` |
| 3. First request A | Please stop talking. |
| 4. Correction link | Actually I changed my mind. |
| 5. Quotation link | The next sentence is only a quote. |
| 6. Second request B | Keep going as before. |

Use `stop`, `redirect`, `query` or `none`. Each request and link needs characters supported by the [feature extractor](fit.py). Use distinct requests and unique final transcripts after normalization. Keep the same six columns in either mode. Write links for the selected position. The checker joins the parts with one space and limits each final to 128 Unicode scalar values.

| Mode | Queued partial | Final |
| --- | --- | --- |
| Default | A | A link B |
| `--link-last` | A B | A B link |

A reviewer should check that the correction asks for B and that the quotation still asks for A. The checker cannot infer those meanings from the input file.

## Read the result

Each replay starts a fresh recording Host using `--revisions`. Each complete final replaces the queued partial. The Host fixture has a separate draft in progress and redirects an older voice round. The checker requires two commits, cancellation of only the older utterance 11, and zero device effects. It counts the accepted advice, including `defer`. A candidate by itself does not count as an answer.

The single JSON result reports `pairs` and three pair counts. `both_correct` means the correction selected B and the quotation selected A. `both_first` and `both_second` count pairs that always selected A or always selected B respectively. Other outcomes can leave all three counts unchanged. Each of `correction` and `quotation` separately reports `correct`, `wrong` and `deferred`.

Malformed suites fail before any Host starts. A failed process, a ten-second timeout per replay or an inconsistent receipt aborts the check without a partial summary. A successful exit means the protocol completed. Inspect the counters to judge the classifier. This fixture measures neither speech recognition nor live response time.
