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

Use `stop`, `redirect`, `query` or `none`. Each request and link needs characters supported by the [feature extractor](fit.py). Use distinct requests and unique final transcripts after normalization. Each final is A, a link and B joined with one space and must fit 128 Unicode scalar values. A reviewer should check that the correction asks for B and that the quotation still asks for A. The checker cannot infer those meanings from the input file.

## Read the result

Each replay starts a fresh recording Host using `--revisions`. A is the queued partial in both runs. Each complete final replaces it. The Host fixture has a separate draft in progress and redirects an older voice round. The checker requires two commits, cancellation of only the older utterance 11, and zero device effects. It counts the accepted advice, including `defer`. A candidate by itself does not count as an answer.

The single JSON result reports `pairs` and three pair counts. `both_correct` means the correction selected B and the quotation selected A. `both_first` and `both_second` count pairs that always selected A or always selected B respectively. Other outcomes can leave all three counts unchanged. Each of `correction` and `quotation` separately reports `correct`, `wrong` and `deferred`.

Malformed suites fail before any Host starts. A failed process, a ten-second timeout per replay or an inconsistent receipt aborts the check without a partial summary. A successful exit means the protocol completed. Inspect the counters to judge the classifier. This fixture measures neither speech recognition nor live response time.
