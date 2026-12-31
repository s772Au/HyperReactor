# Model and data baseline

This is the current small-model track for text and speech Ring 2 experiments. It records selection and evidence without checking model binaries or audio into Git.

## Selected artifacts

| role | artifact | license | reason | current evidence |
| --- | --- | --- | --- | --- |
| speech recognition | `openai/whisper-small` | Apache-2.0 | multilingual speech-to-text with a modest footprint and a standard Transformers interface | A 16-sample PolyAI `minds14` `zh-CN` smoke batch ran on a GPUHub RTX 4090D in 4.05 s. Aggregate character error rate was 0.496 after punctuation removal. One 7.77-second sample was close in meaning, while several short 8 kHz μ-law samples were poor. This is a transport and failure-boundary result, not a quality benchmark. |
| text intent baseline | `distilbert/distilbert-base-multilingual-cased` with a frozen encoder and linear head | Apache-2.0 | multilingual encoder that can be deployed beside a local Trigger without a cloud call | Banking77 train/test, 10,003/3,080 rows, 77 classes. Seed 7 reached 0.7679 accuracy and 0.7675 macro-F1. Warm single-query latency was 2.32 ms on a 4090D. |
| intent data | `legacy-datasets/banking77` | CC-BY-4.0 | explicit intent labels and a held-out test split for a first text-only comparison | Used only for the baseline. It does not describe HyperReactor permissions or device effects. |
| speech data | `PolyAI/minds14` `zh-CN` subset | CC-BY-4.0 | licensed multilingual speech with transcription and intent metadata | The 16-sample smoke is still too small for acceptance. A real set needs several speakers, lengths, languages, noise conditions and a normalization policy that distinguishes script variants. |

The public model and dataset identifiers are enough to reproduce downloads. Local caches, classifier heads, raw audio and provider credentials remain outside the repository. Record a revision, SHA-256 and license in an experiment note before sharing a result.

## Integration boundary

The model output is an advisory suggestion. A Program Trigger must attach the source, model revision, timestamp, confidence or abstention, and input revision to a bounded receipt. Host admission, rights, approval, cancellation and emergency stop remain authoritative. Low confidence, stale input or a conflicting revision must produce an abstention or a visible refusal.

The first adapter should accept text or a finalized transcript and return a small intent enum plus confidence. It should not call a device, open a file, mutate a grant, or send a provider request. A later audio adapter can feed it from timestamped ASR segments. Compare this route with a direct LLM Trigger on the same replay and count false interruptions, missed stops, abstentions and latency.

## Next acceptance set

- at least 30 licensed speech samples covering short, long, partial and noisy utterances
- text replays for stop, cancel, revise, approval and ordinary work intents
- held-out accuracy and macro-F1, abstention rate, first-result latency and p95 latency
- stale transcript and revision mismatch tests through the same Host receipt path
- CPU deployment measurement on ARM64 and x86, plus GPU comparison only as an experiment

The current numbers justify an experiment slot. They do not justify automatic execution or a claim of full-duplex quality.

