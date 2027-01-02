"""Evaluation-only same-hardware head-only latency remeasurement for six existing
Speech Commands frozen Whisper-small MLP heads (compact96 seeds 181/182 and
compact64/compact48 seeds 345/346).

This script runs on a GPUHub node and never trains, never saves checkpoints,
and never modifies inputs. It:

1. Verifies each existing checkpoint's SHA-256 and byte size against the
   runner-supplied expected values, loads its state_dict strictly into the
   architecture used by the original training scripts, and records head
   metadata (schema/variant/seed/classes/shapes/parameter count).
2. Re-extracts the frozen Whisper-small validation features (614 rows, labels
   0..9, encoder mean-pooled last_hidden_state, batch=16 matching the compact96
   default) from the exact compact96-derived validation parquet and the same
   local Whisper-small encoder.
3. Recomputes validation accuracy and macro-F1 for all six heads in eval mode
   (deterministic) and in the recorded post-training train mode (Dropout active,
   seeded repeats), reporting differences vs the recorded training results.
4. Measures head-only latency with the exact original compact96 protocol:
   head left in post-training train mode (the original scripts never called
   .eval() before evaluation/timing; Dropout 0.10 is active), probe=dx[:1]
   float32 [1,768] on cuda:0, inside torch.inference_mode(): 20 warmup calls
   (no per-call sync), one cuda synchronize, then 200 timed calls each wrapped
   by time.perf_counter_ns() and followed by torch.cuda.synchronize(); round
   p95 = sorted_values[int(0.95*len(values))-1]/1e6.
   Predeclared repeat design: 5 independent rounds per head, round-robin over
   all six heads in a fixed order, all rounds retained; per-head p95 is the
   arithmetic mean of the 5 round p95 values (first-round p95 also reported for
   direct single-series comparison). Secondary diagnostics only: the same
   protocol with heads in eval mode (Dropout off).
"""
from __future__ import annotations

import argparse
import gc
import hashlib
import io
import json
import math
import os
import platform
import statistics
import subprocess
import time
import wave
from pathlib import Path

import numpy as np
import pyarrow
import pyarrow.parquet as pq
import torch
from torch import nn
import transformers
from transformers import WhisperFeatureExtractor, WhisperModel

LABEL_NAMES = [
    "yes", "no", "up", "down", "left", "right", "on", "off", "stop", "go",
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight",
    "nine", "bed", "bird", "cat", "dog", "happy", "house", "marvin", "sheila",
    "tree", "wow", "backward", "forward", "follow", "learn", "visual",
    "_silence_",
]
BOOTSTRAP_SEED = 20270102
BOOTSTRAP_N = 2000
ACC_TRAIN_REPEATS = 5
TRAIN_MODE_ACC_SEED_BASE = 20270102


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def tensor_sha256(value: torch.Tensor) -> str:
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


def read_rows(path: Path, selected: set[int]):
    rows = pq.read_table(path, columns=["audio", "label", "file", "speaker_id"]).to_pylist()
    return [r for r in rows if int(r["label"]) in selected]


def build_head(hidden: int, feature_dim: int = 768, num_classes: int = 10) -> nn.Module:
    return nn.Sequential(
        nn.LayerNorm(feature_dim),
        nn.Linear(feature_dim, hidden),
        nn.GELU(),
        nn.Dropout(0.10),
        nn.Linear(hidden, num_classes),
    )


def gpu_snapshot() -> dict:
    fields = [
        "name", "driver_version", "memory_total", "memory_used",
        "utilization_gpu", "utilization_memory", "pstate", "temperature_gpu",
        "clock_sm_current", "clock_memory_current", "clock_sm_max",
        "clock_memory_max", "power_draw", "power_limit",
    ]
    query = (
        "name,driver_version,memory.total,memory.used,utilization.gpu,"
        "utilization.memory,pstate,temperature.gpu,clocks.current.sm,"
        "clocks.current.memory,clocks.max.sm,clocks.max.memory,power.draw,power.limit"
    )
    cmd = ["nvidia-smi", "-i", "0", "--query-gpu=" + query, "--format=csv,noheader"]
    try:
        text = subprocess.check_output(cmd, text=True, timeout=15, stderr=subprocess.STDOUT).strip()
        line = text.splitlines()[0] if text else ""
        values = [v.strip() for v in line.split(",")]
        out = {"query_ok": len(values) == len(fields)}
        if out["query_ok"]:
            out.update(dict(zip(fields, values)))
        else:
            out["raw"] = text[:500]
        return out
    except Exception as exc:
        return {"query_ok": False, "error_type": type(exc).__name__}


