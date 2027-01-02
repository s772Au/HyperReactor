"""Train frozen Whisper-small compact16/32/48/64 heads on the compact96 ten-label subset.

New seed-replication wave script for seeds 349/350. Data selection, preprocessing,
frozen-feature extraction, MLP structure, optimizer, epochs, batch order, evaluation,
confusion, and head-only latency measurement intentionally mirror
speech_commands_compact96_head.py, speech_commands_compact64_48_head.py, and
speech_commands_compact32_16_head.py. Four MLP hidden widths (16, 32, 48, 64) are
trained sequentially on the same in-memory frozen encoder features extracted once per
run. The primary p95 remains the single 200-repeat post-training train-mode round;
four additional predeclared rounds (5 rounds total) are retained as a sensitivity
diagnostic. The head-only latency is measured immediately after the checkpoint is
saved for each variant, as required by this wave protocol. The head is deliberately
left in post-training train mode (Dropout 0.10 active), identical to the prior waves.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import random
import time
import wave
from pathlib import Path

import torch
from torch import nn
from transformers import WhisperFeatureExtractor, WhisperModel

LABEL_NAMES = ["yes", "no", "up", "down", "left", "right", "on", "off", "stop", "go", "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "bed", "bird", "cat", "dog", "happy", "house", "marvin", "sheila", "tree", "wow", "backward", "forward", "follow", "learn", "visual", "_silence_"]


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def tensor_sha256(value: torch.Tensor) -> str:
    """Hash the exact float32 tensor bytes after copying to CPU."""
    cpu = value.detach().to("cpu").contiguous()
    return hashlib.sha256(cpu.numpy().tobytes()).hexdigest()


def decode_wave(raw: bytes) -> torch.Tensor:
    with wave.open(io.BytesIO(raw), "rb") as w:
        if w.getnchannels() != 1 or w.getsampwidth() != 2 or w.getframerate() != 16000:
            raise ValueError("expected mono PCM16 16kHz WAV")
        data = w.readframes(w.getnframes())
    return torch.frombuffer(bytearray(data), dtype=torch.int16).to(torch.float32).div_(32768.0)


def macro_f1(y_true, y_pred, classes):
    scores = []
    for k in classes:
        tp = sum(a == k and b == k for a, b in zip(y_true, y_pred))
        fp = sum(a != k and b == k for a, b in zip(y_true, y_pred))
        fn = sum(a == k and b != k for a, b in zip(y_true, y_pred))
        p = tp / max(1, tp + fp)
        r = tp / max(1, tp + fn)
        scores.append(2 * p * r / max(1e-12, p + r))
    return sum(scores) / len(scores)


def read_rows(path, selected):
    import pyarrow.parquet as pq
    rows = pq.read_table(path, columns=["audio", "label", "file", "speaker_id"]).to_pylist()
    return [r for r in rows if int(r["label"]) in selected]


def sample_train(rows, selected, seed, max_per_class):
    rng = random.Random(seed)
    out = []
    for label in selected:
        bucket = [r for r in rows if int(r["label"]) == label]
        rng.shuffle(bucket)
        out.extend(bucket[: min(max_per_class, len(bucket))])
    rng.shuffle(out)
    return out


def parse_hiddens(args) -> list[int]:
    if args.hidden:
        values = list(args.hidden)
    else:
        values = [int(x) for x in args.hiddens.split(",") if x.strip()]
    if not values or any(h <= 0 for h in values):
        raise SystemExit("hidden widths must be positive integers")
    if len(set(values)) != len(values):
        raise SystemExit("hidden widths must be unique")
    return values


def measure_p95_ms(head, probe, device: torch.device, warmup: int = 20, repeats: int = 200) -> float:
    """One head-only p95 round: 20 warmup calls, 200 timed calls, CUDA sync after each call."""
    for _ in range(warmup):
        head(probe)
    if device.type == "cuda":
        torch.cuda.synchronize(device)
    values = []
    for _ in range(repeats):
        t = time.perf_counter_ns()
        head(probe)
        if device.type == "cuda":
            torch.cuda.synchronize(device)
        values.append(time.perf_counter_ns() - t)
    values.sort()
    return values[int(0.95 * len(values)) - 1] / 1e6


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--model", required=True)
    p.add_argument("--train-parquet", required=True)
    p.add_argument("--validation-parquet", required=True)
    p.add_argument("--out-dir", type=Path, required=True)
    p.add_argument("--device", default="cuda:0")
    p.add_argument("--seed", type=int, required=True)
    p.add_argument("--epochs", type=int, default=25)
    p.add_argument("--batch", type=int, default=16)
    p.add_argument("--max-per-class", type=int, default=500)
    p.add_argument("--labels", default="0,1,2,3,4,5,6,7,8,9")
    p.add_argument("--hiddens", default="16,32,48,64", help="comma-separated MLP hidden widths trained in sequence on shared features")
    p.add_argument("--hidden", type=int, action="append", default=None, help="optional single/repeated hidden width override for smoke tests")
    p.add_argument("--latency-sensitivity-rounds", type=int, default=5, help="total predeclared head-only latency rounds retained (round 1 is the primary p95); must be >= 1")
    args = p.parse_args()
    if args.latency_sensitivity_rounds < 1:
        raise SystemExit("latency sensitivity rounds must be at least 1")

    hiddens = parse_hiddens(args)
    variants = [f"compact{h}" for h in hiddens]
    for variant in variants:
        vdir = args.out_dir / variant
        if (vdir / "result.json").exists() or (vdir / "result.pt").exists():
            raise SystemExit(f"output exists for {variant}")

    run_started = time.perf_counter()
    selected = [int(x) for x in args.labels.split(",")]
    device = torch.device(args.device)
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    train_path = Path(args.train_parquet)
    val_path = Path(args.validation_parquet)
    train_all = read_rows(train_path, selected)
    val_rows = read_rows(val_path, selected)
    train_rows = sample_train(train_all, selected, args.seed, args.max_per_class)
    if not train_rows or not val_rows:
        raise SystemExit("empty selected subset")
    train_label_counts = {label: sum(int(r["label"]) == label for r in train_all) for label in selected}
    val_label_counts = {label: sum(int(r["label"]) == label for r in val_rows) for label in selected}
    missing_train = [label for label, count in train_label_counts.items() if count == 0]
    missing_val = [label for label, count in val_label_counts.items() if count == 0]
    if missing_train or missing_val:
        raise SystemExit(f"selected labels are missing from source shards: train={missing_train}, validation={missing_val}; refusing a degenerate head")
    train_speakers = {r["speaker_id"] for r in train_rows}
    val_speakers = {r["speaker_id"] for r in val_rows}
    overlap = len(train_speakers & val_speakers)

    extractor = WhisperFeatureExtractor.from_pretrained(args.model, local_files_only=True)
    encoder = WhisperModel.from_pretrained(args.model, local_files_only=True).to(device).eval()
    for q in encoder.parameters():
        q.requires_grad_(False)

    def embed(items):
        out = []
        with torch.inference_mode():
            for i in range(0, len(items), args.batch):
                waves = [decode_wave(item["audio"]["bytes"]).numpy() for item in items[i : i + args.batch]]
                inp = extractor(waves, sampling_rate=16000, return_tensors="pt").input_features.to(device)
                out.append(encoder.encoder(inp).last_hidden_state.mean(1).float())
        return torch.cat(out)

    # Shared in-memory frozen encoder feature cache: extracted exactly once per run, then reused by all four variants.
    tx = embed(train_rows)
    dx = embed(val_rows)
    shared_feature_pipeline_seconds = time.perf_counter() - run_started
    feature_train_sha256 = tensor_sha256(tx)
    feature_validation_sha256 = tensor_sha256(dx)
    classes = sorted(selected)
    index = {c: i for i, c in enumerate(classes)}
    ty = torch.tensor([index[int(r["label"])] for r in train_rows], device=device)
    dy = torch.tensor([index[int(r["label"])] for r in val_rows], device=device)

    train_data_sha256 = sha256(train_path)
    validation_data_sha256 = sha256(val_path)
    data_sha256 = hashlib.sha256((train_data_sha256 + validation_data_sha256).encode()).hexdigest()
    class_names = {str(c): LABEL_NAMES[c] for c in classes}

    for hidden in hiddens:
        variant = f"compact{hidden}"
        vdir = args.out_dir / variant
        vdir.mkdir(parents=True, exist_ok=True)
        # Reset the same seed for each variant so each head is trained as if it had its own compact96-style process.
        random.seed(args.seed)
        torch.manual_seed(args.seed)
        variant_started = time.perf_counter()
        head = nn.Sequential(
            nn.LayerNorm(tx.shape[-1]),
            nn.Linear(tx.shape[-1], hidden),
            nn.GELU(),
            nn.Dropout(0.10),
            nn.Linear(hidden, len(classes)),
        ).to(device)
        optimizer = torch.optim.AdamW(head.parameters(), lr=0.002, weight_decay=0.02)
        for _ in range(args.epochs):
            order = torch.randperm(len(ty), device=device)
            for idx in order.split(64):
                optimizer.zero_grad(set_to_none=True)
                loss = nn.functional.cross_entropy(head(tx[idx]), ty[idx], label_smoothing=0.01)
                loss.backward()
                optimizer.step()
        with torch.inference_mode():
            # compact96/compact64/48/compact32/16 deliberately left the head in its post-training mode; preserve that exactly here.
            logits = head(dx)
            pred = logits.argmax(1).cpu().tolist()
            ytrue = dy.cpu().tolist()
            ypred = [classes[i] for i in pred]
            yactual = [classes[i] for i in ytrue]
            acc = sum(a == b for a, b in zip(yactual, ypred)) / len(yactual)
            f1 = macro_f1(yactual, ypred, classes)
            cm = [[sum(a == r and b == c for a, b in zip(yactual, ypred)) for c in classes] for r in classes]
        # This wave protocol measures head-only latency after the checkpoint is saved for the variant.
        pt_path = vdir / "result.pt"
        torch.save({
            "schema": "hyperreactor.speech-commands-v0.02.whisper-head/1",
            "variant": variant,
            "hidden_units": hidden,
            "seed": args.seed,
            "classes": classes,
            "class_names": class_names,
            "state_dict": head.state_dict(),
        }, pt_path)
        probe = dx[:1]
        with torch.inference_mode():
            # Primary p95: exact legacy protocol (20 warmup + 200 timed calls, single round), measured after save.
            p95 = measure_p95_ms(head, probe, device)
            # Additional predeclared rounds retained only as a robustness sensitivity diagnostic.
            sensitivity_p95s = [p95]
            for _round in range(args.latency_sensitivity_rounds - 1):
                sensitivity_p95s.append(measure_p95_ms(head, probe, device))
            sensitivity_mean_p95 = sum(sensitivity_p95s) / len(sensitivity_p95s)
        train_seconds = time.perf_counter() - variant_started
        payload = {
            "schema": "hyperreactor.speech-commands-v0.02.whisper-head/1",
            "variant": variant,
            "hidden_units": hidden,
            "seed": args.seed,
            "dataset": "Google Speech Commands v0.02 parquet",
            "license": "CC-BY-4.0",
            "source_url": "https://huggingface.co/datasets/google/speech_commands",
            "source_shard_train": train_path.name,
            "source_shard_validation": val_path.name,
            "rows_train_source": len(train_all),
            "rows_train_used": len(train_rows),
            "rows_validation_used": len(val_rows),
            "train_label_counts": {str(k): v for k, v in train_label_counts.items()},
            "validation_label_counts": {str(k): v for k, v in val_label_counts.items()},
            "max_per_class": args.max_per_class,
            "classes": classes,
            "class_names": class_names,
            "accuracy": acc,
            "macro_f1": f1,
            "confusion": cm,
            "p95_ms_head_only_after_frozen_encoder": p95,
            "p95_ms_head_only_sensitivity_rounds": sensitivity_p95s,
            "p95_ms_head_only_sensitivity_rounds_count": len(sensitivity_p95s),
            "p95_ms_head_only_sensitivity_mean": sensitivity_mean_p95,
            "latency_measurement_order": "head_only_p95_measured_after_checkpoint_save_within_the_same_variant",
            "latency_protocol": {
                "primary_metric": "p95_ms_head_only_after_frozen_encoder",
                "primary_rounds": 1,
                "warmup_calls_per_round": 20,
                "timed_repeats_per_round": 200,
                "probe": "dx[:1] float32 [1,768] on cuda:0 from frozen Whisper-small validation features",
                "head_mode": "post-training train mode (Dropout 0.10 active; identical to compact96/compact64/48/compact32/16 scripts)",
                "cuda_synchronize": "after every timed head call",
                "round_p95_definition": "sorted timed values[int(0.95*200)-1]/1e6",
                "sensitivity_rounds_total": len(sensitivity_p95s),
                "sensitivity_first_round_is_primary": True,
                "sensitivity_mean_definition": "arithmetic mean of all predeclared sensitivity rounds; all rounds retained; no exclusions",
                "measured_after_checkpoint_save": True,
            },
            "train_seconds": train_seconds,
            "shared_feature_pipeline_seconds": shared_feature_pipeline_seconds,
            "total_variant_pipeline_seconds": shared_feature_pipeline_seconds + train_seconds,
            "train_seconds_definition": "variant head construction, 25-epoch training, evaluation, checkpoint save, and head-only latency measurement after shared frozen-encoder feature extraction",
            "shared_feature_pipeline_seconds_definition": "shared per-run data read/selection, frozen encoder load, and single frozen-feature extraction pass used by all four variants in this run",
            "feature_cache_shared": True,
            "feature_extraction_passes": 1,
            "feature_dim": int(tx.shape[-1]),
            "frozen_feature_train_sha256": feature_train_sha256,
            "frozen_feature_validation_sha256": feature_validation_sha256,
            "head_parameter_count": sum(param.numel() for param in head.parameters()),
            "epochs": args.epochs,
            "batch": args.batch,
            "device": str(device),
            "train_data_sha256": train_data_sha256,
            "validation_data_sha256": validation_data_sha256,
            "speaker_overlap_count": overlap,
            "warning": "real English short-word audio; original Speech Commands labels retained; no HyperReactor four-label mapping; advisory only",
        }
        payload["checkpoint_sha256"] = sha256(pt_path)
        payload["checkpoint_bytes"] = pt_path.stat().st_size
        payload["data_sha256"] = data_sha256
        (vdir / "result.json").write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print(json.dumps(payload, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    main()
