# Next-wave public speech data plan · 2026-12-31

## Candidate order

1. Fluent Speech Commands (FSC) is the preferred feasibility target because it contains real 16 kHz utterances from 97 speakers, 31 intent combinations, and 248 phrasings. The Hugging Face SpeechBrain model card marks the released model metadata CC0-1.0, while Fluent.ai's original page describes the dataset as CC BY-NC-ND 4.0. The exact dataset license must be resolved from the download terms before any GPUHub copy.
2. Speech-MASSIVE provides 12-language spoken SLU with 60 intents and 55 slots under CC-BY-NC-SA-4.0. It is suitable for a multilingual generic specialist, with non-commercial restrictions and limited full-train availability.
3. Google Speech Commands v0.02 and the 15-language derivative are CC-BY-4.0 keyword-spotting resources. They are useful for wake/lexeme robustness and stop-like words, but their single-word labels do not establish conversational intent.

## Training boundary

Preserve source intent labels. Train frozen Whisper-small features with a small head, use independent speakers or official splits, report accuracy, macro-F1, confusion, calibration or abstention, and head-only P95. Do not map action/object/location or MASSIVE intents to HyperReactor stop, redirect, query or none without independently authored mapped examples.

## GPUHub wave

Use one GPU per server for the first smoke, then a declared second-GPU replicate. Record dataset revision and license, SHA-256, Python/PyTorch/CUDA/driver, visible GPU, seed, command, start/end, logs, checkpoint hash, queue digest and cleanup. Keep all weights and raw audio private. Publish only sanitized metrics and provenance.

## Promotion gate

A generic spoken-SLU result remains advisory. Promotion needs independently authored HyperReactor turns covering stop, redirect, query, none, partial and revised transcripts, overlap, echo, interruption and Host receipt replay. The Host retains authority and model output must keep `execution_authorized=false`.

