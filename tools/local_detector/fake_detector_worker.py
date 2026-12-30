#!/usr/bin/env python3
"""Deterministic stdlib-only stand-in for detector_worker.py (same JSONL protocol).

This fake never imports torch/Pillow, never loads a model, never accesses a GPU
or reads --weights.  It exists for worker-protocol tests today and for a future
thin Rust bridge, so those can exercise ready/detect/expired/refused/malformed
flows on any machine.  Its objects are fixed fixtures, not model output; no
accuracy, latency or memory claim may be based on the fake.

Test-only hooks are off by default:
  --mode ok|refuse|hang|no-read    refuse: typed refused result and keep serving;
                                   hang: 30 s sleep after reading a valid request;
                                   no-read: emit ready then never read stdin.
  --delay-ms N                     sleep after --start-marker / before completion.
  --expire-after-inference        deterministically report expired_after_inference
                                   with no objects (observed_at_ms >= expires_at_ms).
  --refuse-code CODE               code for --mode refuse (default cuda_oom).
  --startup-refuse-code CODE       emit typed startup_error and exit --startup-exit-code.
  --startup-exit-code N            exit code with --startup-refuse-code (default 3).
  --start-marker PATH              atomically write pid/request/expiry just before delay.
  --lifecycle-log PATH             append JSONL ready/detect events (one ready per child).
  --dump-env PATH                  write the sorted environment key names, then exit path continues.
  --oversize-bytes N               emit one unterminated over-limit stdout line, then sleep.
  --ready-delay-ms N               sleep before announcing ready (startup timeout/cancel tests).
  --ready-at-unix-ms EPOCH_MS      wait until the wall clock reaches EPOCH_MS before announcing
                                   ready (precise startup-deadline boundary tests).
  --hold-result-ms N               sleep after computing a valid ok result and before emitting it,
                                   without rechecking expiry (deterministic delivery-time expiry).
  --stderr-bytes N                 write N bytes of single-line stderr filler plus a tail marker
                                   before ready (Rust bridge drain/bound tests).
  --shutdown-marker PATH           atomically write pid/event when a shutdown message is read.
  --result-busy-ms FLOAT           busy-wait until FLOAT ms after a valid detect request was
                                   received, then finish/emit a normal ok result. Precise
                                   deadline-boundary tests (never sleeps coarse timers).
  --flood-lines N                  after the first ok result, write N valid-sized extra stdout
                                   lines (expired-result JSON padded with spaces) to test the
                                   Rust bridge's bounded reader queue/backpressure.
  --flood-line-pad-bytes N         leading JSON whitespace padding per flood line (default 0).
  --flood-delay-ms N               sleep between the first ok result and the flood (default 0).
  --bad-ready KIND                 tamper ready: protocol, engine, engine_version, torch, cuda,
                                   device, device_name, budget, network, missing-vram, wrong-sha,
                                   weights-bytes, classes-count, max-objects, min-confidence,
                                   max-frame-bytes, missing-field, cpu-fallback, bare-cuda.
  --anomaly KIND                   tamper one result (applied from --anomaly-after N onward;
                                   default 0 = every eligible request):
       invalid_json, top_level_error_big_code, unknown_status, wrong_request_id,
       wrong_generation, wrong_expires, wrong_dimensions, missing_objects, missing_width,
       missing_echo, wrong_type, extra_top_level, bad_confidence, nan_confidence,
       inf_confidence, negative_confidence, bbox_reversed, bbox_out_of_bounds,
       bbox_zero_area, bbox_wrong_length, unknown_label, placeholder_label,
       label_id_mismatch, case_label, object_extra_field, too_many_objects,
       confidence_tie, confidence_increasing, completed_after_expiry,
       expired_with_objects, crash.
"""
from __future__ import annotations

import argparse
import copy
import json
import os
import platform
import sys
import time

try:
    from . import detector_protocol as proto
except ImportError:  # direct script execution
    import detector_protocol as proto

