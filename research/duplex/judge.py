"""Freeze a disjoint synthetic set once and rescore the same bytes on each machine."""

import argparse
import hashlib
import json
from pathlib import Path

import numpy as np
import torch

from av_task import HEIGHT, SAMPLES, STEPS, WIDTH, Episode, simulate
from serve import load_policy
from train import JUDGE_SEED, evaluate

N = 4096


def generate(path):
    rng = torch.Generator().manual_seed(JUDGE_SEED)
    batch = simulate(N, rng, shifted=True)
    with path.open("xb") as file:
        np.savez(file, screen=(batch.screen * 255).round().byte().numpy(),
                 sound=(batch.sound * 32767).round().short().numpy(),
                 cue=batch.cue.byte().numpy(), target=batch.target.byte().numpy())


def batches(path, device):
    with np.load(path, allow_pickle=False) as arrays:
        v, a, cue, target = (torch.from_numpy(arrays[k]) for k in ("screen", "sound", "cue", "target"))
    if (v.shape != (N, STEPS, HEIGHT, WIDTH) or a.shape != (N, STEPS, SAMPLES)
            or cue.shape != (N, STEPS) or target.shape != (N, STEPS)
            or v.dtype != torch.uint8 or a.dtype != torch.int16
            or cue.dtype != torch.uint8 or target.dtype != torch.uint8
            or cue.max() > 3 or target.max() > 2):
        raise ValueError("invalid fixture dimensions, labels or encoding")
    for start in range(0, N, 256):
        rows = slice(start, start + 256)
        yield Episode(
            v[rows].to(device).float() / 255, a[rows].to(device).float() / 32768,
            cue[rows].to(device), target[rows].to(device),
        )


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--device", default="cpu")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--generate", action="store_true")
    mode.add_argument("--weights", type=Path)
    args = parser.parse_args()
    if args.generate:
        generate(args.fixture)
        print(digest(args.fixture))
        return
    policy = load_policy(args.weights, args.device)
    scores = evaluate(policy, batches(args.fixture, args.device))
    print(json.dumps({
        "fixture_sha256": digest(args.fixture), "weights_sha256": digest(args.weights),
        "scores": scores,
    }, sort_keys=True))


if __name__ == "__main__":
    main()
