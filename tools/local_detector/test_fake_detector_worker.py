"""Deterministic black-box tests for fake_detector_worker.py over real stdin/stdout pipes.

Pure stdlib; no torch, CUDA, Pillow or weight file is used.  Spawned helpers only.
"""
from __future__ import annotations

import base64
import copy
import json
import math
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import detector_protocol as proto
from _proc_harness import FAKE_WORKER, WorkerProcess

CANARY_RAW = b"RAW-FRAME-PRIVACY-CANARY-b7f31c0d-NEVER-ECHO-THIS-PAYLOAD"
CANARY_B64 = base64.b64encode(CANARY_RAW).decode("ascii")


def now_ms() -> int:
    return int(time.time() * 1000)


def make_raw(width: int, height: int, variant: int = 0) -> bytes:
    total = width * height * 4
    if variant == 1:
        payload = CANARY_RAW + bytes(((i * 17 + variant * 5) & 0xFF) for i in range(total - len(CANARY_RAW)))
        return payload
    return bytes(((i * 29 + variant * 31 + 3) & 0xFF) for i in range(total))


def valid_request(
    request_id: str = "fake-1", generation: int = 3, expires_at_ms: int | None = None,
    width: int = 64, height: int = 48, raw: bytes | None = None,
) -> dict:
    raw = make_raw(width, height) if raw is None else raw
    return {
        "type": "detect", "request_id": request_id, "generation": generation,
        "expires_at_ms": now_ms() + 30000 if expires_at_ms is None else expires_at_ms,
        "image": {
            "format": "rgba8", "width": width, "height": height,
            "data": base64.b64encode(raw).decode("ascii"),
        },
    }


def assert_valid_sorted_objects(test: unittest.TestCase, objects: list, width: int, height: int,
                                min_confidence: float, max_objects: int) -> None:
    test.assertIsInstance(objects, list)
    test.assertLessEqual(len(objects), max_objects)
    previous = None
    for obj in objects:
        test.assertEqual(set(obj), {"label", "label_id", "confidence", "bbox"})
        test.assertIsInstance(obj["label"], str)
        test.assertNotIn(obj["label"], proto.PLACEHOLDER_LABELS)
        test.assertEqual(obj["label_id"], proto.CLASS_ID_BY_NAME[obj["label"]])
        test.assertTrue(math.isfinite(obj["confidence"]))
        test.assertGreaterEqual(obj["confidence"], min_confidence)
        test.assertLessEqual(obj["confidence"], 1.0)
        if previous is not None:
            test.assertLessEqual(obj["confidence"], previous)
        previous = obj["confidence"]
        x1, y1, x2, y2 = obj["bbox"]
        test.assertTrue(all(isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v) for v in obj["bbox"]))
        test.assertTrue(0 <= x1 < x2 <= width)
        test.assertTrue(0 <= y1 < y2 <= height)
    json.dumps(objects, allow_nan=False)


REQUIRED_READY_KEYS = {
    "type", "protocol", "engine", "engine_version", "engine_dist_version", "torch", "cuda",
    "python", "device", "device_name", "model_filename", "model_sha256", "weights_bytes",
    "model_license", "vram", "load_ms", "warmup", "classes_count", "min_confidence",
    "max_objects", "max_dim", "max_frame_bytes", "network", "cpu_fallback",
}


