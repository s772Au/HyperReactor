"""Train a frozen speech-text head on the HyperReactor Ring2 fixture labels.

The audio is a controlled tone/noise proxy paired with the hand-written text
fixture. This produces an architecture smoke for the four HyperReactor labels,
not evidence of microphone or ASR quality.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import random
import time
from pathlib import Path

import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperModel


LABELS = ("stop", "redirect", "query", "none")
FREQS = {"stop": 330.0, "redirect": 550.0, "query": 770.0, "none": 990.0}
PREFIX = {
    "stop": ["please", "先", "I need you to", "现在请"],
    "redirect": ["actually", "改成", "I meant", "请改为"],
    "query": ["could you tell me", "请问", "I want to know", "能否说明"],
    "none": ["just noting", "只是说明", "I am only saying", "我只是"],
}
SUFFIX = {
    "stop": ["for a moment", "一下", "now", "先别继续"],
    "redirect": ["instead", "重新说", "please", "换一种方式"],
    "query": ["please", "呢", "in this example", "可以吗"],
    "none": ["thanks", "而已", "for now", "继续即可"],
}


def read_seed(path: Path) -> list[tuple[str, str]]:
    rows = []
    for line in path.read_text(encoding="utf-8").splitlines():
        label, text = line.split("\t", 1)
        if label not in LABELS:
            raise ValueError(f"unsupported fixture label {label}")
        rows.append((label, text.strip()))
    if {label for label, _ in rows} != set(LABELS):
        raise ValueError("fixture must contain all four labels")
    return rows


def make_wave(label: str, rng: random.Random, n: int = 16000, sr: int = 16000):
    t = torch.arange(n, dtype=torch.float32) / sr
    frequency = FREQS[label] * (1 + rng.uniform(-.015, .015))
    wave = .25 * torch.sin(2 * math.pi * frequency * t + rng.uniform(0, math.pi))
    wave += .10 * torch.sin(2 * math.pi * frequency * 2.01 * t)
    wave += (torch.rand(n) * 2 - 1) * rng.uniform(0.0, .08)
    if rng.random() < .18:
        wave[: rng.randrange(1000, 4000)] *= .1
    return wave.clamp(-1, 1).numpy()


def make_rows(seed_rows: list[tuple[str, str]], repeats: int, seed: int):
    rng = random.Random(seed)
    rows = []
    for label, text in seed_rows:
        for variant in range(repeats):
            prefix = PREFIX[label][variant % len(PREFIX[label])]
            suffix = SUFFIX[label][(variant // len(PREFIX[label])) % len(SUFFIX[label])]
            if any("\u3400" <= ch <= "\u9fff" for ch in text):
                variants = [f"{prefix}{text}", f"{text}{suffix}", f"{prefix}{text}{suffix}"]
            else:
                variants = [f"{prefix} {text}", f"{text} {suffix}", f"{prefix}, {text}, {suffix}"]
            rows.append((label, variants[variant % len(variants)], variant))
    rng.shuffle(rows)
    return rows


def split(rows):
    train, dev = [], []
    for row in rows:
        (dev if row[2] % 10 in (0, 1) else train).append(row)
    return train, dev


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--audio-model", required=True)
    parser.add_argument("--text-model", required=True)
    parser.add_argument("--seed-file", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--device", default="cuda:0")
    parser.add_argument("--seed", type=int, default=61)
    parser.add_argument("--repeats", type=int, default=30)
    parser.add_argument("--epochs", type=int, default=60)
    parser.add_argument("--batch", type=int, default=16)
    args = parser.parse_args()
    if args.out.exists():
        raise SystemExit("output exists")
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    device = torch.device(args.device)
    started = time.perf_counter()
    rows = make_rows(read_seed(args.seed_file), args.repeats, args.seed)
    train_rows, dev_rows = split(rows)
    extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True)
    audio_encoder = WhisperModel.from_pretrained(args.audio_model, local_files_only=True).to(device).eval()
    tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True)
    text_encoder = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for encoder in (audio_encoder, text_encoder):
        for parameter in encoder.parameters():
            parameter.requires_grad_(False)

    rng = random.Random(args.seed + 1)

    def embed(items):
        output = []
        with torch.inference_mode():
            for start in range(0, len(items), args.batch):
                group = items[start : start + args.batch]
                waves = [make_wave(item[0], rng) for item in group]
                audio_input = extractor(waves, sampling_rate=16000, return_tensors="pt").input_features.to(device)
                audio_hidden = audio_encoder.encoder(audio_input).last_hidden_state.mean(1).float()
                text_input = tokenizer(
                    [item[1] for item in group], padding=True, truncation=True, max_length=128, return_tensors="pt"
                )
                text_input = {key: value.to(device) for key, value in text_input.items()}
                hidden = text_encoder(**text_input).last_hidden_state
                mask = text_input["attention_mask"].unsqueeze(-1).float()
                text_hidden = ((hidden * mask).sum(1) / mask.sum(1).clamp_min(1.0)).float()
                output.append(torch.cat([audio_hidden, text_hidden], dim=-1))
        return torch.cat(output)

    train_x, dev_x = embed(train_rows), embed(dev_rows)
    train_y = torch.tensor([LABELS.index(row[0]) for row in train_rows], device=device)
    dev_y = torch.tensor([LABELS.index(row[0]) for row in dev_rows], device=device)
    head = nn.Sequential(
        nn.LayerNorm(train_x.shape[-1]),
        nn.Linear(train_x.shape[-1], 256),
        nn.GELU(),
        nn.Dropout(.10),
        nn.Linear(256, len(LABELS)),
    ).to(device)
    optimizer = torch.optim.AdamW(head.parameters(), lr=.002, weight_decay=.02)
    for _ in range(args.epochs):
        for indices in torch.randperm(len(train_y), device=device).split(args.batch):
            optimizer.zero_grad(set_to_none=True)
            loss = nn.functional.cross_entropy(head(train_x[indices]), train_y[indices], label_smoothing=.01)
            loss.backward()
            optimizer.step()
    with torch.inference_mode():
        logits = head(dev_x)
        predictions = logits.argmax(1)
        truth = dev_y.cpu().tolist()
        predicted = predictions.cpu().tolist()
        accuracy = sum(a == b for a, b in zip(truth, predicted)) / len(truth)
        confusion = [[sum(a == row and b == col for a, b in zip(truth, predicted)) for col in range(4)] for row in range(4)]
        probe = dev_x[:1]
        for _ in range(20):
            head(probe)
        if device.type == "cuda":
            torch.cuda.synchronize(device)
        times = []
        for _ in range(200):
            start = time.perf_counter_ns()
            head(probe)
            if device.type == "cuda":
                torch.cuda.synchronize(device)
            times.append(time.perf_counter_ns() - start)
        times.sort()
        p95 = times[int(.95 * len(times)) - 1] / 1e6
    payload = {
        "schema": "hyperreactor.fixture-crossmodal-intent.frozen-fusion-head/1",
        "audio_model": args.audio_model,
        "text_model": args.text_model,
        "labels": LABELS,
        "seed": args.seed,
        "seed_rows": len(read_seed(args.seed_file)),
        "rows": len(rows),
        "train_rows": len(train_rows),
        "dev_rows": len(dev_rows),
        "accuracy": accuracy,
        "confusion": confusion,
        "p95_ms_head_only_after_frozen_encoders": p95,
        "train_seconds": time.perf_counter() - started,
        "device": str(device),
        "data_sha256": hashlib.sha256(args.seed_file.read_bytes()).hexdigest(),
        "warning": "controlled tone/noise proxy paired with a 48-row hand-written fixture; not speech or microphone evidence",
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    torch.save({"schema": payload["schema"], "labels": LABELS, "state_dict": head.state_dict()}, args.out.with_suffix(".pt"))
    payload["checkpoint_sha256"] = hashlib.sha256(args.out.with_suffix(".pt").read_bytes()).hexdigest()
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    main()
