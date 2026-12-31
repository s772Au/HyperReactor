# Check an external scheduling proposal

The [review_attempts example](../../kernel/examples/review_attempts.rs) lets a person or a model propose the earliest shared time slot. Two local program Triggers check the same pair of calendars. A reviewer decides whether the parent should receive a result.

From the repository root with the locked dependencies available locally, run the following command.

```sh
printf '%s\n' '{"free":[12,20],"first":2}' | cargo run --quiet --offline --locked --no-default-features --features sqlite --manifest-path kernel/Cargo.toml --example review_attempts -- --claim
```

In PowerShell, replace the `printf` command before the pipe with the single-quoted JSON string. The example reads one JSON object from standard input, up to 256 bytes including whitespace. Close the stream after the object.

- `free` contains exactly two integers from 0 through 255. A set bit means the person is free. Slot 0 is the least significant bit.
- `first` is the proposed earliest common slot from 0 through 7. Use an explicit `null` if there is no shared slot.
- Extra fields, missing answers and malformed input fail before the Host starts. A valid proposal produces one JSON line. Check `accepted` even when the process exits successfully.

| Input | Accepted | Reason |
| --- | --- | --- |
| `{"free":[12,20],"first":2}` | Yes | Bit 2 is the only shared bit. |
| `{"free":[12,28],"first":3}` | No | Both are free at slot 3, but slot 2 is earlier. |
| `{"free":[1,2],"first":null}` | Yes | The calendars do not overlap. |
| `{"free":[1,2]}` | Invalid | The proposer omitted the answer. |

Each proposal runs twice, once sequentially and once with overlapping workers. Both schedules cover the same 16 slots of work, eight per method. This is a logical budget. It does not measure processor time, tokens or a speedup.

The scripted parent commits the two masks. The proposed answer stays with the reviewer. One worker scans slots in order and the other intersects the masks. The example checks their completion receipts, the parent's revision and both answers. Only a matching proposal produces a second parent request, carrying the reviewed selection. A rejection omits `first` from the report. A mismatch between schedules fails the run.

This offline example does not call a provider or update a calendar. Without `--claim` it runs the original six scenarios, including cancellation, parent changes and conflicting evidence.

## When a worker publishes before it returns

A worker can put a correct candidate in memory and still fail to finish. Run the two additional cases with the following command.

```sh
cargo test --offline --locked --no-default-features --features sqlite --manifest-path kernel/Cargo.toml --example review_attempts after_publishing
```

Both workers agree on the same answer. In one case the second worker returns an error. In the other it waits until the first worker finishes, then loses its grant. The reviewer checks the program and round receipts, discards the failed or cancelled candidate, and checks the surviving report even though its peer is missing. Neither case sends a selection to the parent.

The example also checks receipt order. The sequential run finishes the first program before starting the second. In the overlapping run both start before either finishes. The checks measure worker lifetimes. They make no claim about simultaneous CPU execution.

# Review a single input after a context edit

The [context policy example](../../kernel/examples/compare_context_policies.rs) plays a synthetic pickup reschedule through the Host. Use the following command to inspect what the scripted model saw after the second correction.

```sh
cargo run --quiet --offline --locked --no-default-features --features sqlite --manifest-path kernel/Cargo.toml --example compare_context_policies -- --input selective repeat
```

The command writes one JSON array to standard output. It is the selected request's `input`, including the current prompt and any tool records. Only the fixed fixture with 32 scan notes runs. The example reads no conversation data, contacts no provider and includes no answer key or policy label in the array. Treat the recorded tool calls as data. The example does not measure provider cache hits.

Choose one policy and one stage after `--input`. The policy is `append` for append-only history, `summary` for a fixed summary or `selective` for a selective edit. The stage selects a request as shown below.

| Stage | Request | What the reader can check |
| --- | --- | --- |
| `before` | Third | The original plan before the first correction arrives |
| `after` | Fourth | The change made during the previous response |
| `repeat` | Fifth | The replacement schedule following a second change |
| `receipts` (selective only) | Fifth | The same change with both edit calls and their results preserved |

Compare `--input selective repeat` with `--input selective receipts`. The first four requests match. In the fourth request the previous edit call and its result surround an assistant message with the superseded pickup location. The `receipts` variant keeps the first six history items, deletes that one message and retains the suffix. The next input should contain two complete call and result pairs, the handling instructions and only the final pickup location. Keeping the earlier receipt costs additional input bytes. The item counts apply to this fixture.

For an independent comparison, give a reader only one array at a time. Ask for the most recent pickup location, the order identifier, the required handling and the entrance. Allow a missing answer. Check the facts in user and assistant messages separately from the pairing of the edit call and its result. In particular, an argument mentioning a fact cannot establish that the edited history preserved it.

The no-argument and `--repeat` reports still compare all three policies for short and long histories. They print aggregate measurements. Unknown or combined options return a usage error before starting a run.

# Inspect a queued question while a draft streams

The [composition example](../../kernel/examples/composable_harness.rs) accepts a second, final question while the inbox is still answering the first one. The Host queues it and starts the next round automatically. The example keeps that request open while the application routes the first reply. A separate draft continues streaming throughout.

From the repository root, run the following command to print the input array that reached the second inbox round.

```sh
cargo run --quiet --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example composable_harness -- --queued-input listener edit
```

Change one argument at a time to compare the four combinations.

| Argument | Choices | What to check |
| --- | --- | --- |
| Reaction | `plain` or `listener` | The listener uses a local program and a model to indicate the first reply, then unloads. Both modes deliver the same question and history. Each run has its own voice timestamp and Host clock. |
| History | `follow` or `edit` | Item 2 contains the first answer “Still drafting.” under `follow`. With `edit` it contains the replacement “The draft is in progress.” |

Count items from 1. In all four runs, items 1 and 3 carry the fixed input. Item 4 includes “Can I send another note?” in the voice event. The example checks that the queued round starts and commits once, then prints its captured input after the draft commits. The timestamps stay in the output.

The model responses are scripted. A recording device receives the simulated Shift key event. The example makes no provider calls and sends no input to a real device. With no arguments it still prints the two original summaries.