# Fixed fake objects: label, confidence, normalized xyxy rectangle.  Not real model output.
CANDIDATES: tuple[tuple[str, float, tuple[float, float, float, float]], ...] = (
    ("cell phone", 0.91, (0.25, 0.15, 0.55, 0.68)),
    ("laptop", 0.74, (0.05, 0.10, 0.45, 0.50)),
    ("person", 0.61, (0.50, 0.05, 0.95, 0.95)),
    ("cup", 0.42, (0.60, 0.55, 0.85, 0.80)),
    ("book", 0.33, (0.10, 0.60, 0.35, 0.85)),
    ("toothbrush", 0.17, (0.40, 0.72, 0.62, 0.90)),
)


def now_ms() -> int:
    return int(time.time() * 1000)


def emit(obj: dict) -> None:
    # allow_nan=True only so anomaly hooks can deliberately emit NaN/Infinity;
    # the normal fake path and the real worker never rely on it.
    sys.stdout.write(json.dumps(obj, ensure_ascii=False, separators=(",", ":"), allow_nan=True) + "\n")
    sys.stdout.flush()


def write_json_file(path: str, obj: dict) -> None:
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        json.dump(obj, handle, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
    os.replace(tmp, path)


def append_lifecycle(path: str | None, event: str, **fields) -> None:
    if not path:
        return
    entry = {"event": event, "pid": os.getpid(), **fields}
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(entry, ensure_ascii=False, separators=(",", ":"), allow_nan=False) + "\n")


def scaled_box(width: int, height: int, fractions: tuple[float, float, float, float]) -> list[int]:
    fx1, fy1, fx2, fy2 = fractions
    x1 = min(max(int(fx1 * width), 0), width - 1)
    y1 = min(max(int(fy1 * height), 0), height - 1)
    x2 = min(max(int(fx2 * width), x1 + 1), width)
    y2 = min(max(int(fy2 * height), y1 + 1), height)
    return [x1, y1, x2, y2]


def fake_objects(width: int, height: int, min_confidence: float, max_objects: int) -> list[dict]:
    selected = [item for item in CANDIDATES if item[1] >= min_confidence]
    selected.sort(key=lambda item: -item[1])
    objects: list[dict] = []
    for label, score, fractions in selected[:max_objects]:
        objects.append({
            "label": label, "label_id": proto.CLASS_ID_BY_NAME[label],
            "confidence": score, "bbox": scaled_box(width, height, fractions),
        })
    return objects


def default_ready(args: argparse.Namespace) -> dict:
    budget = int(args.vram_budget_mib)
    return {
        "type": "ready", "protocol": proto.PROTOCOL, "engine": proto.ENGINE,
        "engine_version": "fixture-fake", "engine_dist_version": "fixture-fake",
        "torch": "0", "cuda": "0", "python": platform.python_version(),
        "device": "cuda:0", "device_name": "deterministic fake worker (no GPU used)",
        "model_filename": proto.MODEL_FILENAME, "model_sha256": proto.MODEL_SHA256,
        "weights_bytes": proto.MODEL_BYTES, "model_license": proto.MODEL_LICENSE,
        "vram": {
            "budget_mib": budget, "allocated_mib": 0.0, "reserved_mib": 0.0,
            "peak_allocated_mib": 0.0, "free_mib": 7106.0, "total_mib": 8187.5,
            "free_mib_before_load": 7106.0,
        },
        "load_ms": 0.0,
        "warmup": {"runs": 1, "width": 320, "height": 320, "ms": 0.0},
        "classes_count": len(proto.COCO_CLASS_IDS),
        "min_confidence": float(args.min_confidence), "max_objects": int(args.max_objects),
        "max_dim": proto.MAX_DIM, "max_frame_bytes": int(args.max_frame_bytes),
        "network": "local_weights_only_downloads_disabled", "cpu_fallback": False,
    }


