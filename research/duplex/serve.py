"""Run a synthetic Host exercise against a local policy or the explicit control."""

import argparse
import base64
import io
import json
from pathlib import Path
import subprocess
import sys
import wave

import numpy as np
from PIL import Image
import torch

from av_task import HEIGHT, RATE, SAMPLES, STEPS, WIDTH, Policy, reference

ACTIONS = ("hold", "left", "right")


def unpack(url: str, mime: str) -> bytes:
    prefix = f"data:{mime};base64,"
    if not isinstance(url, str) or not url.startswith(prefix) or len(url) > 16384:
        raise ValueError("expected inline synthetic media")
    return base64.b64decode(url[len(prefix):], validate=True)


def decode(frames: list[str], audio: str) -> tuple[torch.Tensor, torch.Tensor]:
    if not isinstance(frames, list) or not 1 <= len(frames) <= STEPS:
        raise ValueError("expected one to six images")
    pixels = []
    for frame in frames:
        data = unpack(frame, "image/png")
        with Image.open(io.BytesIO(data), formats=["PNG"]) as image:
            if image.mode != "L" or image.size != (WIDTH, HEIGHT) or image.n_frames != 1:
                raise ValueError("expected one grayscale screen per step")
            pixels.append(np.asarray(image))
    samples = len(frames) * SAMPLES
    with wave.open(io.BytesIO(unpack(audio, "audio/wav"))) as wav:
        if (wav.getframerate(), wav.getnchannels(), wav.getsampwidth(), wav.getnframes()) != (RATE, 1, 2, samples):
            raise ValueError("audio and frames must cover the same window")
        pcm = np.frombuffer(wav.readframes(samples), dtype="<i2").astype(np.float32)
    v = torch.from_numpy(np.stack(pixels)).float().unsqueeze(0) / 255
    a = torch.from_numpy(pcm).reshape(1, len(frames), SAMPLES) / 32768
    return v, a


def load_policy(path, device):
    parameters = torch.load(path, map_location="cpu", weights_only=True)
    network = Policy(parameters["hidden"])
    network.load_state_dict(parameters["state"])
    return network.to(device).eval()


@torch.inference_mode()
def serve(source, destination, policy, device):
    for line in source:
        window = json.loads(line)
        v, a = decode(window["frames"], window["audio"])
        v, a = v.to(device), a.to(device)
        output = reference(v, a) if policy is None else policy(v, a).argmax(-1)
        action = ACTIONS[output[0, -1].item()]
        print(json.dumps({"id": window["id"], "action": action}), file=destination, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--device", default="cpu")
    parser.add_argument("--weights", type=Path, help="trusted training output, otherwise use the explicit rule")
    parser.add_argument("--host", type=Path, help="local av_decision example, otherwise use stdin/stdout")
    args = parser.parse_args()
    policy = load_policy(args.weights, args.device) if args.weights else None
    if not args.host:
        serve(sys.stdin, sys.stdout, policy, args.device)
        return
    with subprocess.Popen([str(args.host.resolve()), "--stdio"],
                          stdout=subprocess.PIPE, stdin=subprocess.PIPE, text=True) as child:
        try:
            serve(child.stdout, child.stdin, policy, args.device)
        finally:
            child.stdin.close()
        if child.wait():
            raise SystemExit("the synthetic Host judge rejected the run")


if __name__ == "__main__":
    main()
