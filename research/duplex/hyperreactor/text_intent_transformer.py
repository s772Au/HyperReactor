"""Train a frozen multilingual encoder plus a small HyperReactor intent head.

The data is generated from the hand-written Ring2 fixture. It is intentionally
an adapter smoke and reports the split/hash so it cannot be mistaken for a
human conversational benchmark.
"""
from __future__ import annotations

import argparse, hashlib, json, random, time
from pathlib import Path

import torch
from torch import nn
from transformers import AutoModel, AutoTokenizer

LABELS = ("stop", "redirect", "query", "none")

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

def read_seed(path: Path):
    rows = []
    for line in path.read_text(encoding="utf-8").splitlines():
        label, text = line.split("\t", 1)
        rows.append((label, text.strip()))
    if {x[0] for x in rows} != set(LABELS):
        raise ValueError("seed fixture must contain all four labels")
    return rows

def make_rows(seed_rows, repeats: int, seed: int):
    rng = random.Random(seed)
    rows = []
    for label, text in seed_rows:
        for i in range(repeats):
            prefix = PREFIX[label][i % len(PREFIX[label])]
            suffix = SUFFIX[label][(i // len(PREFIX[label])) % len(SUFFIX[label])]
            if any("\u3400" <= ch <= "\u9fff" for ch in text):
                variants = [f"{prefix}{text}", f"{text}{suffix}", f"{prefix}{text}{suffix}"]
            else:
                variants = [f"{prefix} {text}", f"{text} {suffix}", f"{prefix}, {text}, {suffix}"]
            value = variants[i % len(variants)]
            if i % 7 == 0:
                value = value + ("!" if i % 2 else ".")
            rows.append((label, value, i))
    rng.shuffle(rows)
    return rows

def split(rows):
    train, dev = [], []
    for label, text, variant in rows:
        # Hold out a whole variant family for every seed utterance.
        (dev if variant % 10 in (0, 1) else train).append((label, text))
    return train, dev

@torch.inference_mode()
def encode(model, tokenizer, texts, device, batch_size):
    chunks = []
    for i in range(0, len(texts), batch_size):
        batch = tokenizer(texts[i:i+batch_size], padding=True, truncation=True,
                          max_length=128, return_tensors="pt").to(device)
        out = model(**batch).last_hidden_state
        mask = batch["attention_mask"].unsqueeze(-1)
        chunks.append((out * mask).sum(1) / mask.sum(1).clamp_min(1))
    return torch.cat(chunks)

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--model", required=True)
    p.add_argument("--seed-file", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--device", default="cuda:0")
    p.add_argument("--seed", type=int, default=17)
    p.add_argument("--repeats", type=int, default=180)
    p.add_argument("--epochs", type=int, default=40)
    args = p.parse_args()
    if args.out.exists():
        raise SystemExit("output already exists")
    torch.manual_seed(args.seed)
    device = torch.device(args.device)
    tokenizer = AutoTokenizer.from_pretrained(args.model, local_files_only=True)
    encoder = AutoModel.from_pretrained(args.model, local_files_only=True).to(device).eval()
    for parameter in encoder.parameters():
        parameter.requires_grad_(False)
    seed_rows = read_seed(args.seed_file)
    rows = make_rows(seed_rows, args.repeats, args.seed)
    train, dev = split(rows)
    train_y = torch.tensor([LABELS.index(y) for y, _ in train], device=device)
    dev_y = torch.tensor([LABELS.index(y) for y, _ in dev], device=device)
    started = time.perf_counter()
    train_x = encode(encoder, tokenizer, [x for _, x in train], device, 64)
    dev_x = encode(encoder, tokenizer, [x for _, x in dev], device, 64)
    head = nn.Sequential(nn.LayerNorm(train_x.shape[-1]), nn.Linear(train_x.shape[-1], len(LABELS))).to(device)
    optimizer = torch.optim.AdamW(head.parameters(), lr=3e-3, weight_decay=0.02)
    for epoch in range(args.epochs):
        order = torch.randperm(len(train_x), device=device)
        for batch_idx in order.split(128):
            optimizer.zero_grad(set_to_none=True)
            loss = nn.functional.cross_entropy(head(train_x[batch_idx]), train_y[batch_idx], label_smoothing=0.02)
            loss.backward(); optimizer.step()
    with torch.inference_mode():
        logits = head(dev_x)
        pred = logits.argmax(1)
        accuracy = (pred == dev_y).float().mean().item()
        probs = logits.softmax(1)
        abstain = (probs.max(1).values < 0.80).float().mean().item()
        cm = torch.zeros((len(LABELS), len(LABELS)), dtype=torch.int64)
        for y, z in zip(dev_y.cpu(), pred.cpu()): cm[y, z] += 1
        sample = tokenizer(["please stop talking"], return_tensors="pt").to(device)
        for _ in range(20): head(encode(encoder, tokenizer, ["please stop talking"], device, 1))
        if device.type == "cuda": torch.cuda.synchronize(device)
        times = []
        for _ in range(200):
            t = time.perf_counter_ns(); head(encode(encoder, tokenizer, ["please stop talking"], device, 1));
            if device.type == "cuda": torch.cuda.synchronize(device)
            times.append(time.perf_counter_ns() - t)
        times.sort(); p95 = times[int(.95*len(times))-1] / 1e6
    payload = {
        "schema": "hyperreactor.text-intent.encoder-head/1", "model": args.model,
        "labels": LABELS, "seed": args.seed, "seed_rows": len(seed_rows),
        "train_rows": len(train), "dev_rows": len(dev), "data_sha256": hashlib.sha256(args.seed_file.read_bytes()).hexdigest(),
        "accuracy": accuracy, "abstain_rate_at_0.80": abstain, "confusion": cm.tolist(),
        "p95_ms_including_frozen_encoder": p95, "train_seconds": time.perf_counter()-started,
        "device": str(device), "warning": "synthetic variants of a 48-row fixture, adapter evidence only",
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    torch.save({"schema": payload["schema"], "model": args.model, "labels": LABELS, "state_dict": head.state_dict()}, args.out.with_suffix(".pt"))
    payload["checkpoint_sha256"] = hashlib.sha256(args.out.with_suffix(".pt").read_bytes()).hexdigest()
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))

if __name__ == "__main__": main()
