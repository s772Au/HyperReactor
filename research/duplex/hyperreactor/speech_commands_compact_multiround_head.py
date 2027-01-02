"""Train frozen Whisper-small compact16/32/48/64 heads for prospective multi-round wave seeds 351/352.

Predeclared primary latency for this new prospective wave: per-seed arithmetic
mean of 5 independent post-training train-mode head-only p95 rounds. Each round
runs 20 warmup calls followed by 200 timed calls with CUDA synchronization; the
head remains in post-training train mode (Dropout 0.10 active) and each round is
measured only after that variant's checkpoint has been saved. Round 1's single
round p95 is retained for descriptive disclosure only and is never substituted
for the predeclared 5-round mean primary. All 5 rounds are retained.

The same script also loads an existing compact96 checkpoint and remeasures it
with the exact same measure_p95_ms function, validation probe, and 5-round
protocol on the same node, before training the new variants. Checkpoint bytes
and SHA-256 are verified before loading.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import math
import random
import statistics
import time
import wave
from pathlib import Path

import torch
from torch import nn
from transformers import WhisperFeatureExtractor, WhisperModel

LABEL_NAMES = ["yes", "no", "up", "down", "left", "right", "on", "off", "stop", "go", "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "bed", "bird", "cat", "dog", "happy", "house", "marvin", "sheila", "tree", "wow", "backward", "forward", "follow", "learn", "visual", "_silence_"]

RESULT_SCHEMA = "hyperreactor.speech-commands-v0.02.whisper-head-multiround/1"
CHECKPOINT_SCHEMA = "hyperreactor.speech-commands-v0.02.whisper-head/1"
REFERENCE_SCHEMA = "hyperreactor.speech-commands.compact96-multiround-reference/1"
PROTOCOL_ID = "speech-compact-multiround-5x20warmup-200timed-20270103"
PRIMARY_LATENCY_ROUNDS = 5
WARMUP_CALLS = 20
TIMED_REPEATS = 200
COMPACT96_HIDDEN = 96
COMPACT96_EXPECTED_BYTES = 308361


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


def round_statistics(values) -> dict:
    vals = [float(x) for x in values]
    if not vals or any(not math.isfinite(x) or x <= 0 for x in vals):
        raise ValueError("latency rounds must be finite positive numbers")
    mean = sum(vals) / len(vals)
    std_sample = statistics.stdev(vals) if len(vals) > 1 else 0.0
    std_population = statistics.pstdev(vals)
    vmin = min(vals)
    vmax = max(vals)
    return {
        "count": len(vals),
        "mean": mean,
        "std_dev_sample": std_sample,
        "std_dev_population": std_population,
        "min": vmin,
        "max": vmax,
        "range": vmax - vmin,
        "std_dev_sample_definition": "sample standard deviation (n-1) across the retained rounds; descriptive",
        "std_dev_population_definition": "population standard deviation (n) across the retained rounds; descriptive",
    }


def measure_p95_ms(head, probe, device: torch.device, warmup: int = WARMUP_CALLS, repeats: int = TIMED_REPEATS) -> float:
    """One head-only p95 round: 20 warmup calls, 200 timed calls, CUDA sync."""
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


def make_latency_protocol(measured_after_checkpoint_save: bool, measured_after_checkpoint_load: bool, reference: bool) -> dict:
    return {
        "protocol_id": PROTOCOL_ID,
        "primary_metric": "p95_ms_head_only_5round_mean",
        "primary_rounds": PRIMARY_LATENCY_ROUNDS,
        "rounds_total": PRIMARY_LATENCY_ROUNDS,
        "rounds_all_retained": True,
        "per_seed_primary_definition": "arithmetic mean of all 5 retained per-round p95 values; no exclusions; computed after training/checkpoint save for new variants and after loading the existing checkpoint for the compact96 reference",
        "round_mean_definition": "arithmetic mean of all 5 predeclared rounds",
        "warmup_calls_per_round": WARMUP_CALLS,
        "timed_repeats_per_round": TIMED_REPEATS,
        "probe": "dx[:1] float32 [1,768] on cuda:0 from frozen Whisper-small validation features",
        "head_mode": "post-training train mode (Dropout 0.10 active; identical to compact96/compact64/48/compact32/16)",
        "cuda_synchronize": "after the 20 warmup calls and after every timed head call",
        "round_p95_definition": "sorted timed values[int(0.95*200)-1]/1e6",
        "measured_after_checkpoint_save": bool(measured_after_checkpoint_save),
        "measured_after_checkpoint_load": bool(measured_after_checkpoint_load),
        "reference_remeasurement": bool(reference),
        "predeclared_before_formal_run": True,
        "round1_single_round_is_primary": False,
        "round1_single_round_role": "descriptive comparison/disclosure only; never substituted for the predeclared 5-round mean primary",
        "round1_single_round_field": "p95_ms_head_only_round1_single_round_descriptive_only",
        "std_dev_sample_definition": "sample standard deviation (n-1) across the 5 rounds; descriptive only",
        "std_dev_population_definition": "population standard deviation (n) across the 5 rounds; descriptive only",
    }


def build_head(feature_dim: int, hidden: int, num_classes: int, device: torch.device) -> nn.Sequential:
    return nn.Sequential(
        nn.LayerNorm(feature_dim),
        nn.Linear(feature_dim, hidden),
        nn.GELU(),
        nn.Dropout(0.10),
        nn.Linear(hidden, num_classes),
    ).to(device)


def load_compact96_checkpoint(path: Path, expected_sha256: str, expected_bytes: int, device: torch.device):
    if not path.exists():
        raise SystemExit("compact96 reference checkpoint is missing")
    actual_bytes = path.stat().st_size
    actual_sha = sha256(path)
    if actual_bytes != expected_bytes:
        raise SystemExit(f"compact96 reference checkpoint bytes mismatch: {actual_bytes}")
    if actual_sha != expected_sha256:
        raise SystemExit("compact96 reference checkpoint SHA-256 mismatch")
    try:
        loaded = torch.load(path, map_location="cpu", weights_only=False)
    except TypeError:
        loaded = torch.load(path, map_location="cpu")
    if not isinstance(loaded, dict):
        raise SystemExit("compact96 checkpoint payload is not a dict")
    if loaded.get("schema") != CHECKPOINT_SCHEMA:
        raise SystemExit("compact96 checkpoint schema mismatch")
    if loaded.get("classes") != list(range(10)):
        raise SystemExit("compact96 checkpoint classes mismatch")
    state = loaded.get("state_dict")
    if not isinstance(state, dict):
        raise SystemExit("compact96 checkpoint state_dict missing")
    head = build_head(768, COMPACT96_HIDDEN, 10, device)
    head.load_state_dict(state, strict=True)
    head.train()
    if not head.training:
        raise SystemExit("compact96 head failed to enter train mode")
    return head, loaded, actual_sha, actual_bytes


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
    p.add_argument("--latency-rounds", type=int, default=PRIMARY_LATENCY_ROUNDS, help="must equal the predeclared 5 rounds for this wave")
    p.add_argument("--compact96-checkpoint", type=Path, default=None, help="existing compact96 checkpoint to remeasure with the same 5-round protocol")
    p.add_argument("--compact96-seed", type=int, default=None, help="existing compact96 seed id (181 for gpuhub-a, 182 for gpuhub-b)")
    p.add_argument("--compact96-expected-sha256", default=None)
    p.add_argument("--compact96-expected-bytes", type=int, default=COMPACT96_EXPECTED_BYTES)
    args = p.parse_args()
    if args.latency_rounds != PRIMARY_LATENCY_ROUNDS:
        raise SystemExit(f"this prospective wave predeclares exactly {PRIMARY_LATENCY_ROUNDS} latency rounds")
    if args.compact96_checkpoint is not None:
        if args.compact96_seed is None or not args.compact96_expected_sha256:
            raise SystemExit("compact96 remeasurement requires seed and expected SHA-256")

    hiddens = parse_hiddens(args)
    variants = [f"compact{h}" for h in hiddens]
    for variant in variants:
        vdir = args.out_dir / variant
        if (vdir / "result.json").exists() or (vdir / "result.pt").exists():
            raise SystemExit(f"output exists for {variant}")
    ref_out = args.out_dir / "reference_result.json"
    if ref_out.exists():
        raise SystemExit("reference_result.json output exists")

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

    # Shared in-memory frozen encoder feature cache: extracted exactly once per seed run,
    # then reused by the compact96 reference remeasurement and all four new variants.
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

    args.out_dir.mkdir(parents=True, exist_ok=True)
    reference_measurement_seconds = 0.0
    reference_remeasured = False
    if args.compact96_checkpoint is not None:
        ref_started = time.perf_counter()
        ref_path = args.compact96_checkpoint
        ref_head, ref_loaded, ref_sha, ref_bytes = load_compact96_checkpoint(
            ref_path, args.compact96_expected_sha256, args.compact96_expected_bytes, device
        )
        ref_probe = dx[:1]
        with torch.inference_mode():
            ref_rounds = [measure_p95_ms(ref_head, ref_probe, device) for _ in range(args.latency_rounds)]
        ref_stats = round_statistics(ref_rounds)
        reference_measurement_seconds = time.perf_counter() - ref_started
        ref_payload = {
            "schema": REFERENCE_SCHEMA,
            "variant": "compact96",
            "hidden_units": COMPACT96_HIDDEN,
            "seed": args.compact96_seed,
            "checkpoint_origin": "existing compact96 checkpoint remeasured in this wave with the predeclared 5-round primary latency protocol",
            "checkpoint_sha256": ref_sha,
            "checkpoint_bytes": ref_bytes,
            "checkpoint_schema": ref_loaded.get("schema"),
            "checkpoint_state_dict_parameter_count": sum(param.numel() for param in ref_head.parameters()),
            "checkpoint_loaded_strict": True,
            "head_mode": "post-training train mode (Dropout 0.10 active; loaded checkpoint was already trained outside this wave; head.train() set explicitly)",
            "p95_ms_head_only_rounds": ref_rounds,
            "p95_ms_head_only_rounds_count": len(ref_rounds),
            "p95_ms_head_only_5round_mean": ref_stats["mean"],
            "p95_ms_head_only_primary_metric": "p95_ms_head_only_5round_mean",
            "p95_ms_head_only_round_statistics": ref_stats,
            "p95_ms_head_only_round1_single_round_descriptive_only": ref_rounds[0],
            "p95_ms_head_only_round1_is_primary": False,
            "latency_protocol": make_latency_protocol(False, True, True),
            "latency_protocol_motivation": "prospective multi-round mean p95 primary selected from prior single-round p95 noise; this wave is not a retroactive change to the old A+B rule",
            "latency_measurement_order": "compact96_reference_5rounds_measured_after_loading_checkpoint_before_new_variant_training_using_same_shared_validation_probe",
            "measurement_performed_before_new_variant_training": True,
            "reference_measurement_seconds": reference_measurement_seconds,
            "reference_remeasurement_feature_pass_extra": 0,
            "feature_cache_shared_with_new_variants": True,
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
            "classes": classes,
            "class_names": class_names,
            "max_per_class": args.max_per_class,
            "feature_dim": int(tx.shape[-1]),
            "frozen_feature_validation_sha256": feature_validation_sha256,
            "frozen_feature_train_sha256": feature_train_sha256,
            "train_data_sha256": train_data_sha256,
            "validation_data_sha256": validation_data_sha256,
            "data_sha256": data_sha256,
            "speaker_overlap_count": overlap,
            "warning": "existing compact96 checkpoint remeasured on this node with the same 5-round protocol; accuracy/macro-F1 reported by the aggregate are reused from the existing result.json; advisory only",
        }
        (args.out_dir / "reference_result.json").write_text(
            json.dumps(ref_payload, ensure_ascii=False, indent=2, allow_nan=False) + "\n", encoding="utf-8"
        )
        reference_remeasured = True
        print(json.dumps({k: ref_payload[k] for k in ("schema", "seed", "checkpoint_sha256", "checkpoint_bytes", "p95_ms_head_only_rounds", "p95_ms_head_only_5round_mean")}, ensure_ascii=False, sort_keys=True), flush=True)

    for hidden in hiddens:
        variant = f"compact{hidden}"
        vdir = args.out_dir / variant
        vdir.mkdir(parents=True, exist_ok=True)
        # Reset the same seed for each variant so each head is trained as if it had its own compact96-style process.
        random.seed(args.seed)
        torch.manual_seed(args.seed)
        variant_started = time.perf_counter()
        head = build_head(tx.shape[-1], hidden, len(classes), device)
        head.train()
        optimizer = torch.optim.AdamW(head.parameters(), lr=0.002, weight_decay=0.02)
        for _ in range(args.epochs):
            order = torch.randperm(len(ty), device=device)
            for idx in order.split(64):
                optimizer.zero_grad(set_to_none=True)
                loss = nn.functional.cross_entropy(head(tx[idx]), ty[idx], label_smoothing=0.01)
                loss.backward()
                optimizer.step()
        with torch.inference_mode():
            # compact96/compact64/48/compact32/16 deliberately left the head in its post-training train mode; preserve that exactly here.
            logits = head(dx)
            pred = logits.argmax(1).cpu().tolist()
            ytrue = dy.cpu().tolist()
            ypred = [classes[i] for i in pred]
            yactual = [classes[i] for i in ytrue]
            acc = sum(a == b for a, b in zip(yactual, ypred)) / len(yactual)
            f1 = macro_f1(yactual, ypred, classes)
            cm = [[sum(a == r and b == c for a, b in zip(yactual, ypred)) for c in classes] for r in classes]
        # This wave protocol measures the 5 predeclared head-only latency rounds after the checkpoint is saved.
        pt_path = vdir / "result.pt"
        torch.save({
            "schema": CHECKPOINT_SCHEMA,
            "variant": variant,
            "hidden_units": hidden,
            "seed": args.seed,
            "classes": classes,
            "class_names": class_names,
            "state_dict": head.state_dict(),
        }, pt_path)
        if not head.training:
            raise SystemExit("head unexpectedly left train mode before latency measurement")
        probe = dx[:1]
        latency_started = time.perf_counter()
        with torch.inference_mode():
            rounds = [measure_p95_ms(head, probe, device) for _ in range(args.latency_rounds)]
        latency_measurement_seconds = time.perf_counter() - latency_started
        stats = round_statistics(rounds)
        train_seconds = time.perf_counter() - variant_started
        payload = {
            "schema": RESULT_SCHEMA,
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
            "p95_ms_head_only_rounds": rounds,
            "p95_ms_head_only_rounds_count": len(rounds),
            "p95_ms_head_only_5round_mean": stats["mean"],
            "p95_ms_head_only_primary_metric": "p95_ms_head_only_5round_mean",
            "p95_ms_head_only_round_statistics": stats,
            "p95_ms_head_only_round1_single_round_descriptive_only": rounds[0],
            "p95_ms_head_only_round1_is_primary": False,
            "latency_protocol": make_latency_protocol(True, False, False),
            "latency_protocol_motivation": "prospective multi-round mean p95 primary selected from prior single-round p95 noise; this wave is not a retroactive change to the old A+B rule",
            "latency_measurement_order": "head_only_p95_5rounds_measured_after_checkpoint_save_within_the_same_variant",
            "latency_measurement_seconds": latency_measurement_seconds,
            "head_training_mode_at_latency": "train",
            "reference_remeasured_before_this_variant": reference_remeasured,
            "train_seconds": train_seconds,
            "shared_feature_pipeline_seconds": shared_feature_pipeline_seconds,
            "reference_measurement_seconds": reference_measurement_seconds,
            "total_variant_pipeline_seconds": shared_feature_pipeline_seconds + train_seconds,
            "train_seconds_definition": "variant head construction, 25-epoch training, evaluation, checkpoint save, and 5-round head-only latency measurement after shared frozen-encoder feature extraction",
            "shared_feature_pipeline_seconds_definition": "shared per-run data read/selection, frozen encoder load, and single frozen-feature extraction pass used by the compact96 reference remeasurement and all four variants in this run",
            "total_variant_pipeline_seconds_definition": "shared_feature_pipeline_seconds + train_seconds; excludes the one-time compact96 reference remeasurement recorded separately as reference_measurement_seconds",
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
            "data_sha256": data_sha256,
            "speaker_overlap_count": overlap,
            "warning": "real English short-word audio; original Speech Commands labels retained; no HyperReactor four-label mapping; prospective multi-round latency protocol; advisory only",
        }
        payload["checkpoint_schema"] = CHECKPOINT_SCHEMA
        payload["checkpoint_sha256"] = sha256(pt_path)
        payload["checkpoint_bytes"] = pt_path.stat().st_size
        (vdir / "result.json").write_text(
            json.dumps(payload, ensure_ascii=False, indent=2, allow_nan=False) + "\n", encoding="utf-8"
        )
        print(json.dumps(payload, ensure_ascii=False, sort_keys=True, allow_nan=False), flush=True)


if __name__ == "__main__":
    main()