def environment_info(device: torch.device) -> dict:
    info = {
        "python": platform.python_version(),
        "platform_system": platform.system(),
        "platform_release": platform.release(),
        "torch": torch.__version__,
        "torch_cuda_build": torch.version.cuda,
        "cuda_available": bool(torch.cuda.is_available()),
        "cuda_device_count": int(torch.cuda.device_count()) if torch.cuda.is_available() else 0,
        "transformers": transformers.__version__,
        "pyarrow": pyarrow.__version__,
        "numpy": np.__version__,
        "cpu_count": os.cpu_count(),
        "torch_num_threads": int(torch.get_num_threads()),
        "torch_num_interop_threads": int(torch.get_num_interop_threads()),
        "env": {
            key: os.environ.get(key)
            for key in (
                "CUDA_VISIBLE_DEVICES", "OMP_NUM_THREADS", "MKL_NUM_THREADS",
                "HF_HUB_OFFLINE", "TRANSFORMERS_OFFLINE",
            )
        },
    }
    if device.type == "cuda" and torch.cuda.is_available():
        props = torch.cuda.get_device_properties(0)
        info.update({
            "cuda_device_name": torch.cuda.get_device_name(0),
            "cuda_device_capability": f"{props.major}.{props.minor}",
            "cuda_device_total_memory_bytes": int(props.total_memory),
            "cuda_device_total_memory_gib": round(float(props.total_memory) / (1024 ** 3), 3),
            "cuda_device_multi_processor_count": int(props.multi_processor_count),
        })
    return info


def extract_features(rows, extractor, encoder, device, batch_size: int) -> torch.Tensor:
    outs = []
    with torch.inference_mode():
        for i in range(0, len(rows), batch_size):
            batch_rows = rows[i : i + batch_size]
            waves = [decode_wave(item["audio"]["bytes"]).numpy() for item in batch_rows]
            inp = extractor(waves, sampling_rate=16000, return_tensors="pt").input_features.to(device)
            outs.append(encoder.encoder(inp).last_hidden_state.mean(1).float())
    return torch.cat(outs)


def bootstrap_mean_ci_ms(values, n_boot: int = BOOTSTRAP_N, seed: int = BOOTSTRAP_SEED):
    arr = np.asarray(values, dtype=np.float64)
    if len(arr) == 0:
        return None
    rng = np.random.default_rng(seed)
    idx = rng.integers(0, len(arr), size=(n_boot, len(arr)))
    means = arr[idx].mean(axis=1)
    lo, hi = np.quantile(means, [0.025, 0.975])
    return [float(lo), float(hi)]


def bootstrap_p95_ci_ms(samples_ms, n_boot: int = BOOTSTRAP_N, seed: int = BOOTSTRAP_SEED):
    arr = np.sort(np.asarray(samples_ms, dtype=np.float64))
    n = len(arr)
    if n == 0:
        return None
    idx = int(0.95 * n) - 1
    rng = np.random.default_rng(seed)
    boot = rng.integers(0, n, size=(n_boot, n))
    vals = arr[boot]
    vals.sort(axis=1)
    p95s = vals[:, idx]
    lo, hi = np.quantile(p95s, [0.025, 0.975])
    return [float(lo), float(hi)]


