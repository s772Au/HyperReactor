"""Few-shot Speech-MASSIVE audio head smoke.

This script keeps the source intent names and never maps them to HyperReactor
policy labels. It reads local Parquet files, decodes WAV bytes with soundfile,
resamples to 16 kHz, extracts frozen Whisper encoder means, and trains a small
head. The source files are expected to be staged out of tree and are never
copied into an artifact directory.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import random
import time
from collections import Counter, defaultdict
from pathlib import Path

import numpy as np
import pyarrow.parquet as pq
import soundfile as sf
import torch
from scipy.signal import resample_poly
from torch import nn
from transformers import WhisperFeatureExtractor, WhisperModel


def macro_f1(y_true: list[int], y_pred: list[int], classes: list[int]) -> float:
    scores = []
    for k in classes:
        tp = sum(a == k and b == k for a, b in zip(y_true, y_pred))
        fp = sum(a != k and b == k for a, b in zip(y_true, y_pred))
        fn = sum(a == k and b != k for a, b in zip(y_true, y_pred))
        precision = tp / max(1, tp + fp)
        recall = tp / max(1, tp + fn)
        scores.append(2 * precision * recall / max(1e-12, precision + recall))
    return sum(scores) / max(1, len(scores))


def decode_audio(raw: bytes) -> tuple[np.ndarray, int]:
    wave, rate = sf.read(io.BytesIO(raw), dtype="float32", always_2d=False)
    if wave.ndim != 1:
        raise ValueError(f"expected mono audio, got shape={wave.shape}")
    return np.asarray(wave, dtype=np.float32), int(rate)


def to_16k(wave: np.ndarray, rate: int) -> np.ndarray:
    if rate == 16000:
        return wave
    if rate % 16000 == 0:
        return np.asarray(resample_poly(wave, 16000, rate), dtype=np.float32)
    gcd = np.gcd(rate, 16000)
    return np.asarray(resample_poly(wave, 16000 // gcd, rate // gcd), dtype=np.float32)


def read_rows(paths: list[Path]) -> tuple[list[dict], dict[str, str], Counter[int]]:
    rows: list[dict] = []
    hashes: dict[str, str] = {}
    rates: Counter[int] = Counter()
    for path in paths:
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        hashes[str(path)] = digest
        table = pq.read_table(path, columns=["audio", "intent_idx", "intent_str", "locale", "path"])
        for item in table.to_pylist():
            audio = item["audio"]
            if not isinstance(audio, dict) or not audio.get("bytes"):
                raise ValueError(f"missing embedded audio bytes in {path}")
            wave, rate = decode_audio(audio["bytes"])
            rates[rate] += 1
            rows.append({
                "wave": to_16k(wave, rate),
                "intent_name": str(item["intent_str"]),
                "locale": str(item["locale"]),
                "path": str(item["path"]),
            })
    return rows, hashes, rates


def split_rows(rows: list[dict], seed: int) -> tuple[list[dict], list[dict], list[str]]:
    labels = sorted({r["intent_name"] for r in rows})
    by_label: dict[str, list[dict]] = defaultdict(list)
    for row in rows:
        by_label[row["intent_name"]].append(row)
    rng = random.Random(seed)
    train: list[dict] = []
    dev: list[dict] = []
    for label in labels:
        bucket = list(by_label[label])
        rng.shuffle(bucket)
        n_dev = max(1, round(len(bucket) * 0.2)) if len(bucket) > 1 else 0
        dev.extend(bucket[:n_dev])
        train.extend(bucket[n_dev:])
    rng.shuffle(train)
    rng.shuffle(dev)
    return train, dev, labels


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--model", required=True)
    parser.add_argument("--parquet", type=Path, nargs="+", required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--device", default="cuda:0")
    parser.add_argument("--seed", type=int, default=71)
    parser.add_argument("--epochs", type=int, default=30)
    parser.add_argument("--batch", type=int, default=8)
    args = parser.parse_args()
    if args.out.exists():
        raise SystemExit(f"output exists: {args.out}")
    random.seed(args.seed)
    np.random.seed(args.seed)
    torch.manual_seed(args.seed)
    device = torch.device(args.device)
    started = time.perf_counter()
    rows, data_hashes, rates = read_rows(args.parquet)
    train_rows, dev_rows, label_names = split_rows(rows, args.seed)
    label_to_id = {name: i for i, name in enumerate(label_names)}

    extractor = WhisperFeatureExtractor.from_pretrained(args.model, local_files_only=True)
    encoder = WhisperModel.from_pretrained(args.model, local_files_only=True).to(device).eval()
    for parameter in encoder.parameters():
        parameter.requires_grad_(False)

    def embed(items: list[dict]) -> torch.Tensor:
        chunks = []
        with torch.inference_mode():
            for start in range(0, len(items), args.batch):
                waves = [item["wave"] for item in items[start : start + args.batch]]
                features = extractor(waves, sampling_rate=16000, return_tensors="pt").input_features.to(device)
                chunks.append(encoder.encoder(features).last_hidden_state.mean(1).float().cpu())
        return torch.cat(chunks) if chunks else torch.empty((0, encoder.config.d_model))

    train_x = embed(train_rows)
    dev_x = embed(dev_rows)
    train_y = torch.tensor([label_to_id[x["intent_name"]] for x in train_rows], dtype=torch.long)
    dev_y = torch.tensor([label_to_id[x["intent_name"]] for x in dev_rows], dtype=torch.long)
    train_x = train_x.to(device)
    dev_x = dev_x.to(device)
    train_y = train_y.to(device)
    dev_y = dev_y.to(device)
    head = nn.Sequential(nn.LayerNorm(train_x.shape[-1]), nn.Linear(train_x.shape[-1], len(label_names))).to(device)
    optimizer = torch.optim.AdamW(head.parameters(), lr=0.004, weight_decay=0.02)
    for _ in range(args.epochs):
        order = torch.randperm(len(train_y), device=device)
        for indices in order.split(64):
            optimizer.zero_grad(set_to_none=True)
            loss = nn.functional.cross_entropy(head(train_x[indices]), train_y[indices], label_smoothing=0.01)
            loss.backward()
            optimizer.step()

    with torch.inference_mode():
        logits = head(dev_x)
        predictions = logits.argmax(1).cpu().tolist()
        truth = dev_y.cpu().tolist()
    accuracy = sum(a == b for a, b in zip(truth, predictions)) / max(1, len(truth))
    classes = list(range(len(label_names)))
    confusion = [[sum(a == r and b == c for a, b in zip(truth, predictions)) for c in classes] for r in classes]
    by_locale: dict[str, dict[str, float]] = {}
    for locale in sorted({r["locale"] for r in dev_rows}):
        idx = [i for i, row in enumerate(dev_rows) if row["locale"] == locale]
        by_locale[locale] = {
            "rows": len(idx),
            "accuracy": sum(truth[i] == predictions[i] for i in idx) / max(1, len(idx)),
        }
    payload = {
        "schema": "hyperreactor.speech-massive.audio-intent.whisper-head/1",
        "model": args.model,
        "dataset": "FBK-MT/Speech-MASSIVE train_115 local shards",
        "dataset_revision": "ff792febc16187a21e5bca38fb02a55daf91dc05",
        "rows": len(rows),
        "train_rows": len(train_rows),
        "dev_rows": len(dev_rows),
        "labels_preserved": label_names,
        "label_count": len(label_names),
        "accuracy": accuracy,
        "macro_f1": macro_f1(truth, predictions, classes),
        "confusion": confusion,
        "accuracy_by_locale": by_locale,
        "source_sample_rates": dict(rates),
        "resampled_to_hz": 16000,
        "data_sha256": data_hashes,
        "seed": args.seed,
        "epochs": args.epochs,
        "device": str(device),
        "train_seconds": time.perf_counter() - started,
        "warning": "generic multilingual SLU only, source labels preserved, no HyperReactor policy mapping, no speaker-disjoint guarantee in train_115",
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    torch.save({"schema": payload["schema"], "labels": label_names, "state_dict": head.state_dict()}, args.out.with_suffix(".pt"))
    payload["checkpoint_sha256"] = hashlib.sha256(args.out.with_suffix(".pt").read_bytes()).hexdigest()
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    main()