class FakeReadyAndLifecycleTests(unittest.TestCase):
    def test_ready_contains_the_required_contract_fields(self):
        with WorkerProcess(FAKE_WORKER, ["--weights", str(Path(tempfile.gettempdir()) / "does-not-exist-fake.pth")]) as proc:
            raw_line = proc.read_raw_line(timeout=10)
            self.assertIsNotNone(raw_line)
            ready = json.loads(raw_line.decode("utf-8"))
            self.assertTrue(REQUIRED_READY_KEYS.issubset(ready))
            self.assertEqual(ready["type"], "ready")
            self.assertEqual(ready["protocol"], proto.PROTOCOL)
            self.assertEqual(ready["engine"], proto.ENGINE)
            self.assertEqual(ready["engine_version"], "fixture-fake")
            self.assertEqual(ready["device"], "cuda:0")
            self.assertEqual(ready["model_sha256"], proto.MODEL_SHA256)
            self.assertEqual(ready["weights_bytes"], proto.MODEL_BYTES)
            self.assertEqual(ready["classes_count"], 80)
            self.assertEqual(ready["min_confidence"], 0.3)
            self.assertEqual(ready["max_objects"], 32)
            self.assertEqual(ready["vram"]["budget_mib"], 512)
            self.assertEqual(set(ready["vram"]), {"budget_mib", "allocated_mib", "reserved_mib", "peak_allocated_mib", "free_mib", "total_mib", "free_mib_before_load"})
            self.assertIn("ms", ready["warmup"])
            self.assertFalse(ready["cpu_fallback"])
            self.assertEqual(ready["network"], "local_weights_only_downloads_disabled")
            json.dumps(ready, allow_nan=False)
            proc.send_json({"type": "shutdown"})
            self.assertIsNone(proc.read_raw_line(timeout=5))
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_one_process_serves_multiple_requests_in_order_with_exact_echo(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            lifecycle = os.path.join(temp_dir, "lifecycle.jsonl")
            with WorkerProcess(FAKE_WORKER, ["--lifecycle-log", lifecycle]) as proc:
                ready = proc.read_json(timeout=10)
                self.assertEqual(ready["type"], "ready")
                self.assertEqual(lifecycle_pid_ready(lifecycle), proc.pid)
                cases = [
                    ("multi-0", 5, now_ms() + 30000, 8, 6),
                    ("multi-1", 6, now_ms() + 31000, 16, 12),
                    ("multi-2", 7, now_ms() + 32000, 32, 24),
                ]
                for rid, gen, exp, width, height in cases:
                    proc.send_json(valid_request(rid, gen, exp, width, height))
                outputs = []
                for rid, gen, exp, width, height in cases:
                    response = proc.read_json(timeout=10)
                    outputs.append(response)
                    self.assertEqual(response["type"], "result")
                    self.assertEqual(response["status"], "ok")
                    self.assertEqual(response["request_id"], rid)
                    self.assertEqual(response["generation"], gen)
                    self.assertEqual(response["expires_at_ms"], exp)
                    self.assertEqual((response["width"], response["height"]), (width, height))
                    self.assertIsInstance(response["completed_at_ms"], int)
                    self.assertLess(response["completed_at_ms"], exp)
                    self.assertEqual(response["memory"]["budget_mib"], 512)
                    assert_valid_sorted_objects(self, response["objects"], width, height, 0.3, 32)
                self.assertEqual([r["request_id"] for r in outputs], [c[0] for c in cases])
                self.assertEqual([len(r["objects"]) for r in outputs], [5, 5, 5])
                self.assertIsNone(proc.proc.poll(), "worker must stay alive across requests")
                events = read_lifecycle(lifecycle)
                self.assertEqual([e["event"] for e in events], ["ready", "detect", "detect", "detect"])
                self.assertEqual({e["pid"] for e in events}, {proc.pid})
                self.assertEqual([e["request_id"] for e in events[1:]], [c[0] for c in cases])
                self.assertEqual([e["generation"] for e in events[1:]], [c[1] for c in cases])
                proc.send_json({"type": "shutdown"})
                self.assertIsNone(proc.read_raw_line(timeout=5))
                self.assertEqual(proc.wait(timeout=5), 0)
                self.assertEqual(proc.stderr_text(), "")

    def test_shutdown_is_graceful_and_later_lines_get_no_response(self):
        with WorkerProcess(FAKE_WORKER) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.send_raw(b'{"type":"shutdown"}\n' + json.dumps(valid_request("after-shutdown")).encode() + b"\n")
            self.assertIsNone(proc.read_raw_line(timeout=5))
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_eof_without_shutdown_is_clean_zero_exit(self):
        with WorkerProcess(FAKE_WORKER) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.close_stdin()
            self.assertIsNone(proc.read_raw_line(timeout=5))
            self.assertEqual(proc.wait(timeout=5), 0)


def read_lifecycle(path: str) -> list[dict]:
    with open(path, "r", encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


def lifecycle_pid_ready(path: str) -> int:
    events = read_lifecycle(path)
    assert len(events) == 1 and events[0]["event"] == "ready", events
    return int(events[0]["pid"])


class FakeFilteringAndLimitsTests(unittest.TestCase):
    def test_default_threshold_ordering_label_ids_and_bbox_bounds(self):
        with WorkerProcess(FAKE_WORKER) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.send_json(valid_request("filter-default", 2, width=64, height=48))
            response = proc.read_json(timeout=10)
            self.assertEqual(response["status"], "ok")
            objects = response["objects"]
            self.assertEqual([o["label"] for o in objects], ["cell phone", "laptop", "person", "cup", "book"])
            self.assertEqual([o["label_id"] for o in objects], [77, 73, 1, 47, 84])
            self.assertEqual([o["confidence"] for o in objects], [0.91, 0.74, 0.61, 0.42, 0.33])
            self.assertNotIn("toothbrush", [o["label"] for o in objects])
            assert_valid_sorted_objects(self, objects, 64, 48, 0.3, 32)
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_configured_min_confidence_and_max_objects_filter_then_cap(self):
        with WorkerProcess(FAKE_WORKER, ["--min-confidence", "0.50", "--max-objects", "2"]) as proc:
            ready = proc.read_json(timeout=10)
            self.assertEqual(ready["min_confidence"], 0.5)
            self.assertEqual(ready["max_objects"], 2)
            proc.send_json(valid_request("filter-cli", 4, width=100, height=80))
            response = proc.read_json(timeout=10)
            self.assertEqual(response["status"], "ok")
            self.assertEqual([o["label"] for o in response["objects"]], ["cell phone", "laptop"])
            assert_valid_sorted_objects(self, response["objects"], 100, 80, 0.5, 2)
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_no_object_above_threshold_is_ok_with_empty_objects_not_an_error(self):
        with WorkerProcess(FAKE_WORKER, ["--min-confidence", "0.95"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.send_json(valid_request("filter-empty", 9, width=20, height=10))
            response = proc.read_json(timeout=10)
            self.assertEqual(response["status"], "ok")
            self.assertEqual(response["objects"], [])
            self.assertEqual(response["request_id"], "filter-empty")
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_single_object_cap_on_small_frame_still_has_valid_positive_box(self):
        with WorkerProcess(FAKE_WORKER, ["--max-objects", "1"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.send_json(valid_request("filter-one", 1, width=1, height=1))
            response = proc.read_json(timeout=10)
            self.assertEqual(response["status"], "ok")
            self.assertEqual([o["label"] for o in response["objects"]], ["cell phone"])
            self.assertEqual(response["objects"][0]["bbox"], [0, 0, 1, 1])
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_bad_fake_args_are_typed_startup_error(self):
        with WorkerProcess(FAKE_WORKER, ["--max-objects", "0"]) as proc:
            err = proc.read_json(timeout=10)
            self.assertEqual(err["type"], "startup_error")
            self.assertEqual(err["code"], "bad_args")
            self.assertFalse(err["cpu_fallback"])
            self.assertEqual(proc.wait(timeout=5), 1)


class FakeRequestBoundaryTests(unittest.TestCase):
    def _assert_error_sequence_does_not_break_process(self, proc: WorkerProcess, error_lines: list[bytes],
                                                        expected_codes: list[str], width: int = 8, height: int = 6):
        for line in error_lines:
            proc.send_raw(line + b"\n")
        for expected in expected_codes:
            response = proc.read_json(timeout=10)
            self.assertEqual(response["type"], "error")
            self.assertEqual(response["code"], expected)
            self.assertEqual(response["protocol"], proto.PROTOCOL)
            self.assertIn("message", response)
        proc.send_json(valid_request("still-alive", 77, width=width, height=height))
        response = proc.read_json(timeout=10)
        self.assertEqual(response["status"], "ok")
        self.assertEqual(response["request_id"], "still-alive")
        self.assertIsNone(proc.proc.poll())

    def test_malformed_json_malicious_envelopes_and_oversize_line_do_not_kill_worker(self):
        # max-frame-bytes 4096 keeps the wire line budget small enough to exercise overflow cheaply.
        with WorkerProcess(FAKE_WORKER, ["--max-frame-bytes", "4096"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            good = valid_request("x", 1, width=8, height=6)
            lines = [
                b"not json at all",
                b"{",
                b"[]",
                b'"just a string"',
                b"\xff\xfe\xfd",
                b'{"type":"detect","generation":NaN}',
                b'{"type":"detect","request_id":"a","request_id":"b"}',
                json.dumps({"type": "bogus"}).encode(),
                json.dumps({**good, "type": "recognize"}).encode(),
                json.dumps({k: v for k, v in good.items() if k != "type"}).encode(),
                json.dumps({**good, "extra": 1}).encode(),
                json.dumps({**good, "request_id": ""}).encode(),
                json.dumps({**good, "request_id": "x" * 65}).encode(),
                json.dumps({**good, "request_id": "bad id"}).encode(),
                json.dumps({**good, "request_id": 7}).encode(),
                json.dumps({**good, "generation": True}).encode(),
                json.dumps({**good, "generation": -1}).encode(),
                json.dumps({**good, "generation": 1.5}).encode(),
                json.dumps({**good, "expires_at_ms": 0}).encode(),
                json.dumps({**good, "expires_at_ms": True}).encode(),
            ]
            expected = [
                "invalid_json", "invalid_json", "invalid_request", "invalid_request", "invalid_json",
                "invalid_json", "invalid_json", "invalid_request", "invalid_request", "invalid_request",
                "invalid_request", "invalid_request", "invalid_request", "invalid_request", "invalid_request",
                "invalid_request", "invalid_request", "invalid_request", "invalid_request", "invalid_request",
            ]
            self.assertEqual(len(lines), len(expected))
            for line in lines:
                proc.send_raw(line + b"\n")
            for code in expected:
                response = proc.read_json(timeout=10)
                self.assertEqual(response["type"], "error")
                self.assertEqual(response["code"], code)
                self.assertEqual(response["protocol"], proto.PROTOCOL)
                self.assertNotIn("data", response)
                self.assertNotIn("image", response)
            # A single enormous line (no newline in its payload) is rejected and drained;
            # the following valid request must still be framed correctly.
            proc.send_raw(b"{" + b"x" * 20000 + b"\n")
            over = proc.read_json(timeout=10)
            self.assertEqual(over["type"], "error")
            self.assertEqual(over["code"], "line_too_large")
            self.assertIsNone(proc.proc.poll())
            proc.send_json(valid_request("still-alive", 77, width=8, height=6))
            ok = proc.read_json(timeout=10)
            self.assertEqual(ok["status"], "ok")
            self.assertEqual(ok["request_id"], "still-alive")
            self.assertEqual((ok["width"], ok["height"]), (8, 6))
            self.assertEqual(proc.stderr_text(), "")
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_invalid_image_is_refused_with_exact_echo_no_objects_and_no_raw_leak(self):
        raw = make_raw(8, 6, variant=1)
        canary_b64 = base64.b64encode(raw).decode("ascii")
        with WorkerProcess(FAKE_WORKER, ["--max-frame-bytes", "4096"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            base = valid_request("bad-image", 8, width=8, height=6, raw=raw)
            cases: list[tuple[dict, str]] = []
            def add(mutator, code="invalid_request"):
                req = copy.deepcopy(base)
                mutator(req)
                cases.append((req, code))
            add(lambda q: q["image"].__setitem__("format", "rgb8"))
            add(lambda q: q["image"].__setitem__("format", "RGBA8"))
            add(lambda q: q["image"].__setitem__("width", 0))
            add(lambda q: q["image"].__setitem__("height", 0))
            add(lambda q: q["image"].__setitem__("width", 4097))
            add(lambda q: q["image"].__setitem__("width", True))
            add(lambda q: q["image"].__setitem__("height", 6.0))
            add(lambda q: q["image"].pop("height"))
            add(lambda q: q["image"].__setitem__("extra", 1))
            add(lambda q: q["image"].__setitem__("data", "!" * len(q["image"]["data"])))
            add(lambda q: q["image"].__setitem__("data", q["image"]["data"][:-4]))
            add(lambda q: q["image"].__setitem__("data", q["image"]["data"] + "AAAA"))
            add(lambda q: q["image"].__setitem__("data", None))
            add(lambda q: (q["image"].__setitem__("width", 4096), q["image"].__setitem__("height", 4096)), "frame_too_large")
            for req, expected_code in cases:
                proc.send_json(req)
                response = proc.read_json(timeout=10)
                self.assertEqual(response["type"], "result")
                self.assertEqual(response["status"], "refused")
                self.assertEqual(response["code"], expected_code)
                self.assertEqual(response["request_id"], req["request_id"])
                self.assertEqual(response["generation"], req["generation"])
                self.assertEqual(response["expires_at_ms"], req["expires_at_ms"])
                self.assertFalse(response["cpu_fallback"])
                self.assertFalse(response["retry_local"])
                self.assertNotIn("objects", response)
                self.assertNotIn(canary_b64, json.dumps(response))
            # A header-level error whose request body carries the same frame must not echo it.
            bad_header = copy.deepcopy(base)
            bad_header["unexpected"] = True
            proc.send_json(bad_header)
            header_error = proc.read_json(timeout=10)
            self.assertEqual(header_error["type"], "error")
            self.assertEqual(header_error["code"], "invalid_request")
            self.assertNotIn(canary_b64, json.dumps(header_error))
            proc.send_json(valid_request("after-bad-image", 9, width=8, height=6))
            after = proc.read_json(timeout=10)
            self.assertEqual(after["status"], "ok")
            self.assertIsNone(proc.proc.poll())
            self.assertNotIn(canary_b64, proc.stderr_text())
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)


class FakeExpiryAndRefusalTests(unittest.TestCase):
    def test_expired_before_inference_has_no_objects_never_infers_and_process_continues(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            lifecycle = os.path.join(temp_dir, "lifecycle.jsonl")
            with WorkerProcess(FAKE_WORKER, ["--lifecycle-log", lifecycle]) as proc:
                self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
                expired = valid_request("expired-before", 11, expires_at_ms=now_ms() - 1000)
                proc.send_json(expired)
                response = proc.read_json(timeout=10)
                self.assertEqual(response["type"], "result")
                self.assertEqual(response["status"], "expired")
                self.assertEqual(response["reason"], "expired_before_inference")
                self.assertEqual(response["request_id"], "expired-before")
                self.assertEqual(response["generation"], 11)
                self.assertEqual(response["expires_at_ms"], expired["expires_at_ms"])
                self.assertNotIn("objects", response)
                self.assertNotIn("completed_at_ms", response)
                self.assertGreaterEqual(response["observed_at_ms"], response["expires_at_ms"])
                self.assertEqual([e["event"] for e in read_lifecycle(lifecycle)], ["ready"])
                proc.send_json(valid_request("expired-next", 12))
                after = proc.read_json(timeout=10)
                self.assertEqual(after["status"], "ok")
                self.assertEqual(after["request_id"], "expired-next")
                events = read_lifecycle(lifecycle)
                self.assertEqual([e["event"] for e in events], ["ready", "detect"])
                self.assertEqual(events[1]["request_id"], "expired-next")
                proc.send_json({"type": "shutdown"})
                self.assertEqual(proc.wait(timeout=5), 0)

    def test_expired_after_inference_hook_has_no_objects_and_echoes(self):
        with WorkerProcess(FAKE_WORKER, ["--expire-after-inference"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.send_json(valid_request("expired-after", 13, expires_at_ms=now_ms() + 5000))
            response = proc.read_json(timeout=10)
            self.assertEqual(response["type"], "result")
            self.assertEqual(response["status"], "expired")
            self.assertEqual(response["reason"], "expired_after_inference")
            self.assertEqual((response["request_id"], response["generation"]), ("expired-after", 13))
            self.assertNotIn("objects", response)
            self.assertNotIn("completed_at_ms", response)
            self.assertGreaterEqual(response["observed_at_ms"], response["expires_at_ms"])
            self.assertIsNone(proc.proc.poll())
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_refusal_mode_is_typed_echoes_and_keeps_serving(self):
        with WorkerProcess(FAKE_WORKER, ["--mode", "refuse", "--refuse-code", "cuda_oom"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            for rid, gen in (("refuse-0", 1), ("refuse-1", 2)):
                req = valid_request(rid, gen)
                proc.send_json(req)
                response = proc.read_json(timeout=10)
                self.assertEqual(response["type"], "result")
                self.assertEqual(response["status"], "refused")
                self.assertEqual(response["code"], "cuda_oom")
                self.assertEqual((response["request_id"], response["generation"], response["expires_at_ms"]), (rid, gen, req["expires_at_ms"]))
                self.assertFalse(response["cpu_fallback"])
                self.assertFalse(response["retry_local"])
                self.assertNotIn("objects", response)
            self.assertIsNone(proc.proc.poll())
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_startup_refusal_hooks_emit_typed_error_exit_nonzero_and_no_ready(self):
        for code, exit_code in (("cuda_unavailable", 2), ("vram_insufficient", 3), ("model_missing", 4), ("model_checksum_mismatch", 4)):
            with self.subTest(code=code):
                with WorkerProcess(FAKE_WORKER, ["--startup-refuse-code", code, "--startup-exit-code", str(exit_code)]) as proc:
                    first = proc.read_json(timeout=10)
                    self.assertEqual(first["type"], "startup_error")
                    self.assertEqual(first["code"], code)
                    self.assertEqual(first["protocol"], proto.PROTOCOL)
                    self.assertFalse(first["cpu_fallback"])
                    self.assertFalse(first["retry_local"])
                    self.assertIsNone(proc.read_raw_line(timeout=2), "startup failure must not emit ready or results")
                    self.assertEqual(proc.wait(timeout=5), exit_code)


class FakeMalformedHookTests(unittest.TestCase):
    def _spawn_one(self, extra_args: list[str]):
        proc = WorkerProcess(FAKE_WORKER, extra_args)
        self.addCleanup(proc.cleanup)
        ready = proc.read_json(timeout=10)
        return proc, ready

    def test_echo_and_envelope_tamper_hooks_are_observable(self):
        cases = {
            "wrong_request_id": lambda r, req: self.assertEqual(r["request_id"], req["request_id"] + "-stale"),
            "wrong_generation": lambda r, req: self.assertEqual(r["generation"], req["generation"] + 1),
            "wrong_expires": lambda r, req: self.assertEqual(r["expires_at_ms"], req["expires_at_ms"] + 1),
            "wrong_dimensions": lambda r, req: self.assertEqual(r["width"], req["image"]["width"] + 1),
            "missing_echo": lambda r, req: self.assertNotIn("request_id", r),
            "missing_width": lambda r, req: self.assertNotIn("width", r),
            "missing_objects": lambda r, req: self.assertNotIn("objects", r),
            "wrong_type": lambda r, req: self.assertEqual(r["type"], "detection_ok"),
            "extra_top_level": lambda r, req: self.assertEqual(r["pixels"], "not-a-real-frame"),
            "unknown_status": lambda r, req: self.assertEqual(r["status"], "maybe"),
        }
        for anomaly, check in cases.items():
            with self.subTest(anomaly=anomaly):
                req = valid_request("tamper-echo", 21)
                proc, ready = self._spawn_one(["--anomaly", anomaly])
                self.assertEqual(ready["type"], "ready")
                proc.send_json(req)
                response = proc.read_json(timeout=10)
                check(response, req)
                proc.send_json({"type": "shutdown"})
                self.assertEqual(proc.wait(timeout=5), 0)

    def test_object_poison_tamper_hooks_are_observable(self):
        def first(r):
            self.assertEqual(r["status"], "ok")
            self.assertEqual(len(r["objects"]), 5)
            return r["objects"][0]

        def unknown_label(r):
            o = first(r)
            self.assertEqual(o["label"], "unicorn")

        cases = {
            "bad_confidence": lambda r: self.assertEqual(first(r)["confidence"], 1.5),
            "negative_confidence": lambda r: self.assertEqual(first(r)["confidence"], -0.01),
            "nan_confidence": lambda r: self.assertTrue(math.isnan(first(r)["confidence"])),
            "inf_confidence": lambda r: self.assertTrue(math.isinf(first(r)["confidence"])),
            "bbox_reversed": lambda r: self.assertGreater(first(r)["bbox"][0], first(r)["bbox"][2]),
            "bbox_out_of_bounds": lambda r: self.assertEqual(first(r)["bbox"][2], r["width"] + 10),
            "bbox_zero_area": lambda r: self.assertEqual(first(r)["bbox"][0], first(r)["bbox"][2]),
            "bbox_wrong_length": lambda r: self.assertEqual(len(first(r)["bbox"]), 3),
            "unknown_label": unknown_label,
            "placeholder_label": lambda r: self.assertEqual(first(r)["label"], "N/A"),
            "case_label": lambda r: self.assertEqual(first(r)["label"], first(r)["label"].title()),
            "label_id_mismatch": lambda r: self.assertNotEqual(first(r)["label_id"], proto.CLASS_ID_BY_NAME[first(r)["label"]]),
            "object_extra_field": lambda r: self.assertEqual(first(r)["pixels"], "not-a-real-frame"),
            "too_many_objects": lambda r: self.assertEqual(len(r["objects"]), 33),
        }
        for anomaly, check in cases.items():
            with self.subTest(anomaly=anomaly):
                req = valid_request("tamper-object", 22)
                proc, _ready = self._spawn_one(["--anomaly", anomaly])
                proc.send_json(req)
                response = proc.read_json(timeout=10)
                check(response)
                proc.send_json({"type": "shutdown"})
                self.assertEqual(proc.wait(timeout=5), 0)

    def test_invalid_json_and_crash_hooks(self):
        with WorkerProcess(FAKE_WORKER, ["--anomaly", "invalid_json"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.send_json(valid_request("bad-json-hook", 23))
            raw = proc.read_raw_line(timeout=5)
            self.assertEqual(raw, b"this is not json")
            self.assertIsNone(proc.proc.poll())
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)
        with WorkerProcess(FAKE_WORKER, ["--anomaly", "crash"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            proc.send_json(valid_request("crash-hook", 24))
            self.assertIsNone(proc.read_raw_line(timeout=5))
            self.assertEqual(proc.wait(timeout=5), 7)
            self.assertIn("fake-stderr-marker", proc.stderr_text())

    def test_anomaly_after_n_only_tampers_from_that_request_onward(self):
        with WorkerProcess(FAKE_WORKER, ["--anomaly", "wrong_request_id", "--anomaly-after", "2"]) as proc:
            self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
            for index in range(3):
                rid = f"after-{index}"
                proc.send_json(valid_request(rid, index + 1))
                response = proc.read_json(timeout=10)
                self.assertEqual(response["status"], "ok")
                self.assertEqual(response["request_id"], rid if index == 0 else rid + "-stale")
            proc.send_json({"type": "shutdown"})
            self.assertEqual(proc.wait(timeout=5), 0)

    def test_bad_ready_hooks_tamper_the_handshake(self):
        kinds = [
            "protocol", "engine", "engine_version", "torch", "cuda", "device", "device_name",
            "budget", "network", "missing-vram", "wrong-sha", "weights-bytes", "classes-count",
            "max-objects", "min-confidence", "max-frame-bytes", "missing-field", "cpu-fallback",
        ]
        with WorkerProcess(FAKE_WORKER) as baseline:
            baseline_ready = baseline.read_json(timeout=10)
            baseline.send_json({"type": "shutdown"})
            baseline.wait(timeout=5)
        for kind in kinds:
            with self.subTest(kind=kind):
                proc, ready = self._spawn_one(["--bad-ready", kind])
                self.assertEqual(ready["type"], "ready")
                self.assertNotEqual(ready, baseline_ready)
                proc.send_json({"type": "shutdown"})
                self.assertEqual(proc.wait(timeout=5), 0)

    def test_hang_mode_writes_start_marker_then_stays_alive_until_terminated(self):
        with tempfile.TemporaryDirectory() as temp_dir:
            marker = os.path.join(temp_dir, "start-marker.json")
            lifecycle = os.path.join(temp_dir, "lifecycle.jsonl")
            with WorkerProcess(FAKE_WORKER, ["--mode", "hang", "--start-marker", marker, "--lifecycle-log", lifecycle]) as proc:
                self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
                req = valid_request("hang-1", 25, expires_at_ms=now_ms() + 60000)
                proc.send_json(req)
                deadline = time.time() + 5.0
                while time.time() < deadline and not os.path.isfile(marker):
                    time.sleep(0.02)
                self.assertTrue(os.path.isfile(marker), "start marker was not written before the hang wait")
                with open(marker, "r", encoding="utf-8") as marker_handle:
                    marker_obj = json.load(marker_handle)
                self.assertEqual(marker_obj["pid"], proc.pid)
                self.assertEqual(marker_obj["request_id"], "hang-1")
                self.assertEqual(marker_obj["generation"], 25)
                self.assertEqual(marker_obj["delay_ms"], 0)
                self.assertEqual(marker_obj["mode"], "hang")
                self.assertIsNone(proc.proc.poll())
                events = read_lifecycle(lifecycle)
                self.assertEqual([e["event"] for e in events], ["ready", "detect"])
                proc.terminate()
                self.assertIsNotNone(proc.proc.poll())


class FakePrivacyTests(unittest.TestCase):
    def test_success_and_error_outputs_logs_and_marker_contain_no_raw_pixels_or_base64(self):
        width, height = 64, 48
        raw = make_raw(width, height, variant=1)
        self.assertTrue(raw.startswith(CANARY_RAW))
        canary_b64 = base64.b64encode(raw).decode("ascii")
        self.assertTrue(canary_b64 not in CANARY_B64)
        with tempfile.TemporaryDirectory() as temp_dir:
            lifecycle = os.path.join(temp_dir, "lifecycle.jsonl")
            marker = os.path.join(temp_dir, "start-marker.json")
            with WorkerProcess(FAKE_WORKER, ["--lifecycle-log", lifecycle, "--start-marker", marker]) as proc:
                self.assertEqual(proc.read_json(timeout=10)["type"], "ready")
                proc.send_json(valid_request("privacy-ok", 31, raw=raw, width=width, height=height))
                raw_response_line = proc.read_raw_line(timeout=10)
                self.assertIsNotNone(raw_response_line)
                response_bytes = raw_response_line + b"\n"
                response = json.loads(raw_response_line.decode("utf-8"))
                self.assertEqual(response["status"], "ok")
                self.assertEqual(set(response), {
                    "type", "status", "request_id", "generation", "expires_at_ms", "completed_at_ms",
                    "width", "height", "objects", "latency_ms", "memory",
                })
                for obj in response["objects"]:
                    self.assertEqual(set(obj), {"label", "label_id", "confidence", "bbox"})
                # A malformed request carrying the same frame must be refused without echo.
                bad = valid_request("privacy-bad", 32, raw=raw, width=width, height=height)
                bad["image"]["format"] = "rgb8"
                proc.send_json(bad)
                raw_refusal_line = proc.read_raw_line(timeout=10)
                response_bytes += raw_refusal_line + b"\n"
                self.assertEqual(json.loads(raw_refusal_line.decode("utf-8"))["code"], "invalid_request")
                # And a valid frame that expires before inference yields no objects at all.
                proc.send_json(valid_request("privacy-expired", 33, raw=raw, width=width, height=height, expires_at_ms=now_ms() - 1000))
                raw_expired_line = proc.read_raw_line(timeout=10)
                response_bytes += raw_expired_line + b"\n"
                self.assertEqual(json.loads(raw_expired_line.decode("utf-8"))["status"], "expired")
                proc.send_json({"type": "shutdown"})
                self.assertEqual(proc.wait(timeout=5), 0)
                stderr_bytes = proc.stderr_text().encode("utf-8")
                self.assertEqual(stderr_bytes, b"")
                self.assertTrue(os.path.isfile(marker))
                with open(marker, "rb") as handle:
                    marker_bytes = handle.read()
                with open(lifecycle, "rb") as handle:
                    lifecycle_bytes = handle.read()
                for label, blob in (("stdout", response_bytes), ("stderr", stderr_bytes), ("marker", marker_bytes), ("lifecycle", lifecycle_bytes)):
                    with self.subTest(stream=label):
                        self.assertNotIn(CANARY_RAW, blob)
                        self.assertNotIn(canary_b64.encode("ascii"), blob)
                        self.assertNotIn(b"RGBA", blob)
                        self.assertNotIn(b"base64", blob.lower())
                self.assertNotIn(b"data", response_bytes)
                self.assertNotIn(b"image", response_bytes)


if __name__ == "__main__":
    unittest.main()
