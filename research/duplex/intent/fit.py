"""Fit a local turn classifier. Only numeric weights cross into Rust."""
import argparse
import math
import os
import struct
from pathlib import Path

LABELS = ("stop", "redirect", "query", "none")
WIDTH = 16_384
HIDDEN = 64
MAX_CHARS = 128


def normalize(text):
    if not 1 <= len(text) <= MAX_CHARS:
        return ""
    result = []
    space = False
    for ch in text:
        if ch.isascii() and ch.isalnum():
            if space:
                result.append(" ")
            result.append(ch.lower())
            space = False
        elif "\u3400" <= ch <= "\u9fff":
            result.append(ch)
            space = False
        elif ch not in "'’":
            space = bool(result and result[-1].isascii())
    return "".join(result)


def index(piece):
    value = 2166136261
    for char in piece:
        value = ((value ^ ord(char)) * 16777619) & 0xFFFFFFFF
    return (value ^ (value >> 16)) % WIDTH


def features(text):
    s = normalize(text)
    if not s:
        return []
    framed = "^" + s + "$"
    ids = [index(framed[i:i+n]) for n in (1, 2, 3, 4)
           for i in range(len(framed) + 1 - n)]
    ids.extend(index("#" + token) for token in s.split() if token.isascii())
    return ids


def rows(source):
    data = []
    seen = set()
    for i, line in enumerate(source.splitlines(), 1):
        label, _, text = line.partition("\t")
        key = normalize(text)
        control = any(ord(ch) < 32 or 127 <= ord(ch) < 160 for ch in text)
        if label not in LABELS or not key or key in seen or control:
            raise ValueError(f"Invalid or duplicate training row {i}")
        seen.add(key)
        data.append((LABELS.index(label), text))
    if {y for y, _ in data} != set(range(4)):
        raise ValueError("All four labels are required")
    return data


def fit(data, args):
    # This is a small supervised exercise. It needs no tokenizer download,
    # runtime Python service or GPU on the machine that runs the Rust example.
    os.environ.setdefault("CUBLAS_WORKSPACE_CONFIG", ":4096:8")
    import numpy as np
    import torch
    from torch import nn

    torch.use_deterministic_algorithms(True)
    torch.manual_seed(args.seed)
    x = np.zeros((len(data), WIDTH), dtype="float32")
    for row, (_, text) in zip(x, data):
        ids = features(text)
        row[:] = np.bincount(ids, minlength=WIDTH) / math.sqrt(len(ids))
    y = np.array([label for label, _ in data], dtype="int64")
    tx = torch.from_numpy(x).to(args.device)
    ty = torch.from_numpy(y).to(args.device)
    weights = torch.tensor(len(y) / (4 * np.bincount(y)), device=args.device, dtype=tx.dtype)
    if args.mlp:
        net = nn.Sequential(nn.Linear(WIDTH, HIDDEN), nn.ReLU(), nn.Dropout(.25),
                            nn.Linear(HIDDEN, 4))
    else:
        net = nn.Sequential(nn.Linear(WIDTH, 4))
    net = net.to(args.device)
    with torch.no_grad():
        net[0].weight[:, ~torch.any(tx != 0, dim=0)] = 0
    opt = torch.optim.AdamW(net.parameters(), lr=.008 if args.mlp else .027, weight_decay=.02)
    for _ in range(args.epochs):
        for batch in torch.randperm(len(y), device=args.device).split(128):
            opt.zero_grad(set_to_none=True)
            logits = net(nn.functional.dropout(tx[batch], p=.15, training=True))
            loss = nn.functional.cross_entropy(logits, ty[batch], weight=weights, label_smoothing=.015)
            loss.backward()
            opt.step()

    params = bytearray(struct.pack("<8sIIff", b"HRTI0001", WIDTH,
                                   HIDDEN if args.mlp else 0, args.temperature, args.threshold))
    for layer in net:
        if isinstance(layer, nn.Linear):
            for value in (layer.weight.detach().T, layer.bias.detach()):
                a = np.asarray(value.cpu(), dtype="<f4")
                if not np.isfinite(a).all() or np.max(np.abs(a)) > 1000:
                    raise ValueError("Unusable weights")
                params.extend(a.tobytes(order="C"))
    with args.output.open("xb") as out:
        out.write(params)
    print(f"{len(data)} training rows, {len(params)} bytes")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--device", default="cpu")
    parser.add_argument("--mlp", action="store_true")
    parser.add_argument("--seed", type=int, default=17)
    parser.add_argument("--epochs", type=int, default=12)
    parser.add_argument("--temperature", type=float, default=1.0)
    parser.add_argument("--threshold", type=float, default=1.0,
                        help="1 always defers. Calibrate on separate development data.")
    args = parser.parse_args()
    if not (1 <= args.epochs <= 1000 and .1 <= args.temperature <= 10
            and .25 <= args.threshold <= 1):
        parser.error("Invalid training or calibration settings")
    fit(rows(args.input.read_text(encoding="utf-8")), args)


if __name__ == "__main__":
    main()