def tamper_ready(ready: dict, kind: str | None, args: argparse.Namespace) -> None:
    if not kind:
        return
    budget = int(args.vram_budget_mib)
    if kind == "protocol":
        ready["protocol"] = proto.PROTOCOL + 1
    elif kind == "engine":
        ready["engine"] = "other-engine"
    elif kind == "engine_version":
        ready["engine_version"] = ""
    elif kind == "torch":
        ready["torch"] = "not-a-version"
    elif kind == "cuda":
        ready["cuda"] = None
    elif kind == "device":
        ready["device"] = "cpu"
    elif kind == "device_name":
        ready["device_name"] = ""
    elif kind == "budget":
        ready["vram"]["budget_mib"] = budget + 1
    elif kind == "network":
        ready["network"] = "downloads_enabled"
    elif kind == "missing-vram":
        ready.pop("vram", None)
    elif kind == "wrong-sha":
        ready["model_sha256"] = "0" * 64
    elif kind == "weights-bytes":
        ready["weights_bytes"] = proto.MODEL_BYTES + 1
    elif kind == "classes-count":
        ready["classes_count"] = 90
    elif kind == "max-objects":
        ready["max_objects"] = int(args.max_objects) + 1
    elif kind == "min-confidence":
        ready["min_confidence"] = 2.0
    elif kind == "max-frame-bytes":
        ready["max_frame_bytes"] = int(args.max_frame_bytes) + 1
    elif kind == "missing-field":
        ready.pop("device_name", None)
    elif kind == "cpu-fallback":
        ready["cpu_fallback"] = True
    elif kind == "bare-cuda":
        ready["device"] = "cuda"
    else:
        raise SystemExit("unknown --bad-ready kind: " + kind)


def tamper_result(response: dict, kind: str | None, args: argparse.Namespace) -> dict | None:
    """Return the response to emit (or a raw passthrough) after applying one anomaly."""
    if not kind:
        return response
    if kind == "invalid_json":
        sys.stdout.write("this is not json\n")
        sys.stdout.flush()
        return None
    if kind == "crash":
        sys.stderr.write("fake-stderr-marker: detector fake crashed on purpose in a test\n")
        sys.stderr.flush()
        return {"__crash__": True}
    if kind == "top_level_error_big_code":
        # Huge but still below the default max_response_bytes: the bridge must
        # bound both the code and message it copies into an error string.
        return {"type": "error", "protocol": proto.PROTOCOL, "code": "A" * 200000, "message": "m" * 1000}
    if kind == "unknown_status":
        response["status"] = "maybe"
        return response
    if kind == "wrong_request_id":
        response["request_id"] = str(response.get("request_id", "")) + "-stale"
        return response
    if kind == "wrong_generation":
        response["generation"] = int(response.get("generation", 0)) + 1
        return response
    if kind == "wrong_expires":
        response["expires_at_ms"] = int(response.get("expires_at_ms", 0)) + 1
        return response
    if kind == "wrong_dimensions":
        response["width"] = int(response.get("width", 0)) + 1
        return response
    if kind == "missing_objects":
        response.pop("objects", None)
        return response
    if kind == "missing_width":
        response.pop("width", None)
        return response
    if kind == "missing_echo":
        response.pop("request_id", None)
        return response
    if kind == "wrong_type":
        response["type"] = "detection_ok"
        return response
    if kind == "extra_top_level":
        response["pixels"] = "not-a-real-frame"
        return response
    objects = response.get("objects")
    if not isinstance(objects, list) or not objects:
        objects = fake_objects(int(args.override_width), int(args.override_height), 0.0, 1)
        response["objects"] = objects
    first = objects[0]
    if kind == "bad_confidence":
        first["confidence"] = 1.5
    elif kind == "nan_confidence":
        first["confidence"] = float("nan")
    elif kind == "inf_confidence":
        first["confidence"] = float("inf")
    elif kind == "negative_confidence":
        first["confidence"] = -0.01
    elif kind == "bbox_reversed":
        x1, y1, x2, y2 = first["bbox"]
        first["bbox"] = [x2, y2, x1, y1]
    elif kind == "bbox_out_of_bounds":
        first["bbox"][2] = int(response.get("width", 0)) + 10
    elif kind == "bbox_zero_area":
        first["bbox"] = [first["bbox"][0], first["bbox"][1], first["bbox"][0], first["bbox"][1]]
    elif kind == "bbox_wrong_length":
        first["bbox"] = first["bbox"][:3]
    elif kind == "unknown_label":
        first["label"] = "unicorn"
    elif kind == "placeholder_label":
        first["label"] = "N/A"
        first["label_id"] = 12
    elif kind == "label_id_mismatch":
        first["label_id"] = 1 if first["label_id"] != 1 else 2
    elif kind == "case_label":
        first["label"] = first["label"].title()
    elif kind == "object_extra_field":
        first["pixels"] = "not-a-real-frame"
    elif kind == "too_many_objects":
        count = max(int(args.max_objects), 1) + 1
        response["objects"] = [copy.deepcopy(objects[0]) for _ in range(count)]
    elif kind == "confidence_tie":
        if len(objects) < 2:
            raise SystemExit("confidence_tie needs at least two objects; use default thresholds")
        low = min(float(objects[0]["confidence"]), float(objects[1]["confidence"]))
        objects[0]["confidence"] = low
        objects[1]["confidence"] = low
    elif kind == "confidence_increasing":
        if len(objects) < 2:
            raise SystemExit("confidence_increasing needs at least two objects; use default thresholds")
        objects[0]["confidence"], objects[1]["confidence"] = objects[1]["confidence"], objects[0]["confidence"]
    elif kind == "completed_after_expiry":
        response["completed_at_ms"] = int(response.get("expires_at_ms", 0))
    elif kind == "expired_with_objects":
        response = {
            "type": "result", "status": "expired",
            "request_id": response["request_id"], "generation": response["generation"],
            "expires_at_ms": response["expires_at_ms"], "reason": "expired_after_inference",
            "observed_at_ms": max(now_ms(), int(response["expires_at_ms"])),
            "objects": response["objects"],
        }
    else:
        raise SystemExit("unknown --anomaly kind: " + kind)
    return response


