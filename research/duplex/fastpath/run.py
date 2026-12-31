"""Reproducible Ring2 text/audio fast-path baseline.

This runner deliberately separates four things that are easy to conflate in a
full-duplex experiment. A rule classifier, an optional tiny text model, a
voice receipt state machine, and an offline audio-queue timing replay are
measured independently. Audio is generated in memory and transcripts are
fixtures. This is a control-path experiment, not an ASR quality benchmark.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import sys
import time
from array import array
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[3]
INTENT_DIR = ROOT / "research" / "duplex" / "intent"
REPLAY_DIR = ROOT / "research" / "duplex" / "replay"
FIXTURE_PATH = Path(__file__).resolve().parent / "fixtures" / "basic.json"
sys.path.insert(0, str(INTENT_DIR))
sys.path.insert(0, str(REPLAY_DIR))
import fit  # type: ignore  # noqa: E402
import replay  # type: ignore  # noqa: E402

SCHEMA = "hyperreactor.ring2.fastpath/1"
SEED = 20261231
LABELS = fit.LABELS

# The keywords are intentionally conservative. A rule match is advisory and
# never grants a Trigger right or calls VoiceGate by itself.
STOP_WORDS = ("stop", "pause", "wait", "hold on", "停", "暂停", "安静", "别说", "别停")
REDIRECT_WORDS = ("actually", "instead", "switch", "start over", "改", "换", "重新", "不是", "改成")
QUERY_WORDS = ("?", "吗", "什么", "为何", "为什么", "怎么", "哪里", "how ", "why ", "where ", "which ")


FIXTURE_SCHEMA = "hyperreactor.ring2.fastpath.fixture/1"
RECEIPTS = {"queued", "finalized", "rejected"}


def _unique_pairs(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate fixture key")
    return result


def _exact_keys(value: Any, expected: set[str], label: str) -> None:
    if not isinstance(value, dict) or set(value) != expected:
        raise ValueError(f"invalid {label} keys")


def validate_gate_fixtures(value: Any) -> list[dict[str, Any]]:
    """Validate a public replay fixture before it can affect a report."""
    _exact_keys(value, {"schema", "fixtures"}, "fixture manifest")
    if value["schema"] != FIXTURE_SCHEMA:
        raise ValueError("unsupported fixture schema")
    fixtures = value["fixtures"]
    if not isinstance(fixtures, list) or not 1 <= len(fixtures) <= 32:
        raise ValueError("fixture count must be 1..32")
    fixture_ids: set[str] = set()
    for fixture in fixtures:
        _exact_keys(
            fixture,
            {"id", "active_task", "events", "expected_receipts", "expected_interruption", "expected_correction"},
            "fixture",
        )
        if not isinstance(fixture["id"], str) or not fixture["id"]:
            raise ValueError("fixture id must be non-empty")
        if fixture["id"] in fixture_ids:
            raise ValueError("fixture ids must be unique")
        fixture_ids.add(fixture["id"])
        if not isinstance(fixture["active_task"], str) or not fixture["active_task"]:
            raise ValueError("active_task must be non-empty")
        events = fixture["events"]
        if not isinstance(events, list) or not 1 <= len(events) <= 64:
            raise ValueError("event count must be 1..64")
        receipts = fixture["expected_receipts"]
        if not isinstance(receipts, list) or len(receipts) != len(events):
            raise ValueError("expected_receipts must match event count")
        if any(not isinstance(item, str) or item not in RECEIPTS for item in receipts):
            raise ValueError("unsupported expected receipt")
        if not isinstance(fixture["expected_interruption"], bool) or not isinstance(
            fixture["expected_correction"], bool
        ):
            raise ValueError("expected outcomes must be bool")
        previous_seq = 0
        previous_at = -1
        for event in events:
            _exact_keys(event, {"utterance_id", "seq", "text", "final", "audio", "at_ms"}, "event")
            if type(event["utterance_id"]) is not int or event["utterance_id"] <= 0:
                raise ValueError("utterance_id must be positive")
            if type(event["seq"]) is not int or event["seq"] <= previous_seq:
                raise ValueError("event seq must increase")
            previous_seq = event["seq"]
            if not isinstance(event["text"], str) or not event["text"].strip():
                raise ValueError("event text must be non-empty")
            if not isinstance(event["final"], bool) or not isinstance(event["audio"], str) or event["audio"] not in {"speech", "silence"}:
                raise ValueError("invalid event final/audio fields")
            if type(event["at_ms"]) is not int or event["at_ms"] < previous_at:
                raise ValueError("event at_ms must be monotonic")
            previous_at = event["at_ms"]
    return fixtures


def load_gate_fixtures(path: Path = FIXTURE_PATH) -> tuple[list[dict[str, Any]], str]:
    raw = path.read_bytes()
    if len(raw) > 1 << 20:
        raise ValueError("fixture exceeds 1 MiB")
    manifest = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_pairs)
    fixtures = validate_gate_fixtures(manifest)
    return fixtures, hashlib.sha256(raw).hexdigest()


# These public, synthetic utterances include quoted words and correction forms.
GATE_FIXTURES, GATE_FIXTURE_SHA256 = load_gate_fixtures()


def canonical(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def digest(value: Any) -> str:
    return hashlib.sha256(canonical(value).encode("utf-8")).hexdigest()


def rule_label(text: str) -> str:
    """Return an advisory label with explicit conservative priority."""
    lowered = text.casefold()
    # A redirect has priority over a quoted or negated stop word. This avoids
    # turning “the sign says stop” into a barge-in.
    if any(word in lowered for word in REDIRECT_WORDS):
        return "redirect"
    if any(word in lowered for word in STOP_WORDS):
        if "sign says stop" in lowered or "说停车" in lowered:
            return "none"
        return "stop"
    if any(word in lowered for word in QUERY_WORDS):
        return "query"
    return "none"


def metrics(rows: list[tuple[int, str]], predictions: list[str]) -> dict[str, Any]:
    true = [LABELS[label] for label, _ in rows]
    correct = sum(a == b for a, b in zip(true, predictions))
    stop_misses = sum(a == "stop" and b != "stop" for a, b in zip(true, predictions))
    false_interruptions = sum(a != "stop" and b == "stop" for a, b in zip(true, predictions))
    redirect_misses = sum(a == "redirect" and b != "redirect" for a, b in zip(true, predictions))
    wrong_redirects = sum(a != "redirect" and b == "redirect" for a, b in zip(true, predictions))
    return {
        "rows": len(rows),
        "correct": correct,
        "accuracy": correct / len(rows),
        "missed_stops": stop_misses,
        "false_interruptions": false_interruptions,
        "missed_redirects": redirect_misses,
        "wrong_redirects": wrong_redirects,
        "abstentions": 0,
    }


def load_rows() -> list[tuple[int, str]]:
    return fit.rows((INTENT_DIR / "demo.tsv").read_text(encoding="utf-8"))


def split_rows(rows: list[tuple[int, str]]) -> tuple[list[tuple[int, str]], list[tuple[int, str]]]:
    # Every fourth row is held out. The split is fixed and visible in the
    # manifest, avoiding an accidental train/eval overlap.
    train = [row for i, row in enumerate(rows) if i % 4]
    test = [row for i, row in enumerate(rows) if i % 4 == 0]
    return train, test


def dense_features(rows: list[tuple[int, str]], torch: Any) -> Any:
    width = fit.WIDTH
    x = torch.zeros((len(rows), width), dtype=torch.float32)
    for row, (_, text) in zip(x, rows):
        ids = fit.features(text)
        if not ids:
            continue
        indices = torch.tensor(ids, dtype=torch.long)
        row.scatter_add_(0, indices, torch.ones(len(ids), dtype=torch.float32))
        row.div_(math.sqrt(len(ids)))
    return x


def train_model(train: list[tuple[int, str]], device: str, seed: int, epochs: int) -> tuple[Any, dict[str, Any]]:
    import torch
    from torch import nn

    os.environ.setdefault("CUBLAS_WORKSPACE_CONFIG", ":4096:8")
    torch.manual_seed(seed)
    torch.use_deterministic_algorithms(True)
    x = dense_features(train, torch).to(device)
    y = torch.tensor([label for label, _ in train], dtype=torch.long, device=device)
    net = nn.Linear(fit.WIDTH, len(LABELS), bias=True).to(device)
    optimizer = torch.optim.AdamW(net.parameters(), lr=0.03, weight_decay=0.01)
    for _ in range(epochs):
        optimizer.zero_grad(set_to_none=True)
        loss = nn.functional.cross_entropy(net(x), y, label_smoothing=0.01)
        loss.backward()
        optimizer.step()
    return net, {"train_rows": len(train), "epochs": epochs, "final_loss": float(loss.detach().cpu())}


def model_predict(net: Any, rows: list[tuple[int, str]], device: str) -> list[str]:
    import torch

    x = dense_features(rows, torch).to(device)
    with torch.inference_mode():
        values = net(x).argmax(dim=1).detach().cpu().tolist()
    return [LABELS[index] for index in values]


def percentile(values: list[int], q: float) -> int:
    if not values:
        return 0
    values = sorted(values)
    index = min(len(values) - 1, math.ceil(q * len(values)) - 1)
    return values[index]


def timed_rule(rows: list[tuple[int, str]], repeats: int = 1000) -> dict[str, int]:
    for _, text in rows:
        rule_label(text)
    values: list[int] = []
    for i in range(repeats):
        _, text = rows[i % len(rows)]
        start = time.perf_counter_ns()
        rule_label(text)
        values.append(time.perf_counter_ns() - start)
    return {"p50_ns": percentile(values, .50), "p95_ns": percentile(values, .95), "p99_ns": percentile(values, .99), "samples": len(values)}


def timed_model(net: Any, rows: list[tuple[int, str]], device: str, repeats: int = 1000) -> dict[str, int]:
    import torch

    x = dense_features([rows[0]], torch).to(device)
    for _ in range(20):
        net(x)
    if device.startswith("cuda"):
        torch.cuda.synchronize()
    values: list[int] = []
    for i in range(repeats):
        x = dense_features([rows[i % len(rows)]], torch).to(device)
        start = time.perf_counter_ns()
        net(x).argmax(dim=1).item()
        if device.startswith("cuda"):
            torch.cuda.synchronize()
        values.append(time.perf_counter_ns() - start)
    return {"p50_ns": percentile(values, .50), "p95_ns": percentile(values, .95), "p99_ns": percentile(values, .99), "samples": len(values)}


def pcm16(kind: str, sample_rate: int = 16_000, duration_ms: int = 20) -> array:
    count = sample_rate * duration_ms // 1000
    if kind == "silence":
        return array("h", [0]) * count
    frequency = 440 if kind == "speech" else 0
    return array(
        "h",
        (int(8_000 * math.sin(2 * math.pi * frequency * i / sample_rate)) for i in range(count)),
    )


def audio_features(kind: str) -> dict[str, int]:
    samples = pcm16(kind)
    squares = sum(value * value for value in samples)
    peak = max((abs(value) for value in samples), default=0)
    crossings = sum((a < 0) != (b < 0) for a, b in zip(samples, samples[1:]))
    rms = math.isqrt(squares // max(1, len(samples)))
    return {"samples": len(samples), "rms": rms, "peak": peak, "zero_crossings": crossings}


def simulate_gate(fixtures: list[dict[str, Any]] = GATE_FIXTURES) -> dict[str, Any]:
    reports = []
    for fixture in fixtures:
        finalized: set[int] = set()
        receipts: list[str] = []
        labels: list[str] = []
        interrupted = False
        corrected = False
        active = fixture["active_task"]
        for event in fixture["events"]:
            uid = event["utterance_id"]
            if uid in finalized:
                receipts.append("rejected")
                continue
            labels.append(rule_label(event["text"]))
            if event["final"]:
                finalized.add(uid)
                receipts.append("finalized")
                if labels[-1] == "stop":
                    active = None
                    interrupted = True
                elif labels[-1] == "redirect":
                    active = f"redirected:{uid}"
                    corrected = True
            else:
                receipts.append("queued")
        reports.append({
            "id": fixture["id"],
            "receipts": receipts,
            "labels": labels,
            "expected_receipts": fixture["expected_receipts"],
            "receipt_order_correct": receipts == fixture["expected_receipts"],
            "interruption_correct": interrupted == fixture["expected_interruption"],
            "correction_correct": corrected == fixture["expected_correction"],
            "active_after": active,
        })
    return {
        "fixtures": reports,
        "receipt_order_correct": all(item["receipt_order_correct"] for item in reports),
        "interruption_correct": all(item["interruption_correct"] for item in reports),
        "correction_correct": all(item["correction_correct"] for item in reports),
    }


def environment(device: str, seed: int, argv: list[str]) -> dict[str, Any]:
    result: dict[str, Any] = {
        "python": platform.python_version(),
        "platform": platform.platform(),
        "device_requested": device,
        "seed": seed,
        "argv": argv,
    }
    try:
        import torch
        result.update({
            "torch": torch.__version__,
            "cuda_available": bool(torch.cuda.is_available()),
            "cuda_count": int(torch.cuda.device_count()),
            "cuda_device": torch.cuda.get_device_name(0) if torch.cuda.is_available() else None,
        })
    except ImportError:
        result["torch"] = None
    return result


def deterministic_payload(result: dict[str, Any]) -> dict[str, Any]:
    """Select result fields that should match across hosts."""
    fixture = result["fixture"]
    payload: dict[str, Any] = {
        "schema": result["schema"],
        "fixture": {
            "intent": fixture["intent"],
            "gate": fixture["gate"],
            "gate_sha256": fixture["gate_sha256"],
            "seed": fixture["seed"],
        },
        "audio": result["audio"],
        "gate": result["gate"],
        "replay": result["replay"],
        "rule_metrics": result["rule"]["metrics"],
    }
    if "model" in result and "metrics" in result["model"]:
        payload["model_metrics"] = result["model"]["metrics"]
    return payload


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--device", default="cpu")
    parser.add_argument("--seed", type=int, default=SEED)
    parser.add_argument("--epochs", type=int, default=40)
    parser.add_argument("--out-dir", type=Path)
    parser.add_argument("--no-model", action="store_true")
    parser.add_argument("--fixture", type=Path, default=FIXTURE_PATH,
                        help="validated JSON text/voice replay fixture")
    args = parser.parse_args(argv)
    if args.epochs < 1 or args.epochs > 500:
        parser.error("epochs must be 1..500")
    try:
        fixtures, fixture_sha256 = load_gate_fixtures(args.fixture)
    except (OSError, UnicodeError, json.JSONDecodeError, ValueError) as error:
        parser.error(f"invalid fixture: {error}")
    rows = load_rows()
    train, test = split_rows(rows)
    result: dict[str, Any] = {
        "schema": SCHEMA,
        "fixture": {
            "intent": "research/duplex/intent/demo.tsv",
            "gate": fixtures,
            "gate_path": str(args.fixture),
            "gate_sha256": fixture_sha256,
            "seed": args.seed,
        },
        "environment": environment(args.device, args.seed, sys.argv),
        "rule": {
            "metrics": metrics(test, [rule_label(text) for _, text in test]),
            "all_rows": metrics(rows, [rule_label(text) for _, text in rows]),
            "latency": timed_rule(test),
        },
        "audio": {kind: audio_features(kind) for kind in ("silence", "speech")},
        "gate": simulate_gate(fixtures),
        "replay": [replay.replay(turn) for turn in json.loads((REPLAY_DIR / "example.json").read_text(encoding="utf-8"))],
        "stop_conditions": [
            "Do not train a larger model unless it improves held-out interruption/correction errors and p95 latency under the rule baseline budget.",
            "Treat this synthetic transcript/audio fixture as pipeline evidence only, never as ASR or live microphone accuracy.",
        ],
    }
    if not args.no_model:
        try:
            import torch
            net, training = train_model(train, args.device, args.seed, args.epochs)
            prediction = model_predict(net, test, args.device)
            result["model"] = {"training": training, "metrics": metrics(test, prediction), "latency": timed_model(net, test, args.device)}
            if args.out_dir:
                args.out_dir.mkdir(parents=True, exist_ok=True)
                checkpoint = args.out_dir / "ring2_text_intent.pt"
                torch.save({"schema": SCHEMA, "seed": args.seed, "labels": LABELS, "state_dict": net.state_dict()}, checkpoint)
                result["model"]["checkpoint"] = {"path": str(checkpoint), "sha256": hashlib.sha256(checkpoint.read_bytes()).hexdigest(), "bytes": checkpoint.stat().st_size}
        except ImportError:
            result["model"] = {"skipped": "torch unavailable"}
    # Exclude host timing, Python/torch versions and checkpoint paths from the
    # replay digest. Those fields are expected to differ across machines.
    result["determinism_digest"] = digest(deterministic_payload(result))
    if args.out_dir:
        args.out_dir.mkdir(parents=True, exist_ok=True)
        output = args.out_dir / "result.json"
        output.write_text(canonical(result) + "\n", encoding="utf-8")
        result["result_path"] = str(output)
    print(canonical(result))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
