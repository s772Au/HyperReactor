#!/usr/bin/env python3
"""Opt-in real-GPU evidence collector for the local detector worker prototype.

Runs ONLY on explicit operator invocation with an external, pinned checkpoint.
It never downloads weights and never writes images to the repository.  The output
is a sanitized JSON summary: ready metadata, structured detections, timings/VRAM
and typed startup refusals; no raw pixels, base64, local paths or weight bytes.

    python tools/local_detector/collect_gpu_evidence.py \
        --weights <external-cache>/ssdlite320_mobilenet_v3_large_coco-a79551df.pth \
        --runs 6 --vram-budget-mib 512 --out <external-scratch>/gpu-evidence.json

This is pipeline smoke evidence on a procedural icon scene, NOT UI accuracy,
throughput, latency SLA, co-residency or a long-run stability claim.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import math
import os
import platform
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import detector_protocol as proto
import make_fixture
from _proc_harness import REAL_WORKER, WorkerProcess

READY_TIMEOUT = 180.0
REQUEST_TIMEOUT = 60.0
PHONE_ICON_BOX = (278.0, 118.0, 383.0, 339.0)


def now_ms() -> int:
    return int(time.time() * 1000)


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def require(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


def iou_xyxy(a: list[float], b: tuple[float, float, float, float]) -> float:
    ix1, iy1 = max(a[0], b[0]), max(a[1], b[1])
    ix2, iy2 = min(a[2], b[2]), min(a[3], b[3])
    inter = max(0.0, ix2 - ix1) * max(0.0, iy2 - iy1)
    area_a = max(0.0, a[2] - a[0]) * max(0.0, a[3] - a[1])
    area_b = max(0.0, b[2] - b[0]) * max(0.0, b[3] - b[1])
    union = area_a + area_b - inter
    return 0.0 if union <= 0.0 else inter / union


def ms_stats(values: list[float]) -> dict:
    if not values:
        return {"count": 0, "min": None, "p50": None, "p95": None, "max": None}
    ordered = sorted(values)
    def nearest(q: float) -> float:
        return ordered[min(len(ordered) - 1, max(0, math.ceil(q * len(ordered)) - 1))]
    return {
        "count": len(ordered), "min": round(ordered[0], 3), "p50": round(nearest(0.5), 3),
        "p95": round(nearest(0.95), 3), "max": round(ordered[-1], 3),
    }


def validate_result(response: dict, request: dict, width: int, height: int, budget_mib: int) -> None:
    require(response.get("type") == "result", "response type is not result")
    require(response.get("status") == "ok", f"unexpected status {response.get('status')!r}")
    for key in ("request_id", "generation", "expires_at_ms"):
        require(response.get(key) == request[key], f"echo mismatch for {key}")
    require((response.get("width"), response.get("height")) == (width, height), "dimension echo mismatch")
    require(isinstance(response.get("completed_at_ms"), int) and response["completed_at_ms"] < request["expires_at_ms"], "completion must precede expiry")
    require(isinstance(response.get("latency_ms"), (int, float)) and response["latency_ms"] >= 0.0, "bad latency_ms")
    memory = response.get("memory") or {}
    require(memory.get("budget_mib") == budget_mib, "memory budget echo mismatch")
    require(0.0 <= memory.get("peak_allocated_mib", -1.0) <= budget_mib + 0.05, "peak allocated above budget")
    require(0.0 <= memory.get("reserved_mib", -1.0) <= budget_mib + 0.05, "reserved above budget")
    objects = response.get("objects")
    require(isinstance(objects, list) and len(objects) <= 32, "objects must be a list of at most 32")
    previous = None
    for obj in objects:
        require(set(obj) == {"label", "label_id", "confidence", "bbox"}, "unexpected object keys")
        require(obj["label"] in proto.CLASS_ID_BY_NAME, "unknown label emitted")
        require(obj["label_id"] == proto.CLASS_ID_BY_NAME[obj["label"]], "label/label_id mismatch")
        require(isinstance(obj["confidence"], (int, float)) and obj["confidence"] == obj["confidence"] and obj["confidence"] not in (float("inf"), float("-inf")), "non-finite confidence")
        require(0.30 <= obj["confidence"] <= 1.0, "confidence outside configured range")
        if previous is not None:
            require(obj["confidence"] <= previous, "objects are not sorted descending")
        previous = obj["confidence"]
        box = obj["bbox"]
        require(isinstance(box, list) and len(box) == 4 and all(isinstance(v, (int, float)) and v == v and abs(v) != float("inf") for v in box), "bad bbox numbers")
        require(0.0 <= box[0] < box[2] <= width and 0.0 <= box[1] < box[3] <= height, "bbox outside frame")
    json.dumps(response, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def collect_protocol(weights: str, budget_mib: int, runs: int) -> tuple[dict, dict, dict, bytes, str]:
    image = make_fixture.render_synthetic_scene()
    width, height = image.size
    raw = make_fixture.rgba8_bytes(image)
    b64 = base64.b64encode(raw).decode("ascii")
    fixture = {
        "description": make_fixture.DESCRIPTION, "width": width, "height": height,
        "rgba8_sha256": hashlib.sha256(raw).hexdigest(), "png_sha256": make_fixture.png_sha256(image),
    }
    request_results: list[dict] = []
    expired_record: dict = {}
    ready: dict = {}
    spawn_wall_ms = 0.0
    started = time.perf_counter()
    proc = WorkerProcess(REAL_WORKER, ["--weights", weights, "--vram-budget-mib", str(budget_mib)])
    try:
        ready = proc.read_json(timeout=READY_TIMEOUT)
        spawn_wall_ms = round((time.perf_counter() - started) * 1000.0, 2)
        require(ready.get("type") == "ready", "worker did not announce ready")
        require(ready.get("protocol") == proto.PROTOCOL, "ready protocol mismatch")
        require(ready.get("engine") == proto.ENGINE, "ready engine mismatch")
        require(ready.get("model_sha256") == proto.MODEL_SHA256, "ready model_sha256 mismatch")
        require(ready.get("weights_bytes") == proto.MODEL_BYTES, "ready weights_bytes mismatch")
        require(ready.get("classes_count") == 80, "ready classes_count mismatch")
        require(ready.get("device", "").startswith("cuda:"), "ready device is not CUDA")
        require(ready.get("cpu_fallback") is False, "ready must declare cpu_fallback false")
        require(ready.get("vram", {}).get("budget_mib") == budget_mib, "ready VRAM budget mismatch")

        expired_req = {
            "type": "detect", "request_id": "gpu-evidence-expired", "generation": 9001,
            "expires_at_ms": now_ms() - 1000,
            "image": {"format": "rgba8", "width": width, "height": height, "data": b64},
        }
        proc.send_json(expired_req)
        expired = proc.read_json(timeout=REQUEST_TIMEOUT)
        require(expired.get("status") == "expired" and expired.get("reason") == "expired_before_inference", "expired request was not refused as expected")
        require("objects" not in expired and "completed_at_ms" not in expired, "expired result must not contain objects/completed")
        require(all(expired.get(k) == expired_req[k] for k in ("request_id", "generation", "expires_at_ms")), "expired echo mismatch")
        require(proc.proc.poll() is None, "worker died after expired request")
        expired_record = {
            "request_id": expired["request_id"], "generation": expired["generation"], "status": expired["status"],
            "reason": expired["reason"], "expires_at_ms": expired["expires_at_ms"], "observed_at_ms": expired["observed_at_ms"],
            "echo_ok": True, "has_objects": False, "same_child_still_alive": True,
        }
        for index in range(runs):
            request = {
                "type": "detect", "request_id": f"gpu-evidence-{index}", "generation": index + 1,
                "expires_at_ms": now_ms() + 60000,
                "image": {"format": "rgba8", "width": width, "height": height, "data": b64},
            }
            before = time.perf_counter()
            proc.send_json(request)
            line = proc.read_raw_line(timeout=REQUEST_TIMEOUT)
            wall_ms = round((time.perf_counter() - before) * 1000.0, 2)
            require(line is not None, "worker stdout ended during a request")
            require(proc.proc.poll() is None, "worker exited during sequential requests")
            raw_line = line + b"\n"
            require(b64.encode("ascii") not in raw_line, "worker echoed request base64")
            require(raw[:32] not in raw_line, "worker echoed raw frame bytes")
            response = json.loads(line.decode("utf-8"))
            validate_result(response, request, width, height, budget_mib)
            request_results.append({
                "run": index, "request_id": request["request_id"], "generation": request["generation"],
                "status": response["status"], "echo_ok": True, "width": response["width"], "height": response["height"],
                "completed_at_ms": response["completed_at_ms"], "expires_at_ms": response["expires_at_ms"],
                "objects": response["objects"], "object_count": len(response["objects"]),
                "latency_ms": response["latency_ms"], "memory": response["memory"], "wall_ms": wall_ms,
            })
        proc.send_json({"type": "shutdown"})
        require(proc.read_raw_line(timeout=5) is None, "worker emitted output after shutdown")
        shutdown_exit = proc.wait(timeout=10)
        require(shutdown_exit == 0, "worker shutdown exit code is not zero")
    finally:
        proc.cleanup()

    protocol_runs = {
        "spawn_wall_ms": spawn_wall_ms,
        "ready": ready,
        "expired_before_inference": expired_record,
        "requests": request_results,
        "shutdown_exit_code": shutdown_exit,
        "single_child_process_for_expired_and_all_runs": True,
        "all_runs_ok": len(request_results) == runs and all(r["status"] == "ok" for r in request_results),
        "all_echo_ok": all(r["echo_ok"] for r in request_results),
    }
    return protocol_runs, fixture, ready, raw, b64


def summarize(runs: list[dict], ready: dict) -> dict:
    walls = [run["wall_ms"] for run in runs]
    latencies = [run["latency_ms"] for run in runs]
    warm_walls = walls[1:]
    warm_latencies = latencies[1:]
    labels_seen = sorted({obj["label"] for run in runs for obj in run["objects"]})
    phone_confidences = [max(obj["confidence"] for obj in run["objects"] if obj["label"] == "cell phone") for run in runs if any(obj["label"] == "cell phone" for obj in run["objects"])]
    phone_ious = [round(iou_xyxy(obj["bbox"], PHONE_ICON_BOX), 4) for run in runs for obj in run["objects"] if obj["label"] == "cell phone"]
    return {
        "runs": len(runs),
        "all_runs_ok": all(run["status"] == "ok" for run in runs),
        "object_counts": [run["object_count"] for run in runs],
        "labels_seen": labels_seen,
        "cell_phone_detected_runs": len(phone_confidences),
        "cell_phone_confidences": phone_confidences,
        "cell_phone_iou_vs_procedural_phone_icon": phone_ious,
        "note_on_cell_phone": "These are detections on the procedural fixture only; the basketball is misclassified as clock at this runtime/threshold. Not UI accuracy.",
        "wall_ms_including_pipe_and_parent_json": walls,
        "wall_ms_stats": ms_stats(walls),
        "warm_wall_ms_stats_excluding_first_request": ms_stats(warm_walls),
        "worker_latency_ms": latencies,
        "worker_latency_ms_stats": ms_stats(latencies),
        "warm_worker_latency_ms_stats_excluding_first_request": ms_stats(warm_latencies),
        "max_peak_allocated_mib": max((run["memory"]["peak_allocated_mib"] for run in runs), default=None),
        "max_reserved_mib": max((run["memory"]["reserved_mib"] for run in runs), default=None),
        "ready_vram": ready.get("vram"),
        "load_ms": ready.get("load_ms"),
        "warmup": ready.get("warmup"),
    }


def refusal_probe(name: str, weights: str, extra_args: list[str], expected_codes: set[str], expected_exits: set[int],
                  env: dict[str, str] | None = None) -> dict:
    args = ["--weights", weights, *extra_args]
    proc = WorkerProcess(REAL_WORKER, args, env=env)
    started = time.perf_counter()
    try:
        line = proc.read_json(timeout=READY_TIMEOUT)
        wall_ms = round((time.perf_counter() - started) * 1000.0, 2)
        serialized = json.dumps(line, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
        require(line.get("type") == "startup_error", f"{name}: expected typed startup_error, got {line.get('type')!r}")
        require(line.get("code") in expected_codes, f"{name}: unexpected code {line.get('code')!r}")
        require(line.get("protocol") == proto.PROTOCOL, f"{name}: protocol mismatch")
        require(line.get("cpu_fallback") is False and line.get("retry_local") is False, f"{name}: refusal must disable CPU fallback/retry")
        require("Traceback" not in serialized, f"{name}: traceback text in refusal")
        require(weights not in serialized and str(Path(weights).parent) not in serialized, f"{name}: local weights path leaked")
        require("base64" not in serialized.lower(), f"{name}: base64 mention in refusal")
        require(proc.read_raw_line(timeout=5) is None, f"{name}: startup refusal emitted another line after startup_error")
        exit_code = proc.wait(timeout=30)
        require(exit_code in expected_exits, f"{name}: unexpected exit code {exit_code}")
    finally:
        proc.cleanup()
    return {
        "probe": name, "exit_code": exit_code, "wall_ms": wall_ms,
        "startup_error": line,
    }


def collect_refusals(weights: str, temp_dir: Path) -> list[dict]:
    results: list[dict] = []
    env_hidden = os.environ.copy()
    env_hidden["CUDA_VISIBLE_DEVICES"] = "-1"
    results.append(refusal_probe("cuda_hidden", weights, ["--vram-budget-mib", "512"], {"cuda_unavailable"}, {2}, env=env_hidden))
    results.append(refusal_probe("budget_above_free_vram", weights, ["--vram-budget-mib", "100000"], {"vram_insufficient"}, {3}))
    for budget in (4, 8, 16):
        results.append(refusal_probe(f"tiny_allocator_budget_{budget}mib", weights, ["--vram-budget-mib", str(budget)], {"cuda_oom", "vram_budget_exceeded"}, {6, 5}))
    original = Path(weights).read_bytes()
    require(len(original) == proto.MODEL_BYTES, "external weights length changed before refusal probes")
    missing = temp_dir / "absent.pth"
    truncated = temp_dir / "truncated.pth"
    truncated.write_bytes(original[:1024])
    tampered_bytes = bytearray(original)
    tampered_bytes[-1] ^= 0x01
    tampered = temp_dir / "tampered-same-size.pth"
    tampered.write_bytes(bytes(tampered_bytes))
    results.append(refusal_probe("weights_missing", str(missing), [], {"model_missing"}, {4}))
    results.append(refusal_probe("weights_truncated_1024_bytes", str(truncated), [], {"model_checksum_mismatch"}, {4}))
    results.append(refusal_probe("weights_tampered_same_size", str(tampered), [], {"model_checksum_mismatch"}, {4}))
    require(hashlib.sha256(Path(weights).read_bytes()).hexdigest() == proto.MODEL_SHA256, "external cache weights were modified")
    return results


def main() -> int:
    parser = argparse.ArgumentParser(description="Collect sanitized real-GPU local detector protocol evidence")
    parser.add_argument("--weights", required=True, help="external pinned .pth checkpoint path (never downloaded or committed)")
    parser.add_argument("--vram-budget-mib", type=int, default=proto.DEFAULT_VRAM_BUDGET_MIB)
    parser.add_argument("--runs", type=int, default=6)
    parser.add_argument("--out", default=None, help="optional external scratch path for the sanitized JSON evidence")
    args = parser.parse_args()
    if args.runs < 1 or args.runs > 100 or args.vram_budget_mib < 1:
        print("invalid arguments: need --runs 1..100 and --vram-budget-mib > 0", file=sys.stderr)
        return 2
    if not Path(args.weights).is_file():
        print("weights file does not exist at --weights; this collector never downloads", file=sys.stderr)
        return 2
    protocol_runs, fixture, ready, raw, b64 = collect_protocol(args.weights, args.vram_budget_mib, args.runs)
    summary = summarize(protocol_runs["requests"], ready)
    require(summary["runs"] == args.runs and summary["all_runs_ok"], "not all protocol runs succeeded")
    require(any(run["object_count"] > 0 for run in protocol_runs["requests"]), "no objects were reported in any run")
    with tempfile.TemporaryDirectory(prefix="hr-detector-refusal-probe-") as temp_name:
        refusals = collect_refusals(args.weights, Path(temp_name))
        require(temp_name not in json.dumps(refusals), "temporary local path leaked into refusal evidence")
    evidence = {
        "type": "evidence",
        "evidence": "local_detector_ssdlite320_gpu_protocol_smoke",
        "schema_version": 1,
        "protocol": proto.PROTOCOL,
        "generated_at_utc": utc_now(),
        "scope": (
            "Optional real-GPU smoke of the Python JSONL detector worker on a procedural Pillow icon scene. "
            "Proves one child process ready + expired-before + sequential detects + typed startup refusals. "
            "NOT real UI accuracy, throughput, latency SLA, long-run stability or OCR/ASR co-residency."
        ),
        "fixture": fixture,
        "environment": {
            "os": platform.platform(), "python": platform.python_version(),
            "torch": ready.get("torch"), "torchvision": ready.get("engine_version"),
            "torchvision_dist_version": ready.get("engine_dist_version"), "cuda_runtime": ready.get("cuda"),
            "device_name": ready.get("device_name"),
        },
        "collector_config": {"runs": args.runs, "vram_budget_mib": args.vram_budget_mib},
        "protocol_runs": protocol_runs,
        "summary": summary,
        "refusals": refusals,
        "privacy": {
            "contains_raw_pixels_or_base64": False,
            "contains_weight_bytes": False,
            "contains_local_paths": False,
            "weights_or_rendered_images_committed": False,
            "note": "Collector checked raw frame base64/prefix, external weights parent path and temporary directory do not appear in the serialized evidence.",
        },
    }
    serialized = json.dumps(evidence, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
    require(b64 not in serialized, "base64 frame leaked into evidence")
    require(raw[:16].decode("latin-1") not in serialized, "raw frame bytes leaked into evidence")
    require(str(Path(args.weights).resolve().parent) not in serialized and args.weights not in serialized, "weights path leaked into evidence")
    if args.out:
        out_path = Path(args.out).expanduser()
        tmp_path = out_path.with_name(out_path.name + ".tmp")
        with open(tmp_path, "w", encoding="utf-8", newline="\n") as handle:
            json.dump(evidence, handle, ensure_ascii=False, indent=2, allow_nan=False)
            handle.write("\n")
        os.replace(tmp_path, out_path)
    else:
        print(json.dumps(evidence, ensure_ascii=False, indent=2, allow_nan=False))
    low = {
        "evidence": evidence["evidence"], "runs": summary["runs"], "all_runs_ok": summary["all_runs_ok"],
        "object_counts": summary["object_counts"], "labels_seen": summary["labels_seen"],
        "cell_phone_detected_runs": summary["cell_phone_detected_runs"],
        "refusal_probes": [{"probe": r["probe"], "code": r["startup_error"]["code"], "exit_code": r["exit_code"]} for r in refusals],
        "canonical_compact_json_sha256": hashlib.sha256(serialized.encode("utf-8")).hexdigest(),
    }
    print(json.dumps(low, ensure_ascii=False, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