def summarize_latency(round_p95_ms, round_samples_ns, warmup: int, repeats: int, rounds: int) -> dict:
    round_p95 = [float(x) for x in round_p95_ms]
    pooled_ms = sorted(float(ns) / 1e6 for ns_list in round_samples_ns for ns in ns_list)
    n = len(pooled_ms)

    def sample_q(q: float) -> float:
        return pooled_ms[max(0, int(q * n) - 1)]

    mean_p95 = statistics.fmean(round_p95)
    stdev = statistics.stdev(round_p95) if len(round_p95) > 1 else 0.0
    return {
        "round_p95_ms": round_p95,
        "p95_ms": mean_p95,
        "first_round_p95_ms": round_p95[0],
        "round_p95_median_ms": statistics.median(round_p95),
        "round_p95_min_ms": min(round_p95),
        "round_p95_max_ms": max(round_p95),
        "round_p95_stdev_ms": stdev,
        "round_p95_cv": (stdev / mean_p95) if mean_p95 > 0 else None,
        "p95_round_bootstrap_95ci_ms": bootstrap_mean_ci_ms(round_p95),
        "pooled_sample_p95_ms": sample_q(0.95),
        "pooled_sample_p95_bootstrap_95ci_ms": bootstrap_p95_ci_ms(pooled_ms),
        "pooled_sample_summary_ms": {
            "count": n,
            "min": pooled_ms[0],
            "p50": sample_q(0.50),
            "p90": sample_q(0.90),
            "p95": sample_q(0.95),
            "p99": sample_q(0.99),
            "max": pooled_ms[-1],
        },
        "n_rounds": len(round_p95),
        "warmup_calls_per_round": warmup,
        "timed_repeats_per_round": repeats,
        "expected_rounds": rounds,
        "p95_index_formula": "sorted_round_values[int(0.95*len(values))-1]/1e6; head p95 = arithmetic mean over all rounds",
    }


def measure_round(head: nn.Module, probe: torch.Tensor, device: torch.device, warmup: int, repeats: int):
    # Exact original compact96 timing loop: warmup without per-call sync, one sync, then timed calls with sync each.
    for _ in range(warmup):
        head(probe)
    if device.type == "cuda":
        torch.cuda.synchronize(device)
    values = []
    for _ in range(repeats):
        t0 = time.perf_counter_ns()
        head(probe)
        if device.type == "cuda":
            torch.cuda.synchronize(device)
        values.append(time.perf_counter_ns() - t0)
    ordered = sorted(values)
    p95 = ordered[int(0.95 * len(ordered)) - 1] / 1e6
    return p95, values


