"""Optional real-GPU integration tests and a Pillow fixture reconstruction test.

The real-GPU class is opt-in because it imports torch in child processes, loads
the 14 MB checkpoint from an external path and needs a CUDA GPU. It is skipped
(not silently passed) unless ALL of the following hold:
  HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1
  HR_LOCAL_DETECTOR_WEIGHTS=<external path to pinned ssdlite320...pth>
  HR_LOCAL_DETECTOR_EVIDENCE_OUT=<optional scratch JSON path; never inside repo>
  Pillow is importable for the procedural fixture.

Nothing here downloads weights or writes an image to disk.  The fixture is
rendered in memory with Pillow and sent as base64 RGBA8 over the worker's stdin.
These tests prove protocol/lifecycle/refusal plumbing on a synthetic cartoon icon
scene; they do NOT measure real UI accuracy, throughput or co-residency.
"""
from __future__ import annotations

import base64
import hashlib
import importlib
import importlib.util
import json
import math
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import detector_protocol as proto
from _proc_harness import REAL_WORKER, WorkerProcess

READY_TIMEOUT = 180.0
REQUEST_TIMEOUT = 60.0
RUN_GPU = os.environ.get("HR_LOCAL_DETECTOR_RUN_GPU_TESTS") == "1"
WEIGHTS = os.environ.get("HR_LOCAL_DETECTOR_WEIGHTS") or ""
GPU_SKIP_REASON = (
    "optional real-GPU detector tests skipped: set HR_LOCAL_DETECTOR_RUN_GPU_TESTS=1 and "
    "HR_LOCAL_DETECTOR_WEIGHTS to the external pinned .pth checkpoint (never downloaded by tests)"
)
GPU_ENABLED = RUN_GPU and bool(WEIGHTS) and Path(WEIGHTS).is_file()
if RUN_GPU and not GPU_ENABLED:
    GPU_SKIP_REASON = "optional real-GPU detector tests skipped: HR_LOCAL_DETECTOR_WEIGHTS is unset or not an existing file"
PIL_AVAILABLE = importlib.util.find_spec("PIL") is not None
if PIL_AVAILABLE:
    import PIL
    PIL_VERSION = getattr(PIL, "__version__", "unknown")
else:
    PIL_VERSION = None

PHONE_ICON_BOX = (278.0, 118.0, 383.0, 339.0)  # continuous edge coordinates of the drawn phone body


def now_ms() -> int:
    return int(time.time() * 1000)


def iou_xyxy(a: list[float] | tuple[float, ...], b: tuple[float, ...]) -> float:
    ix1, iy1 = max(a[0], b[0]), max(a[1], b[1])
    ix2, iy2 = min(a[2], b[2]), min(a[3], b[3])
    inter = max(0.0, ix2 - ix1) * max(0.0, iy2 - iy1)
    area_a = max(0.0, a[2] - a[0]) * max(0.0, a[3] - a[1])
    area_b = max(0.0, b[2] - b[0]) * max(0.0, b[3] - b[1])
    union = area_a + area_b - inter
    return 0.0 if union <= 0.0 else inter / union