def main() -> int:
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="strict")
        sys.stderr.reconfigure(encoding="utf-8", errors="strict")
    except Exception:
        pass
    parser = argparse.ArgumentParser(description="Deterministic fake local detector worker (stdlib only; no GPU/model)")
    parser.add_argument("--weights", default=None, help="ignored by the fake; accepted for launch-line compatibility")
    parser.add_argument("--vram-budget-mib", type=int, default=proto.DEFAULT_VRAM_BUDGET_MIB)
    parser.add_argument("--min-confidence", type=float, default=proto.DEFAULT_MIN_CONFIDENCE)
    parser.add_argument("--max-objects", type=int, default=proto.DEFAULT_MAX_OBJECTS)
    parser.add_argument("--max-frame-bytes", type=int, default=proto.DEFAULT_MAX_FRAME_BYTES)
    parser.add_argument("--device-index", type=int, default=0)
    parser.add_argument("--mode", choices=["ok", "refuse", "hang", "no-read"], default="ok")
    parser.add_argument("--delay-ms", type=int, default=0)
    parser.add_argument("--expire-after-inference", action="store_true")
    parser.add_argument("--refuse-code", default="cuda_oom")
    parser.add_argument("--startup-refuse-code", default=None)
    parser.add_argument("--startup-exit-code", type=int, default=3)
    parser.add_argument("--start-marker", default=None)
    parser.add_argument("--dump-env", default=None)
    parser.add_argument("--oversize-bytes", type=int, default=0)
    parser.add_argument("--ready-delay-ms", type=int, default=0)
    parser.add_argument("--ready-at-unix-ms", type=int, default=0)
    parser.add_argument("--hold-result-ms", type=int, default=0)
    parser.add_argument("--stderr-bytes", type=int, default=0)
    parser.add_argument("--shutdown-marker", default=None)
    parser.add_argument("--result-busy-ms", type=float, default=0.0)
    parser.add_argument("--flood-lines", type=int, default=0)
    parser.add_argument("--flood-line-pad-bytes", type=int, default=0)
    parser.add_argument("--flood-delay-ms", type=int, default=0)
    parser.add_argument("--anomaly", default=None)
    parser.add_argument("--anomaly-after", type=int, default=0)
    parser.add_argument("--bad-ready", default=None)
    parser.add_argument("--lifecycle-log", default=None)
    args = parser.parse_args()
    # Filled once a valid request supplies the frame size; used only by anomaly hooks
    # when the regular result happened to contain no object.
    args.override_width = 0
    args.override_height = 0
    if (args.vram_budget_mib < 1 or args.max_frame_bytes < 1 or args.max_objects < 1
            or args.delay_ms < 0 or args.ready_delay_ms < 0 or args.ready_at_unix_ms < 0 or args.hold_result_ms < 0 or args.stderr_bytes < 0
            or args.result_busy_ms < 0 or args.flood_lines < 0 or args.flood_line_pad_bytes < 0
            or args.flood_delay_ms < 0):
        emit({"type": "startup_error", "protocol": proto.PROTOCOL, "code": "bad_args",
              "message": "fake arguments must be positive (delay may be zero)", "details": {},
              "cpu_fallback": False, "retry_local": False})
        return 1
    if args.stderr_bytes > 0:
        # One deliberately huge line plus a marker: the Rust bridge must drain
        # stderr without blocking the child while retaining only a bounded tail.
        sys.stderr.write("stderr-flood-marker " + "y" * args.stderr_bytes + "\n")
        sys.stderr.write("stderr-flood-tail\n")
        sys.stderr.flush()
    if args.dump_env:
        with open(args.dump_env, "w", encoding="utf-8") as handle:
            json.dump(sorted(os.environ.keys()), handle)
    if args.startup_refuse_code:
        emit({"type": "startup_error", "protocol": proto.PROTOCOL, "code": args.startup_refuse_code,
              "message": "deterministic fake startup refusal",
              "details": {"budget_mib": args.vram_budget_mib, "free_mib": 128.0},
              "cpu_fallback": False, "retry_local": False})
        return int(args.startup_exit_code)
    ready = default_ready(args)
    tamper_ready(ready, args.bad_ready, args)
    if args.ready_at_unix_ms > 0:
        while int(time.time() * 1000) < args.ready_at_unix_ms:
            time.sleep(0.001)
    if args.ready_delay_ms > 0:
        time.sleep(args.ready_delay_ms / 1000.0)
    append_lifecycle(args.lifecycle_log, "ready", engine_version=ready.get("engine_version"))
    emit(ready)
    if args.mode == "no-read":
        while True:
            time.sleep(30.0)
    max_line_bytes = proto.max_line_bytes(args.max_frame_bytes)
    processed_index = 0
    flooded = False
    for line in proto.iter_bounded_lines(sys.stdin.buffer, max_line_bytes):
        if line is None:
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "line_too_large",
                  "message": "request line exceeds the configured line budget; no fields were parsed"})
            continue
        if not line.strip():
            continue
        try:
            request = proto.loads_strict_json(line.decode("utf-8"))
        except Exception:
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "invalid_json",
                  "message": "request is not strict UTF-8 JSON (NaN/Infinity and duplicate keys are rejected)"})
            continue
        if not isinstance(request, dict):
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "invalid_request", "message": "request must be a JSON object"})
            continue
        request_type = request.get("type")
        if request_type == "shutdown":
            if args.shutdown_marker:
                write_json_file(args.shutdown_marker, {"event": "shutdown", "pid": os.getpid()})
            break
        if request_type != "detect":
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "invalid_request", "message": "request type must be 'detect' or 'shutdown'"})
            continue
        try:
            header = proto.validate_header(request)
        except proto.HeaderError as exc:
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "invalid_request", "message": str(exc)})
            continue
        started = now_ms()
        received_ns = time.perf_counter_ns()
        if started >= header["expires_at_ms"]:
            emit(proto.expired_response(header, "expired_before_inference", started))
            continue
        try:
            proto.validate_image(request.get("image"), args.max_frame_bytes)
        except proto.ImageError as exc:
            emit(proto.refused_response(header, exc.code, exc.message))
            continue
        width = request["image"]["width"]
        height = request["image"]["height"]
        before = now_ms()
        if before >= header["expires_at_ms"]:
            emit(proto.expired_response(header, "expired_before_inference", before))
            continue
        processed_index += 1
        args.override_width = width
        args.override_height = height
        append_lifecycle(args.lifecycle_log, "detect", request_id=header["request_id"],
                         generation=header["generation"], expires_at_ms=header["expires_at_ms"])
        if args.oversize_bytes > 0:
            sys.stdout.write("{" + "x" * args.oversize_bytes)
            sys.stdout.flush()
            time.sleep(30.0)
        if args.start_marker:
            write_json_file(args.start_marker, {
                "pid": os.getpid(), "request_id": header["request_id"], "generation": header["generation"],
                "expires_at_ms": header["expires_at_ms"], "started_at_ms": started,
                "delay_ms": args.delay_ms, "mode": args.mode,
            })
        if args.mode == "hang":
            time.sleep(30.0)
        elif args.delay_ms > 0:
            time.sleep(args.delay_ms / 1000.0)
        if args.result_busy_ms > 0:
            # Busy-wait from request receipt so the completion time is precise
            # even on platforms with coarse sleep granularity.
            target_ns = received_ns + int(args.result_busy_ms * 1_000_000.0)
            while time.perf_counter_ns() < target_ns:
                pass
        if args.expire_after_inference:
            observed = max(now_ms(), header["expires_at_ms"])
            emit(proto.expired_response(header, "expired_after_inference", observed))
            continue
        completed = now_ms()
        if completed >= header["expires_at_ms"]:
            emit(proto.expired_response(header, "expired_after_inference", completed))
            continue
        if args.mode == "refuse":
            emit(proto.refused_response(header, args.refuse_code, "deterministic fake local detector refusal"))
            continue
        response = {
            **{key: header[key] for key in ("request_id", "generation", "expires_at_ms")},
            "type": "result", "status": "ok", "completed_at_ms": completed,
            "width": width, "height": height,
            "objects": fake_objects(width, height, float(args.min_confidence), int(args.max_objects)),
            "latency_ms": round(max(0.0, float(completed - started)), 3),
            "memory": {"budget_mib": int(args.vram_budget_mib), "peak_allocated_mib": 0.0,
                       "allocated_mib": 0.0, "reserved_mib": 0.0, "free_mib": 0.0},
        }
        anomaly = args.anomaly if (args.anomaly and (args.anomaly_after <= 0 or processed_index >= args.anomaly_after)) else None
        tampered = tamper_result(response, anomaly, args)
        if tampered is None:
            continue
        if tampered.get("__crash__"):
            return 7
        if args.hold_result_ms > 0 and tampered.get("status") == "ok":
            # Testing hook only: completed_at_ms was captured before this sleep
            # and is deliberately not rechecked, so the bridge observes a valid
            # response arriving after its expires_at_ms.
            time.sleep(args.hold_result_ms / 1000.0)
        emit(tampered)
        if not flooded and args.flood_lines > 0 and tampered.get("status") == "ok":
            flooded = True
            if args.flood_delay_ms > 0:
                time.sleep(args.flood_delay_ms / 1000.0)
            append_lifecycle(args.lifecycle_log, "flood", lines=args.flood_lines,
                             pad_bytes=args.flood_line_pad_bytes)
            flood_payload = {
                "type": "result", "status": "expired",
                "request_id": tampered["request_id"], "generation": tampered["generation"],
                "expires_at_ms": tampered["expires_at_ms"], "reason": "expired_after_inference",
                "observed_at_ms": max(now_ms(), int(tampered["expires_at_ms"])),
            }
            flood_line = (" " * args.flood_line_pad_bytes
                          + json.dumps(flood_payload, separators=(",", ":")) + "\n")
            for _ in range(args.flood_lines):
                sys.stdout.write(flood_line)
            sys.stdout.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