def compute_metrics(logits: torch.Tensor, y_true_idx: list[int], classes: list[int]):
    pred_idx = logits.argmax(1).cpu().tolist()
    y_pred = [classes[i] for i in pred_idx]
    y_true = [classes[i] for i in y_true_idx]
    accuracy = sum(a == b for a, b in zip(y_true, y_pred)) / len(y_true)
    f1 = macro_f1(y_true, y_pred, classes)
    confusion = [
        [sum(a == r and b == c for a, b in zip(y_true, y_pred)) for c in classes]
        for r in classes
    ]
    return accuracy, f1, confusion


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--validation-parquet", type=Path, required=True)
    parser.add_argument("--checkpoint-manifest", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--device", default="cuda:0")
    parser.add_argument("--node-label", required=True)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--warmup", type=int, default=20)
    parser.add_argument("--repeats", type=int, default=200)
    parser.add_argument("--feature-batch", type=int, default=16)
    parser.add_argument("--compare-feature-batch", type=int, default=8)
    args = parser.parse_args()

    if args.rounds < 1 or args.warmup < 0 or args.repeats < 1 or args.feature_batch < 1:
        raise SystemExit("invalid measurement parameters")
    started_at = time.time()
    started = time.perf_counter()
    stages = {}
    device = torch.device(args.device)
    if device.type == "cuda" and not torch.cuda.is_available():
        raise SystemExit("CUDA device requested but CUDA is unavailable")
    if device.type == "cuda":
        torch.cuda.init()
        torch.cuda.synchronize(device)

    manifest = json.loads(args.checkpoint_manifest.read_text(encoding="utf-8"))
    specs = manifest["heads"]
    order = manifest["order"]
    if len(specs) != 6 or len({s["key"] for s in specs}) != 6:
        raise SystemExit("expected exactly six distinct heads in manifest")
    if sorted(order) != sorted(s["key"] for s in specs):
        raise SystemExit("head order does not match manifest heads")
    validation_ref = manifest["validation_reference"]
    model_ref = manifest["model_files"]
    expected_classes = list(validation_ref["classes"])

    print(f"[eval] node={args.node_label} torch={torch.__version__} cuda_build={torch.version.cuda} "
          f"torch_cuda_available={torch.cuda.is_available()} device={device}", flush=True)

    # Verify model and validation input provenance.
    model_hashes = {}
    model_checks = {}
    for name, expected in model_ref.items():
        fp = args.model / name
        actual = sha256_file(fp)
        model_hashes[name] = actual
        model_checks[name] = {
            "expected_sha256": expected,
            "actual_sha256": actual,
            "bytes": fp.stat().st_size,
            "matches": actual == expected,
        }
    if not all(item["matches"] for item in model_checks.values()):
        raise SystemExit("uploaded Whisper-small model file hash mismatch")
    validation_sha = sha256_file(args.validation_parquet)
    validation_sha_ok = validation_sha == validation_ref["sha256"]
    if not validation_sha_ok:
        raise SystemExit("uploaded validation parquet hash mismatch")
    print(f"[eval] model_files_verified={len(model_checks)} validation_sha256={validation_sha[:16]}...", flush=True)

    # Verify and load all six existing checkpoints (CPU load; strict state_dict check).
    t_stage = time.perf_counter()
    heads_cpu = {}
    head_meta = {}
    for spec in specs:
        key = spec["key"]
        path = args.checkpoint_manifest.parent / spec["checkpoint_file"]
        actual_bytes = path.stat().st_size
        actual_sha = sha256_file(path)
        sha_ok = actual_sha == spec["checkpoint_sha256"]
        bytes_ok = actual_bytes == int(spec["checkpoint_bytes"])
        if not (sha_ok and bytes_ok):
            raise SystemExit(f"checkpoint hash/bytes mismatch for {key}")
        payload = torch.load(path, map_location="cpu")
        if not isinstance(payload, dict) or "state_dict" not in payload:
            raise SystemExit(f"unexpected checkpoint payload for {key}")
        state_dict = payload["state_dict"]
        classes = list(spec["classes"])
        hidden = int(spec["hidden_units"])
        if classes != expected_classes:
            raise SystemExit(f"class list mismatch for {key}")
        head = build_head(hidden, feature_dim=768, num_classes=len(classes))
        expected_shapes = {name: list(t.shape) for name, t in head.state_dict().items()}
        actual_shapes = {name: list(t.shape) for name, t in state_dict.items()}
        if actual_shapes != expected_shapes:
            raise SystemExit(f"state_dict shapes mismatch for {key}")
        if payload.get("classes") != classes:
            raise SystemExit(f"checkpoint classes mismatch for {key}")
        class_names = payload.get("class_names")
        expected_names = {str(c): LABEL_NAMES[c] for c in classes}
        if class_names != expected_names:
            raise SystemExit(f"checkpoint class_names mismatch for {key}")
        payload_variant = payload.get("variant")
        payload_hidden = payload.get("hidden_units")
        payload_seed = payload.get("seed")
        variant_ok = payload_variant is None or payload_variant == spec["architecture"]
        hidden_ok = payload_hidden is None or int(payload_hidden) == hidden
        seed_ok = payload_seed is None or int(payload_seed) == int(spec["seed"])
        if not (variant_ok and hidden_ok and seed_ok):
            raise SystemExit(f"checkpoint metadata mismatch for {key}")
        head.load_state_dict(state_dict, strict=True)
        heads_cpu[key] = head
        param_count = sum(p.numel() for p in head.parameters())
        head_meta[key] = {
            "architecture": spec["architecture"],
            "hidden_units": hidden,
            "seed": int(spec["seed"]),
            "published_node": spec.get("published_node"),
            "checkpoint_filename": spec["checkpoint_file"],
            "checkpoint_sha256_expected": spec["checkpoint_sha256"],
            "checkpoint_sha256_actual": actual_sha,
            "checkpoint_bytes_expected": int(spec["checkpoint_bytes"]),
            "checkpoint_bytes_actual": int(actual_bytes),
            "checkpoint_sha256_matches": sha_ok,
            "checkpoint_bytes_matches": bytes_ok,
            "schema": payload.get("schema"),
            "variant_field": payload_variant,
            "hidden_units_field": payload_hidden,
            "seed_field": payload_seed,
            "variant_field_matches_or_absent": variant_ok,
            "hidden_units_field_matches_or_absent": hidden_ok,
            "seed_field_matches_or_absent": seed_ok,
            "classes": classes,
            "class_names_verified": True,
            "state_dict_keys": list(state_dict.keys()),
            "state_dict_shapes": actual_shapes,
            "state_dict_dtypes": {name: str(t.dtype) for name, t in state_dict.items()},
            "parameter_count": int(param_count),
            "load_strict_ok": True,
            "initial_module_training_flag": bool(head.training),
        }
        print(f"[eval] verified checkpoint {key} sha256={actual_sha[:16]}... bytes={actual_bytes} params={param_count}", flush=True)
    stages["checkpoint_load_seconds"] = time.perf_counter() - t_stage

    # Re-extract frozen Whisper-small validation features (same flow as original scripts).
    t_stage = time.perf_counter()
    rows = read_rows(args.validation_parquet, set(expected_classes))
    if len(rows) != int(validation_ref["rows"]):
        raise SystemExit(f"validation row count mismatch: {len(rows)}")
    label_counts = {str(k): sum(int(r["label"]) == k for r in rows) for k in expected_classes}
    if label_counts != validation_ref["label_counts"]:
        raise SystemExit("validation label counts mismatch")
    extractor = WhisperFeatureExtractor.from_pretrained(str(args.model), local_files_only=True)
    encoder = WhisperModel.from_pretrained(str(args.model), local_files_only=True).to(device).eval()
    for param in encoder.parameters():
        param.requires_grad_(False)
    t_extract = time.perf_counter()
    dx = extract_features(rows, extractor, encoder, device, args.feature_batch)
    feature_extract_seconds = time.perf_counter() - t_extract
    feature_sha = tensor_sha256(dx)
    probe = dx[:1].contiguous()
    probe_sha = tensor_sha256(probe)
    alt = None
    if args.compare_feature_batch and int(args.compare_feature_batch) != int(args.feature_batch):
        dx_alt = extract_features(rows, extractor, encoder, device, int(args.compare_feature_batch))
        alt = {
            "batch": int(args.compare_feature_batch),
            "shape": list(dx_alt.shape),
            "dtype": str(dx_alt.dtype),
            "feature_sha256": tensor_sha256(dx_alt),
            "probe_sha256": tensor_sha256(dx_alt[:1].contiguous()),
            "matches_training_wave_reference_validation_feature_sha256": tensor_sha256(dx_alt) == validation_ref.get("training_wave_reference_feature_sha256"),
            "identical_to_primary_features": bool(torch.equal(dx_alt, dx)),
        }
        del dx_alt
    validation_features = {
        "rows": len(rows),
        "label_counts": label_counts,
        "classes": expected_classes,
        "encoder": "openai/whisper-small frozen encoder; encoder(input_features).last_hidden_state.mean(1).float()",
        "feature_batch": int(args.feature_batch),
        "feature_dim": int(dx.shape[-1]),
        "shape": list(dx.shape),
        "dtype": str(dx.dtype),
        "device": str(dx.device),
        "all_finite": bool(torch.isfinite(dx).all().item()),
        "feature_sha256": feature_sha,
        "probe_shape": list(probe.shape),
        "probe_dtype": str(probe.dtype),
        "probe_device": str(probe.device),
        "probe_sha256": probe_sha,
        "training_wave_reference_validation_feature_sha256": validation_ref.get("training_wave_reference_feature_sha256"),
        "primary_matches_training_wave_reference_validation_feature_sha256": feature_sha == validation_ref.get("training_wave_reference_feature_sha256"),
        "compare_batch": alt,
        "validation_parquet_sha256": validation_sha,
        "validation_parquet_sha256_matches": validation_sha_ok,
        "feature_extraction_seconds": feature_extract_seconds,
    }
    del encoder, extractor
    gc.collect()
    if device.type == "cuda":
        torch.cuda.empty_cache()
        torch.cuda.synchronize(device)
    stages["feature_extraction_seconds"] = time.perf_counter() - t_stage
    print(f"[eval] features rows={len(rows)} shape={list(dx.shape)} sha256={feature_sha[:16]}... probe_sha256={probe_sha[:16]}...", flush=True)

    # Move heads to device; verify strict loading on device.
    t_stage = time.perf_counter()
    head_map = {}
    for spec in specs:
        key = spec["key"]
        head = heads_cpu[key].to(device)
        head_map[key] = head
    del heads_cpu
    y_true_idx = [expected_classes.index(int(r["label"])) for r in rows]
    stages["heads_to_device_seconds"] = time.perf_counter() - t_stage

    # Accuracy recompute: eval mode (deterministic) + post-training train mode repeats (Dropout active).
    t_stage = time.perf_counter()
    accuracy_results = {}
    for spec in specs:
        key = spec["key"]
        classes = list(spec["classes"])
        head = head_map[key]
        head.eval()
        eval_training_flag = bool(head.training)
        with torch.inference_mode():
            logits_eval = head(dx)
        acc_eval, f1_eval, cm_eval = compute_metrics(logits_eval, y_true_idx, classes)
        head.train()
        train_training_flag = bool(head.training)
        train_repeats = []
        for rep in range(ACC_TRAIN_REPEATS):
            seed = TRAIN_MODE_ACC_SEED_BASE + rep
            torch.manual_seed(seed)
            if device.type == "cuda":
                torch.cuda.manual_seed_all(seed)
            with torch.inference_mode():
                logits_train = head(dx)
            acc_tr, f1_tr, _ = compute_metrics(logits_train, y_true_idx, classes)
            train_repeats.append({
                "repeat_index": rep,
                "seed": seed,
                "accuracy": acc_tr,
                "macro_f1": f1_tr,
            })
        acc_tr_mean = statistics.fmean([x["accuracy"] for x in train_repeats])
        f1_tr_mean = statistics.fmean([x["macro_f1"] for x in train_repeats])
        recorded = spec["recorded"]
        accuracy_results[key] = {
            "head_mode_during_eval_mode": "eval" if not eval_training_flag else "train_unexpected",
            "head_mode_during_post_training_mode": "train" if train_training_flag else "eval_unexpected",
            "eval_mode_accuracy": acc_eval,
            "eval_mode_macro_f1": f1_eval,
            "eval_mode_confusion": cm_eval,
            "post_training_mode_accuracy_repeats": [x["accuracy"] for x in train_repeats],
            "post_training_mode_macro_f1_repeats": [x["macro_f1"] for x in train_repeats],
            "post_training_mode_accuracy_mean": acc_tr_mean,
            "post_training_mode_macro_f1_mean": f1_tr_mean,
            "post_training_mode_accuracy_min": min(x["accuracy"] for x in train_repeats),
            "post_training_mode_accuracy_max": max(x["accuracy"] for x in train_repeats),
            "post_training_mode_repeat_details": train_repeats,
            "recorded_accuracy": recorded["accuracy"],
            "recorded_macro_f1": recorded["macro_f1"],
            "delta_eval_mode_minus_recorded_accuracy": acc_eval - recorded["accuracy"],
            "delta_eval_mode_minus_recorded_macro_f1": f1_eval - recorded["macro_f1"],
            "delta_train_mode_mean_minus_recorded_accuracy": acc_tr_mean - recorded["accuracy"],
            "delta_train_mode_mean_minus_recorded_macro_f1": f1_tr_mean - recorded["macro_f1"],
            "recorded_accuracy_equals_eval_mode": abs(acc_eval - recorded["accuracy"]) < 1e-12,
            "recorded_macro_f1_equals_eval_mode": abs(f1_eval - recorded["macro_f1"]) < 1e-12,
            "recorded_accuracy_within_train_mode_repeat_range": min(x["accuracy"] for x in train_repeats) <= recorded["accuracy"] <= max(x["accuracy"] for x in train_repeats),
            "note": "Original training scripts evaluated and timed the head without calling .eval(), so recorded result.json accuracy/macro-F1 is one Dropout-active post-training realization; eval-mode values here are deterministic with Dropout off.",
        }
        print(f"[eval] accuracy {key}: eval_mode={acc_eval:.6f} train_mode_mean={acc_tr_mean:.6f} recorded={recorded['accuracy']:.6f}", flush=True)
    stages["accuracy_recompute_seconds"] = time.perf_counter() - t_stage

    # Telemetry immediately before latency measurement.
    telemetry = {
        "before_feature_extraction": gpu_snapshot(),
        "before_primary_latency": gpu_snapshot(),
    }

    # Primary latency: post-training train mode (exact original compact96 protocol, all rounds retained).
    t_stage = time.perf_counter()
    latency_train_rounds = {key: [] for key in order}
    latency_train_samples = {key: [] for key in order}
    with torch.inference_mode():
        for round_index in range(args.rounds):
            for key in order:
                head = head_map[key]
                head.train()
                if not head.training:
                    raise SystemExit(f"head not in post-training train mode for {key}")
                p95, values_ns = measure_round(head, probe, device, args.warmup, args.repeats)
                latency_train_rounds[key].append(p95)
                latency_train_samples[key].append(values_ns)
            print(f"[eval] primary latency round {round_index + 1}/{args.rounds} complete", flush=True)
    stages["latency_post_training_mode_seconds"] = time.perf_counter() - t_stage
    telemetry["after_primary_latency"] = gpu_snapshot()

    # Secondary diagnostic latency: eval mode (Dropout off); never used for the criterion.
    t_stage = time.perf_counter()
    latency_eval_rounds = {key: [] for key in order}
    latency_eval_samples = {key: [] for key in order}
    with torch.inference_mode():
        for round_index in range(args.rounds):
            for key in order:
                head = head_map[key]
                head.eval()
                if head.training:
                    raise SystemExit(f"head not in eval mode for {key}")
                p95, values_ns = measure_round(head, probe, device, args.warmup, args.repeats)
                latency_eval_rounds[key].append(p95)
                latency_eval_samples[key].append(values_ns)
    stages["latency_eval_mode_seconds"] = time.perf_counter() - t_stage
    telemetry["after_secondary_eval_latency"] = gpu_snapshot()

    # Build per-head output records.
    heads_out = {}
    for spec in specs:
        key = spec["key"]
        classes = list(spec["classes"])
        latency_train = summarize_latency(
            latency_train_rounds[key], latency_train_samples[key],
            args.warmup, args.repeats, args.rounds,
        )
        latency_eval = summarize_latency(
            latency_eval_rounds[key], latency_eval_samples[key],
            args.warmup, args.repeats, args.rounds,
        )
        latency_train.update({
            "head_mode": "train_post_training (Dropout 0.10 active; no .eval() call, matching original scripts)",
            "used_for_primary_criterion": True,
        })
        latency_eval.update({
            "head_mode": "eval (Dropout inactive; diagnostic only)",
            "used_for_primary_criterion": False,
        })
        heads_out[key] = {
            **head_meta[key],
            "traceability": {
                "source_checkpoint_relative": spec["source_checkpoint_relative"],
                "training_result_json_relative": spec["training_result_json_relative"],
                "training_result_json_sha256": spec["training_result_json_sha256"],
                "recorded_training_accuracy": spec["recorded"]["accuracy"],
                "recorded_training_macro_f1": spec["recorded"]["macro_f1"],
                "recorded_training_p95_ms_head_only": spec["recorded"]["p95_ms_head_only_after_frozen_encoder"],
            },
            "accuracy_recompute": accuracy_results[key],
            "latency_post_training_mode": latency_train,
            "latency_eval_mode_diagnostic": latency_eval,
        }
        print(f"[eval] latency {key} train_mode_p95={latency_train['p95_ms']:.6f}ms "
              f"eval_mode_p95={latency_eval['p95_ms']:.6f}ms", flush=True)

    total_seconds = time.perf_counter() - started
    stages["total_seconds"] = total_seconds
    result = {
        "schema": "hyperreactor.speech-commands.compact64-48.latency-remeasure-eval.node-result/1",
        "node_label": args.node_label,
        "evaluation_only": True,
        "training_performed": False,
        "new_checkpoints_saved": False,
        "optimizer_steps_performed": 0,
        "checkpoint_writes_performed": 0,
        "started_unix": started_at,
        "stage_seconds": stages,
        "protocol": {
            "description": "Evaluation-only same-hardware head-only p95 remeasurement of six existing frozen Whisper-small heads.",
            "primary_head_mode": "post-training train mode (Dropout 0.10 active); original compact96 and compact64/48 scripts never called .eval() before validation evaluation and latency timing.",
            "secondary_head_mode": "eval mode (Dropout inactive); diagnostic only, not used for the criterion.",
            "head_architecture": "LayerNorm(768) -> Linear(768, hidden) -> GELU -> Dropout(0.10) -> Linear(hidden, 10)",
            "probe": "dx[:1], first validation row of frozen Whisper-small encoder features, float32 [1,768] on cuda:0",
            "feature_source": "compact96-derived validation parquet (614 rows, labels 0..9), Whisper-small frozen encoder last_hidden_state mean-pooled, feature batch=16 matching compact96 default",
            "warmup_calls_per_round": int(args.warmup),
            "timed_repeats_per_round": int(args.repeats),
            "measurement_rounds": int(args.rounds),
            "round_policy": "fixed head order interleaved round-robin; all rounds retained; no round/seed/node exclusion",
            "p95_per_round": "sorted timed values[int(0.95*len(values))-1]/1e6",
            "p95_per_head": "arithmetic mean of all round p95 values (predeclared); first_round_p95_ms also reported for direct single-series comparison",
            "timer": "time.perf_counter_ns around head(probe) + torch.cuda.synchronize per timed call",
            "warmup_synchronization": "no per-call sync during warmup; one torch.cuda.synchronize after warmup loop (matching original scripts)",
            "inference_mode": True,
            "head_order": list(order),
            "device": str(device),
            "cuda_visible_devices": os.environ.get("CUDA_VISIBLE_DEVICES"),
            "omp_num_threads": os.environ.get("OMP_NUM_THREADS"),
            "mkl_num_threads": os.environ.get("MKL_NUM_THREADS"),
            "original_protocol_reference": "speech_commands_compact96_head.py and speech_commands_compact64_48_head.py: with torch.inference_mode(): probe=dx[:1]; 20 head(probe) warmup calls; cuda synchronize; 200 timed head(probe)+cuda synchronize calls via time.perf_counter_ns; values.sort(); p95=values[int(0.95*len(values))-1]/1e6",
        },
        "environment": environment_info(device),
        "gpu_telemetry": telemetry,
        "model_files": model_checks,
        "validation_features": validation_features,
        "heads": heads_out,
        "checks": {
            "all_six_heads_present": len(heads_out) == 6,
            "all_checkpoint_sha_and_bytes_verified": all(h["checkpoint_sha256_matches"] and h["checkpoint_bytes_matches"] for h in heads_out.values()),
            "all_state_dicts_strict_loaded": all(h["load_strict_ok"] for h in heads_out.values()),
            "all_model_files_verified": all(x["matches"] for x in model_checks.values()),
            "validation_parquet_verified": validation_sha_ok,
            "validation_rows_and_label_counts_verified": True,
            "all_latency_rounds_completed": all(len(latency_train_rounds[k]) == args.rounds and len(latency_eval_rounds[k]) == args.rounds for k in order),
            "all_six_heads_latency_measured_in_post_training_mode": True,
            "no_training_or_checkpoint_writes": True,
        },
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    tmp = args.out.with_suffix(args.out.suffix + ".tmp")
    tmp.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    tmp.replace(args.out)
    print(f"[eval] done node={args.node_label} total_seconds={total_seconds:.2f}", flush=True)


if __name__ == "__main__":
    main()