def validate_ok_response(test: unittest.TestCase, response: dict, req: dict, raw: bytes, b64: str,
                         width: int, height: int, budget_mib: int) -> None:
    """Strict schema checks on one real-worker success; no object-accuracy assumption here."""
    test.assertEqual(response["type"], "result")
    test.assertEqual(response["status"], "ok")
    for key in ("request_id", "generation", "expires_at_ms"):
        test.assertEqual(response[key], req[key])
    test.assertEqual((response["width"], response["height"]), (width, height))
    test.assertIsInstance(response["completed_at_ms"], int)
    test.assertLess(response["completed_at_ms"], req["expires_at_ms"])
    test.assertGreaterEqual(response["completed_at_ms"], req["expires_at_ms"] - 60000)
    test.assertTrue(math.isfinite(response["latency_ms"]))
    test.assertGreaterEqual(response["latency_ms"], 0.0)
    memory = response["memory"]
    test.assertEqual(memory["budget_mib"], budget_mib)
    test.assertLessEqual(memory["peak_allocated_mib"], budget_mib + 0.05)
    test.assertLessEqual(memory["reserved_mib"], budget_mib + 0.05)
    test.assertGreaterEqual(memory["peak_allocated_mib"], 0.0)
    test.assertGreaterEqual(memory["reserved_mib"], 0.0)
    objects = response["objects"]
    test.assertIsInstance(objects, list)
    test.assertLessEqual(len(objects), 32)
    previous = None
    for obj in objects:
        test.assertEqual(set(obj), {"label", "label_id", "confidence", "bbox"})
        test.assertIn(obj["label"], proto.CLASS_ID_BY_NAME)
        test.assertEqual(obj["label_id"], proto.CLASS_ID_BY_NAME[obj["label"]])
        test.assertTrue(math.isfinite(obj["confidence"]))
        test.assertGreaterEqual(obj["confidence"], 0.30)
        test.assertLessEqual(obj["confidence"], 1.0)
        if previous is not None:
            test.assertLessEqual(obj["confidence"], previous)
        previous = obj["confidence"]
        x1, y1, x2, y2 = obj["bbox"]
        test.assertTrue(all(isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v) for v in obj["bbox"]))
        test.assertTrue(0.0 <= x1 < x2 <= width)
        test.assertTrue(0.0 <= y1 < y2 <= height)
    serialized = json.dumps(response, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
    test.assertNotIn(b64, serialized)
    test.assertNotIn("base64", serialized.lower())
    test.assertNotIn("data", serialized)
    test.assertNotIn("image", serialized)
    test.assertNotIn(str(Path(WEIGHTS).parent), serialized)
    test.assertNotIn(WEIGHTS, serialized)
    test.assertNotIn(raw[:32].decode("latin-1"), serialized)


@unittest.skipUnless(PIL_AVAILABLE, "Pillow is not installed; procedural fixture reconstruction test skipped")
class ProceduralFixtureTests(unittest.TestCase):
    def test_fixture_is_deterministic_in_memory_and_reconstructs_feasibility_scene(self):
        fixture = importlib.import_module("make_fixture")
        first = fixture.render_synthetic_scene()
        second = fixture.render_synthetic_scene()
        raw1 = fixture.rgba8_bytes(first)
        raw2 = fixture.rgba8_bytes(second)
        self.assertEqual(first.size, (640, 480))
        self.assertEqual(first.mode, "RGB")
        self.assertEqual(len(raw1), 640 * 480 * 4)
        self.assertEqual(raw1, raw2)
        self.assertEqual(set(raw1[3::4]), {255})
        self.assertIn("no photo", fixture.DESCRIPTION)
        if PIL_VERSION == "12.2.0":
            # On the feasibility machine's Pillow version, this in-repo procedural
            # drawing reproduces the external cache scene byte-for-byte.
            self.assertEqual(hashlib.sha256(raw1).hexdigest(), "ea7c0d15a406bcef37d9d1ffc6244852211f07b57d8fdeb440f5f6df6a601744")
            self.assertEqual(fixture.png_sha256(first), "eac22b6f90f3faeefbe29d217b50b7b206cac016524bf5478113e31e07750d96")


@unittest.skipUnless(GPU_ENABLED, GPU_SKIP_REASON)
class RealGpuProtocolTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        fixture = importlib.import_module("make_fixture")
        cls.image = fixture.render_synthetic_scene()
        cls.width, cls.height = cls.image.size
        cls.raw = fixture.rgba8_bytes(cls.image)
        cls.b64 = base64.b64encode(cls.raw).decode("ascii")
        cls.fixture = fixture

    def _request(self, request_id: str, generation: int, expires_at_ms: int) -> dict:
        return {
            "type": "detect", "request_id": request_id, "generation": generation,
            "expires_at_ms": expires_at_ms,
            "image": {"format": "rgba8", "width": self.width, "height": self.height, "data": self.b64},
        }

    def _args(self, budget_mib: int = 512, weights: str | None = None) -> list[str]:
        return ["--weights", weights or WEIGHTS, "--vram-budget-mib", str(budget_mib)]

    def _expect_startup_error(self, proc: WorkerProcess, allowed_codes: set[str], exit_codes: set[int],
                              timeout: float = READY_TIMEOUT) -> dict:
        first = proc.read_json(timeout=timeout)
        self.assertEqual(first["type"], "startup_error")
        self.assertEqual(first["protocol"], proto.PROTOCOL)
        self.assertIn(first["code"], allowed_codes)
        self.assertFalse(first["cpu_fallback"])
        self.assertFalse(first["retry_local"])
        self.assertNotIn("objects", first)
        self.assertNotIn("ready", json.dumps(first))
        serialized = json.dumps(first)
        self.assertNotIn("Traceback", serialized)
        self.assertNotIn(str(Path(WEIGHTS).parent), serialized)
        self.assertNotIn("base64", serialized.lower())
        self.assertIsNone(proc.read_raw_line(timeout=5), "startup refusal must not emit ready or another line")
        code = proc.wait(timeout=30)
        self.assertIn(code, exit_codes)
        return first

    def test_protocol_smoke_ready_expired_and_six_sequential_requests_on_one_process(self):
        with WorkerProcess(REAL_WORKER, self._args()) as proc:
            ready = proc.read_json(timeout=READY_TIMEOUT)
            self.assertEqual(ready["type"], "ready")
            self.assertEqual(ready["protocol"], proto.PROTOCOL)
            self.assertEqual(ready["engine"], proto.ENGINE)
            self.assertIsInstance(ready["engine_version"], str)
            self.assertGreater(len(ready["engine_version"]), 0)
            self.assertIsInstance(ready["torch"], str)
            self.assertIsInstance(ready["cuda"], str)
            self.assertEqual(ready["device"], "cuda:0")
            self.assertIsInstance(ready["device_name"], str)
            self.assertIn("NVIDIA", ready["device_name"])
            self.assertEqual(ready["model_sha256"], proto.MODEL_SHA256)
            self.assertEqual(ready["weights_bytes"], proto.MODEL_BYTES)
            self.assertEqual(ready["model_license"], "BSD-3-Clause")
            self.assertEqual(ready["classes_count"], 80)
            self.assertEqual(ready["min_confidence"], 0.3)
            self.assertEqual(ready["max_objects"], 32)
            self.assertFalse(ready["cpu_fallback"])
            self.assertEqual(ready["network"], "local_weights_only_downloads_disabled")
            self.assertGreaterEqual(ready["load_ms"], 0.0)
            self.assertEqual(ready["warmup"]["runs"], 1)
            self.assertGreaterEqual(ready["warmup"]["ms"], 0.0)
            self.assertEqual(ready["vram"]["budget_mib"], 512)
            self.assertLessEqual(ready["vram"]["peak_allocated_mib"], 512.05)
            self.assertLessEqual(ready["vram"]["reserved_mib"], 512.05)
            self.assertGreaterEqual(ready["vram"]["free_mib_before_load"], 0.0)
            self.assertGreater(ready["vram"]["total_mib"], 0.0)
            ready_text = json.dumps(ready, allow_nan=False)
            self.assertNotIn(WEIGHTS, ready_text)
            self.assertNotIn(str(Path(WEIGHTS).parent), ready_text)
            self.assertNotIn("base64", ready_text.lower())

            # Expired before inference: no objects, exact echo, process stays alive.
            expired_req = self._request("gpu-expired-before", 99, now_ms() - 1000)
            proc.send_json(expired_req)
            raw_line = proc.read_raw_line(timeout=REQUEST_TIMEOUT)
            self.assertIsNotNone(raw_line)
            expired = json.loads(raw_line.decode("utf-8"))
            self.assertEqual(expired["type"], "result")
            self.assertEqual(expired["status"], "expired")
            self.assertEqual(expired["reason"], "expired_before_inference")
            self.assertEqual(expired["request_id"], "gpu-expired-before")
            self.assertEqual(expired["generation"], 99)
            self.assertEqual(expired["expires_at_ms"], expired_req["expires_at_ms"])
            self.assertNotIn("objects", expired)
            self.assertNotIn("completed_at_ms", expired)
            self.assertGreaterEqual(expired["observed_at_ms"], expired["expires_at_ms"])
            self.assertIsNone(proc.proc.poll())

            runs = []
            for index in range(6):
                request = self._request(f"gpu-smoke-{index}", index + 1, now_ms() + 60000)
                started = time.perf_counter()
                proc.send_json(request)
                raw_line = proc.read_raw_line(timeout=REQUEST_TIMEOUT)
                wall_ms = round((time.perf_counter() - started) * 1000.0, 3)
                self.assertIsNotNone(raw_line)
                self.assertNotIn(self.b64.encode("ascii"), raw_line)
                self.assertNotIn(self.raw[:32], raw_line)
                self.assertIsNone(proc.proc.poll(), "same child process must remain alive between requests")
                response = json.loads(raw_line.decode("utf-8"))
                validate_ok_response(self, response, request, self.raw, self.b64, self.width, self.height, 512)
                runs.append({"index": index, "wall_ms": wall_ms, "response": response})
            labels_seen = sorted({obj["label"] for run in runs for obj in run["response"]["objects"]})
            phone_runs = [run for run in runs if any(obj["label"] == "cell phone" for obj in run["response"]["objects"])]
            self.assertTrue(labels_seen, "at least one object should be reported on the pinned fixture/runtime")
            self.assertTrue(phone_runs, "pinned synthetic fixture smoke: expected a cell phone detection; not a UI accuracy claim")
            phone_ious = []
            for run in phone_runs:
                for obj in run["response"]["objects"]:
                    if obj["label"] == "cell phone":
                        phone_ious.append(round(iou_xyxy(obj["bbox"], PHONE_ICON_BOX), 4))
            self.assertGreaterEqual(max(phone_ious), 0.5, "cell phone box should overlap the procedural phone icon")
            evidence_out = os.environ.get("HR_LOCAL_DETECTOR_EVIDENCE_OUT")
            if evidence_out:
                # Optional sanitized scratch summary from the test itself (never raw pixels/paths).
                summary = {
                    "evidence": "real_gpu_protocol_test_summary", "generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                    "ready": ready, "expired": expired,
                    "runs": [{"run": r["index"], "wall_ms": r["wall_ms"], "objects": r["response"]["objects"], "latency_ms": r["response"]["latency_ms"], "memory": r["response"]["memory"], "echo_ok": True} for r in runs],
                    "labels_seen": labels_seen, "cell_phone_detected_runs": len(phone_runs),
                    "cell_phone_iou_vs_procedural_icon": phone_ious,
                    "note": "pipeline smoke on a procedural icon scene; not real UI accuracy, not a throughput or co-residency claim",
                }
                with open(evidence_out, "w", encoding="utf-8", newline="\n") as handle:
                    json.dump(summary, handle, ensure_ascii=False, indent=2, allow_nan=False)
                    handle.write("\n")
            proc.send_json({"type": "shutdown"})
            self.assertIsNone(proc.read_raw_line(timeout=5))
            self.assertEqual(proc.wait(timeout=10), 0)

    def test_offline_load_succeeds_with_downloaders_and_weights_loader_blocked(self):
        probe_lines = [
            "import argparse, json, sys, urllib.request",
            "sys.path.insert(0, " + repr(str(TOOLS_DIR)) + ")",
            "import torch, torchvision",
            "from torchvision.models._api import WeightsEnum",
            "calls = []",
            "def blocked(*args, **kwargs):",
            "    calls.append('blocked_loader_called')",
            "    raise AssertionError('network or pretrained weights loader was called')",
            "torch.hub.load_state_dict_from_url = blocked",
            "torch.hub.download_url_to_file = blocked",
            "urllib.request.urlopen = blocked",
            "WeightsEnum.get_state_dict = blocked",
            "import detector_worker",
            "args = argparse.Namespace(weights=" + repr(WEIGHTS) + ", vram_budget_mib=512, min_confidence=0.30, max_objects=32, max_frame_bytes=detector_worker.proto.DEFAULT_MAX_FRAME_BYTES, device_index=0)",
            "session = detector_worker.DetectorSession(args)",
            "info = session.ready_info()",
            "print(json.dumps({'loaded': True, 'calls': calls, 'model_sha256': session.weights_sha256, 'engine': info['engine'], 'type': info['type'], 'torch': info['torch']}))",
        ]
        script = "\n".join(probe_lines)
        completed = subprocess.run([sys.executable, "-"], input=script.encode("utf-8"), capture_output=True, timeout=READY_TIMEOUT)
        self.assertEqual(completed.returncode, 0, completed.stderr.decode("utf-8", "replace")[-1000:])
        lines = [line for line in completed.stdout.decode("utf-8").splitlines() if line.strip()]
        self.assertTrue(lines)
        result = json.loads(lines[-1])
        self.assertTrue(result["loaded"])
        self.assertEqual(result["calls"], [])
        self.assertEqual(result["model_sha256"], proto.MODEL_SHA256)
        self.assertEqual(result["engine"], proto.ENGINE)
        self.assertEqual(result["type"], "ready")

    def test_cuda_hidden_refuses_cuda_unavailable_exit2_no_cpu_fallback(self):
        env = os.environ.copy()
        env["CUDA_VISIBLE_DEVICES"] = "-1"
        with WorkerProcess(REAL_WORKER, self._args(), env=env) as proc:
            first = self._expect_startup_error(proc, {"cuda_unavailable"}, {2})
            self.assertIn("CPU detector inference is not permitted", first["message"])

    def test_budget_above_free_vram_refuses_vram_insufficient_exit3(self):
        with WorkerProcess(REAL_WORKER, self._args(budget_mib=100000)) as proc:
            first = self._expect_startup_error(proc, {"vram_insufficient"}, {3})
            self.assertEqual(first["details"]["budget_mib"], 100000)
            self.assertLess(first["details"]["free_mib"], first["details"]["budget_mib"])
            self.assertGreater(first["details"]["total_mib"], 0.0)

    def test_tiny_allocator_budgets_refuse_typed_nonzero_without_cpu_fallback(self):
        for budget in (4, 8, 16):
            with self.subTest(budget_mib=budget):
                with WorkerProcess(REAL_WORKER, self._args(budget_mib=budget)) as proc:
                    first = self._expect_startup_error(proc, {"cuda_oom", "vram_budget_exceeded"}, {6, 5})
                    self.assertEqual(first["details"]["budget_mib"], budget)
                    if first["code"] == "cuda_oom":
                        self.assertIn("CUDA out of memory", first["message"])
                    else:
                        self.assertIn("above the declared budget", first["message"])

    def test_missing_truncated_and_tampered_weights_refuse_typed_exit4_before_torch(self):
        original = Path(WEIGHTS).read_bytes()
        self.assertEqual(len(original), proto.MODEL_BYTES)
        tampered = bytearray(original)
        tampered[-1] ^= 0x01
        with tempfile.TemporaryDirectory(prefix="hr-detector-weights-probe-") as temp_dir:
            candidates = {
                "missing": (Path(temp_dir) / "absent.pth", None, "model_missing", set()),
                "truncated": (Path(temp_dir) / "truncated.pth", original[:1024], "model_checksum_mismatch", {"size"}),
                "tampered_same_size": (Path(temp_dir) / "tampered.pth", bytes(tampered), "model_checksum_mismatch", {"sha256"}),
            }
            for name, (path, content, expected_code, mismatch_kind) in candidates.items():
                with self.subTest(case=name):
                    if content is not None:
                        path.write_bytes(content)
                    with WorkerProcess(REAL_WORKER, ["--weights", str(path), "--vram-budget-mib", "512"]) as proc:
                        first = self._expect_startup_error(proc, {expected_code}, {4}, timeout=60.0)
                        self.assertEqual(first["details"]["phase"], "weights_check")
                        self.assertNotIn(str(path), json.dumps(first))
                        self.assertNotIn(str(Path(temp_dir)), json.dumps(first))
                        if "size" in mismatch_kind:
                            self.assertEqual(first["details"]["actual_bytes"], 1024)
                            self.assertEqual(first["details"]["expected_bytes"], proto.MODEL_BYTES)
                            self.assertIsNone(first["details"]["actual_sha256"])
                        if "sha256" in mismatch_kind:
                            self.assertEqual(first["details"]["actual_bytes"], proto.MODEL_BYTES)
                            self.assertEqual(first["details"]["expected_sha256"], proto.MODEL_SHA256)
                            self.assertNotEqual(first["details"]["actual_sha256"], proto.MODEL_SHA256)
        self.assertEqual(hashlib.sha256(Path(WEIGHTS).read_bytes()).hexdigest(), proto.MODEL_SHA256,
                         "external cache weights must not be modified by refusal tests")


if __name__ == "__main__":
    unittest.main()
