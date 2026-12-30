"""Train without recordings or provider calls. Report held-out errors and ablations."""

import argparse
import json
from pathlib import Path
from time import perf_counter

import torch
import torch.nn.functional as F

from av_task import Episode, HOLD, SILENCE, STEPS, STOP, Policy, reference, simulate

EVAL_SEED = 83017
JUDGE_SEED = 372163


def measure(action: torch.Tensor, batch: Episode) -> dict:
    truth = batch.target
    moving = truth != HOLD
    wrong = action != truth
    stop = (batch.cue[:, 1:] == STOP) & moving[:, :-1]
    memory = moving & (batch.cue == SILENCE)
    return {
        "decisions": truth.numel(),
        "errors": wrong.sum().item(),
        "moves": moving.sum().item(),
        "missed_moves": (moving & (action == HOLD)).sum().item(),
        "wrong_direction": (moving & wrong & (action != HOLD)).sum().item(),
        "false_moves": (~moving & wrong).sum().item(),
        "interruptions": stop.sum().item(),
        "ignored_interruptions": (stop & wrong[:, 1:]).sum().item(),
        "remembered_move_cases": memory.sum().item(),
        "memory_errors": (memory & wrong).sum().item(),
    }


def validation_batches(device: torch.device, count: int):
    rng = torch.Generator(device=device).manual_seed(EVAL_SEED)
    for start in range(0, count, 256):
        yield simulate(min(count - start, 256), rng, shifted=True)


@torch.inference_mode()
def evaluate(model: Policy, batches) -> dict:
    model.eval()
    totals = {}
    # The same trajectories go through all five paths, including every prefix.
    for batch in batches:
        v, a = batch.screen, batch.sound
        prediction = model(v, a).argmax(-1)
        outputs = {
            "policy": prediction,
            "explicit_algorithm": reference(v, a),
            "silent": model(v, torch.zeros_like(a)).argmax(-1),
            "blank": model(torch.zeros_like(v), a).argmax(-1),
            "hold": torch.zeros_like(prediction),
        }
        for name, output in outputs.items():
            for key, value in measure(output, batch).items():
                group = totals.setdefault(name, {})
                group[key] = group.get(key, 0) + value
    return totals


def synchronize(device):
    if device.type == "cuda":
        torch.cuda.synchronize(device)


@torch.inference_mode()
def latency(model: Policy, device: torch.device, trials: int) -> dict:
    """Single window, already resident inputs. Excludes decode and Host work."""
    rng = torch.Generator(device=device).manual_seed(EVAL_SEED + 1)
    batch = simulate(1, rng)
    for _ in range(10):
        model(batch.screen, batch.sound)
    synchronize(device)
    elapsed = []
    for _ in range(trials):
        begin = perf_counter()
        model(batch.screen, batch.sound)[0, -1].argmax().item()
        elapsed.append((perf_counter() - begin) * 1e6)
    elapsed.sort()
    return {
        "calls": trials,
        **{f"p{p}": round(elapsed[(trials * p + 99) // 100 - 1], 1) for p in (50, 95, 99, 100)},
    }


def train(args):
    device = torch.device(args.device)
    torch.manual_seed(args.seed)
    if device.type == "cuda":
        torch.cuda.set_device(device)
        torch.cuda.reset_peak_memory_stats(device)
    rng = torch.Generator(device=device).manual_seed(args.seed)
    # Keep cue, motion and phase draws paired with the fixed-noise control.
    noise_rng = torch.Generator(device=device).manual_seed(args.seed + 1)
    model = Policy(args.hidden).to(device)
    if args.bright_start:
        model.start_bright()
    optimizer = torch.optim.AdamW(model.parameters(), lr=0.003)
    schedule = torch.optim.lr_scheduler.CosineAnnealingLR(optimizer, args.steps, eta_min=0.0003)
    synchronize(device)
    started = perf_counter()
    for step in range(1, args.steps + 1):
        width = None
        if args.vary_noise:
            variation = torch.rand(args.batch, STEPS, 1, device=device, generator=noise_rng)
            width = (variation - 0.2).clamp_min(0.0) * 0.09
        episode = simulate(args.batch, rng, noise_width=width)
        scores = model(episode.screen, episode.sound)
        loss = F.cross_entropy(scores.flatten(0, 1), episode.target.flatten())
        optimizer.zero_grad(set_to_none=True)
        loss.backward()
        torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0, error_if_nonfinite=True)
        optimizer.step()
        schedule.step()
        if step in (1, args.steps) or step % 250 == 0:
            print(f"step={step} train_loss={loss.item():.6f}", flush=True)
    synchronize(device)
    seconds = perf_counter() - started
    report = {
        "seed": args.seed, "steps": args.steps, "batch": args.batch, "bright_start": args.bright_start,
        "vary_noise": args.vary_noise,
        "hidden": args.hidden, "parameters": sum(p.numel() for p in model.parameters()),
        "torch": str(torch.__version__), "device": str(device),
        "train_seconds": round(seconds, 3), "eval_seed": EVAL_SEED,
        "validation": evaluate(model, validation_batches(device, args.eval)),
        "inference_us": latency(model, device, args.trials),
    }
    if device.type == "cuda":
        report["peak_allocated_bytes"] = torch.cuda.max_memory_allocated(device)
    if args.out:
        # A fresh directory for each run keeps the judge and weights together.
        args.out.mkdir(parents=True, exist_ok=False)
        torch.save({"hidden": args.hidden, "state": model.state_dict()}, args.out / "policy.pt")
        (args.out / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf8")
    print(json.dumps(report, sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--device", default="cpu", help="cpu or a specific device, e.g. cuda:0")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--seed", type=int, default=17)
    parser.add_argument("--steps", type=int, default=1500)
    parser.add_argument("--batch", type=int, default=128)
    parser.add_argument("--hidden", type=int, default=48)
    parser.add_argument("--bright-start", action="store_true")
    parser.add_argument("--vary-noise", action="store_true")
    parser.add_argument("--eval", type=int, default=4096)
    parser.add_argument("--trials", type=int, default=200)
    args = parser.parse_args()
    if min(args.steps, args.batch, args.hidden, args.eval, args.trials) < 1:
        parser.error("sizes and iteration counts must be positive")
    if args.seed in (EVAL_SEED, EVAL_SEED + 1, JUDGE_SEED):
        parser.error("evaluation seeds are reserved")
    if args.out and args.out.exists():
        parser.error("use a fresh output directory")
    train(args)


if __name__ == "__main__":
    main()
