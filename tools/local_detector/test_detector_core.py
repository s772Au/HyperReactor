"""Deterministic stdlib-only unit tests for the detector wire contract and worker logic.

No torch, CUDA, Pillow, weight file or network is needed for the main tests in this
module.  The subprocess fake is covered separately in test_fake_detector_worker.py;
real-GPU coverage is optional in test_real_detector_gpu.py.
"""
from __future__ import annotations

import base64
import io
import json
import math
import re
import sys
import unittest
from pathlib import Path
from unittest import mock

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import detector_protocol as proto
import detector_worker as worker


def rgba_bytes(width: int, height: int, seed: int = 0) -> bytes:
    """Deterministic non-trivial RGBA8 payload (varied channels and alpha)."""
    total = width * height * 4
    return bytes(((index * 37 + seed * 11 + (index >> 3)) & 0xFF) for index in range(total))


def image_obj(width: int, height: int, raw: bytes | None = None) -> dict:
    raw = rgba_bytes(width, height) if raw is None else raw
    return {
        "format": "rgba8", "width": width, "height": height,
        "data": base64.b64encode(raw).decode("ascii"),
    }


def detect_request(request_id: str = "unit-1", generation: int = 1, expires_at_ms: int = 1_000_000,
                   width: int = 8, height: int = 6, raw: bytes | None = None) -> dict:
    return {
        "type": "detect", "request_id": request_id, "generation": generation,
        "expires_at_ms": expires_at_ms, "image": image_obj(width, height, raw),
    }


VALID_OBJECT = {"label": "cell phone", "label_id": 77, "confidence": 0.75, "bbox": [1.0, 2.0, 7.0, 5.0]}
MEMORY = {
    "budget_mib": 512, "peak_allocated_mib": 32.0, "allocated_mib": 16.0,
    "reserved_mib": 48.0, "free_mib": 7000.0, "total_mib": 8187.5,
    "free_mib_before_load": 7106.0,
}


class StubSession:
    def __init__(self, result=None, refusal=None):
        self.max_frame_bytes = proto.DEFAULT_MAX_FRAME_BYTES
        self.calls = 0
        self.result = result
        self.refusal = refusal

    def detect_raw(self, raw: bytes, width: int, height: int):
        self.calls += 1
        if self.refusal is not None:
            raise self.refusal
        if self.result is not None:
            return self.result
        return [dict(VALID_OBJECT)], 1.25, dict(MEMORY)


class ContractTableTests(unittest.TestCase):
    def test_coco_table_has_91_slots_and_80_valid_object_classes(self):
        self.assertEqual(len(proto.COCO_CATEGORIES), 91)
        self.assertEqual(len(set(proto.COCO_CLASS_IDS)), 80)
        self.assertEqual(proto.COCO_CLASS_IDS, tuple(i for i in range(91) if i not in {0, 12, 26, 29, 30, 45, 66, 68, 69, 71, 83}))
        self.assertEqual(proto.COCO_CATEGORIES[0], "__background__")
        gaps = {index for index, name in enumerate(proto.COCO_CATEGORIES) if name == "N/A"}
        self.assertEqual(gaps, {12, 26, 29, 30, 45, 66, 68, 69, 71, 83})
        for name in ("__background__", "N/A"):
            self.assertNotIn(name, proto.CLASS_ID_BY_NAME)
        self.assertEqual(len(set(proto.COCO_CLASS_BY_ID.values())), 80)
        self.assertEqual(proto.CLASS_ID_BY_NAME["cell phone"], 77)
        self.assertEqual(proto.CLASS_ID_BY_NAME["clock"], 85)
        self.assertEqual(proto.CLASS_ID_BY_NAME["toothbrush"], 90)
        self.assertEqual(proto.CLASS_ID_BY_NAME["person"], 1)
        self.assertEqual(proto.PLACEHOLDER_LABELS, frozenset({"__background__", "N/A"}))

    def test_model_pin_constants(self):
        self.assertEqual(proto.MODEL_BYTES, 14_069_355)
        self.assertEqual(proto.MODEL_SHA256, "a79551df90c79834bcd3bb3845ef9d966b5449a3a9b2833ae8404778ca5d65d2")
        self.assertEqual(len(proto.MODEL_SHA256), 64)
        self.assertTrue(proto.MODEL_FILENAME.endswith(".pth"))
        self.assertEqual(proto.MODEL_LICENSE, "BSD-3-Clause")
        self.assertEqual(proto.ENGINE, "ssdlite320_mobilenet_v3_large_coco_v1")
        self.assertEqual(proto.PROTOCOL, 1)


class StrictJsonTests(unittest.TestCase):
    def test_accepts_normal_object(self):
        self.assertEqual(proto.loads_strict_json('{"type":"detect","n":1}'), {"type": "detect", "n": 1})

    def test_rejects_duplicate_keys_at_any_depth(self):
        for text in ('{"a":1,"a":2}', '{"outer":{"a":1,"a":2}}'):
            with self.subTest(text=text), self.assertRaises(ValueError):
                proto.loads_strict_json(text)

    def test_rejects_non_finite_constants(self):
        for text in ('{"x":NaN}', '{"x":Infinity}', '{"x":-Infinity}', '[NaN]'):
            with self.subTest(text=text), self.assertRaises(ValueError):
                proto.loads_strict_json(text)

    def test_rejects_invalid_json(self):
        for text in ("", "{", "not json", "[1,]"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                proto.loads_strict_json(text)


class HeaderValidationTests(unittest.TestCase):
    def test_valid_header_is_echoed_exactly(self):
        request = detect_request("warm-0", 42, 2**63 - 1)
        self.assertEqual(
            proto.validate_header(request),
            {"request_id": "warm-0", "generation": 42, "expires_at_ms": 2**63 - 1},
        )
        self.assertEqual(proto.validate_header(detect_request("a.b:c_d-9", 0, 1))["generation"], 0)

    def test_bad_request_ids_are_rejected(self):
        for bad in ("", "x" * 65, "has space", "line\nsplit", "sla/sh", "semi;colon", "unicode-\u4e2d", 7, None, ["a"], True):
            with self.subTest(bad=repr(bad)):
                request = detect_request()
                request["request_id"] = bad
                with self.assertRaises(proto.HeaderError):
                    proto.validate_header(request)
        request = detect_request()
        request["request_id"] = "x" * 64
        self.assertEqual(proto.validate_header(request)["request_id"], "x" * 64)

    def test_bad_generation_values_are_rejected(self):
        for bad in (-1, 1.0, "1", True, None, 2**63, 10**100, [1]):
            with self.subTest(bad=repr(bad)):
                request = detect_request()
                request["generation"] = bad
                with self.assertRaises(proto.HeaderError):
                    proto.validate_header(request)

    def test_bad_expiry_values_are_rejected(self):
        for bad in (0, -1, 1.5, "100", True, None, 2**63, 10**100):
            with self.subTest(bad=repr(bad)):
                request = detect_request()
                request["expires_at_ms"] = bad
                with self.assertRaises(proto.HeaderError):
                    proto.validate_header(request)

    def test_exact_fields_required(self):
        request = detect_request()
        request["extra"] = 1
        with self.assertRaises(proto.HeaderError):
            proto.validate_header(request)
        for missing in ("type", "request_id", "generation", "expires_at_ms", "image"):
            request = detect_request()
            del request[missing]
            with self.subTest(missing=missing), self.assertRaises(proto.HeaderError):
                proto.validate_header(request)
        with self.assertRaises(proto.HeaderError):
            proto.validate_header(detect_request() | {"type": "recognize"})
        with self.assertRaises(proto.HeaderError):
            proto.validate_header([])


class ImageValidationTests(unittest.TestCase):
    def test_valid_rgba8_roundtrips_exactly(self):
        raw = rgba_bytes(8, 6)
        self.assertEqual(proto.validate_image(image_obj(8, 6, raw), proto.DEFAULT_MAX_FRAME_BYTES), raw)

    def test_wrong_format_and_fields_rejected(self):
        base = image_obj(2, 2)
        cases = []
        for key, value in (("format", "rgb8"), ("format", "RGBA8"), ("format", None), ("width", True),
                           ("width", 0), ("width", -1), ("width", 4097), ("width", 2.0), ("width", "2"),
                           ("height", 0), ("height", 4097), ("height", False), ("data", None), ("data", 123)):
            case = dict(base)
            case[key] = value
            cases.append(case)
        for extra in ({"extra": 1},):
            cases.append({**base, **extra})
        for missing in ("format", "width", "height", "data"):
            case = dict(base)
            case.pop(missing)
            cases.append(case)
        cases.extend([None, [], "rgba8"])
        for index, image in enumerate(cases):
            with self.subTest(index=index, image=(repr(image)[:80])):
                with self.assertRaises(proto.ImageError) as raised:
                    proto.validate_image(image, proto.DEFAULT_MAX_FRAME_BYTES)
                self.assertEqual(raised.exception.code, "invalid_request")

    def test_frame_too_large_is_decided_from_declared_dimensions(self):
        with self.assertRaises(proto.ImageError) as raised:
            proto.validate_image(image_obj(8, 6), 8 * 6 * 4 - 1)
        self.assertEqual(raised.exception.code, "frame_too_large")
        raw = rgba_bytes(8, 6)
        self.assertEqual(proto.validate_image(image_obj(8, 6, raw), 8 * 6 * 4), raw)

    def test_bad_base64_and_wrong_encoded_length_rejected(self):
        good = image_obj(8, 6)
        raw = rgba_bytes(8, 6)
        good_data = good["data"]
        bad_cases = [
            "!" * len(good_data),
            good_data[:-4],
            good_data + "AAAA",
            good_data[:-1] + "=",
            good_data[:10] + "\n" + good_data[10:],
            "",
            base64.b64encode(raw[:-4]).decode("ascii"),
        ]
        for data in bad_cases:
            with self.subTest(data=repr(data[:24])):
                with self.assertRaises(proto.ImageError) as raised:
                    proto.validate_image({**good, "data": data}, proto.DEFAULT_MAX_FRAME_BYTES)
                self.assertEqual(raised.exception.code, "invalid_request")


class BoundedLineTests(unittest.TestCase):
    def test_oversized_line_is_skipped_without_losing_the_next_line(self):
        stream = io.BytesIO(b"x" * 20 + b"\n" + b"good\n")
        self.assertEqual(list(proto.iter_bounded_lines(stream, 8)), [None, b"good"])

    def test_limit_is_inclusive_and_crlf_is_stripped(self):
        stream = io.BytesIO(b"12345678\r\n123456789\nok")
        self.assertEqual(list(proto.iter_bounded_lines(stream, 8)), [b"12345678", None, b"ok"])

    def test_unterminated_oversize_is_drained_at_eof(self):
        self.assertEqual(list(proto.iter_bounded_lines(io.BytesIO(b"a" * 50), 8)), [None])

    def test_unterminated_line_within_limit_is_yielded(self):
        self.assertEqual(list(proto.iter_bounded_lines(io.BytesIO(b"abc"), 8)), [b"abc"])

    def test_line_budget_covers_max_frame_and_header(self):
        self.assertGreater(proto.max_line_bytes(1024), 4 * ((1024 + 2) // 3))


class NormalizeDetectionsTests(unittest.TestCase):
    def test_filters_background_na_and_below_threshold_then_sorts_and_caps(self):
        boxes = [
            [0, 0, 10, 10], [1, 1, 9, 9], [2, 2, 8, 8], [3, 3, 7, 7],
            [1, 1, 4, 4], [5, 5, 15, 15], [0.5, 0.5, 9.5, 9.5], [2, 2, 6, 6],
        ]
        labels = [0, 12, 26, 17, 1, 3, 77, 85]
        scores = [0.99, 0.98, 0.97, 0.44, 0.30, 0.899, 0.50, 0.70]
        objects = worker.normalize_detections(boxes, labels, scores, 20, 20, 0.30, 3)
        self.assertEqual([obj["label"] for obj in objects], ["car", "clock", "cell phone"])
        self.assertEqual([obj["label_id"] for obj in objects], [3, 85, 77])
        self.assertEqual([obj["confidence"] for obj in objects], [0.899, 0.7, 0.5])
        for obj in objects:
            self.assertEqual(set(obj), {"label", "label_id", "confidence", "bbox"})
            self.assertLessEqual(obj["confidence"], 0.899)
        self.assertEqual(objects[0]["bbox"], [5.0, 5.0, 15.0, 15.0])

    def test_threshold_is_inclusive_and_zero_confidence_kept(self):
        objects = worker.normalize_detections([[0, 0, 2, 2], [0, 0, 2, 2]], [1, 2], [0.3, 0.0], 2, 2, 0.30, 32)
        self.assertEqual([o["confidence"] for o in objects], [0.3])
        objects = worker.normalize_detections([[0, 0, 2, 2]], [1], [0.0], 2, 2, 0.0, 32)
        self.assertEqual(objects[0]["confidence"], 0.0)

    def test_max_objects_applies_after_sorting_and_ties_keep_raw_order(self):
        boxes = [[i, i, i + 3, i + 3] for i in range(6)]
        labels = [1, 2, 3, 4, 5, 6]
        scores = [0.5, 0.8, 0.5, 0.8, 0.9, 0.5]
        objects = worker.normalize_detections(boxes, labels, scores, 20, 20, 0.0, 4)
        self.assertEqual([o["label"] for o in objects], ["airplane", "bicycle", "motorcycle", "person"])
        self.assertEqual([o["confidence"] for o in objects], [0.9, 0.8, 0.8, 0.5])
        self.assertEqual([o["label_id"] for o in objects], [5, 2, 4, 1])
        self.assertEqual(worker.normalize_detections(boxes, labels, scores, 20, 20, 0.0, 1)[0]["label"], "airplane")
        self.assertEqual(worker.normalize_detections([], [], [], 20, 20, 0.3, 32), [])

    def test_tiny_float_overshoot_is_clamped_but_real_out_of_bounds_is_invalid(self):
        objects = worker.normalize_detections([[-0.0006, -0.0004, 20.0004, 20.0003]], [1], [0.8], 20, 20, 0.3, 32)
        self.assertEqual(objects[0]["bbox"], [0.0, 0.0, 20.0, 20.0])
        for box in ([-0.01, 0, 10, 10], [0, 0, 20.01, 10], [0, 0, 10, 20.01]):
            with self.subTest(box=box), self.assertRaises(worker.InvalidEngineOutput):
                worker.normalize_detections([box], [1], [0.8], 20, 20, 0.0, 32)

    def test_invalid_labels_are_typed_invalid_engine_output(self):
        for label in (91, 100, -1, 77.0, "77", True, None):
            with self.subTest(label=repr(label)):
                with self.assertRaises(worker.InvalidEngineOutput):
                    worker.normalize_detections([[0, 0, 5, 5]], [label], [0.5], 20, 20, 0.0, 32)

    def test_invalid_confidences_are_typed_invalid_engine_output(self):
        for score in (float("nan"), float("inf"), float("-inf"), -0.001, 1.001, True, "0.5", None):
            with self.subTest(score=repr(score)):
                with self.assertRaises(worker.InvalidEngineOutput):
                    worker.normalize_detections([[0, 0, 5, 5]], [1], [score], 20, 20, 0.0, 32)

    def test_invalid_boxes_are_typed_invalid_engine_output(self):
        bad_boxes = [
            [5, 5, 5, 8], [0.0, 5, 15, 5.0], [5, 5, 2, 10], [0, 5, 10, 4],
            [float("nan"), 0, 10, 10], [0, float("inf"), 10, 10], [0, 0, 10],
            [0, 0, 10, 10, 10], "not-a-box", None, [0, 0, True, 10],
            [0, 0, 0.004, 10],
        ]
        for box in bad_boxes:
            with self.subTest(box=repr(box)):
                with self.assertRaises(worker.InvalidEngineOutput):
                    worker.normalize_detections([box], [1], [0.5], 20, 20, 0.0, 32)

    def test_mismatched_raw_lengths_and_non_sequences_are_invalid(self):
        with self.assertRaises(worker.InvalidEngineOutput):
            worker.normalize_detections([[0, 0, 5, 5]], [1, 2], [0.5], 20, 20, 0.0, 32)
        with self.assertRaises(worker.InvalidEngineOutput):
            worker.normalize_detections(None, [1], [0.5], 20, 20, 0.0, 32)

    def test_hundreds_of_raw_rows_are_capped_and_json_finite(self):
        count = 300
        boxes = [[0.0, 0.0, 10.0, 10.0] for _ in range(count)]
        labels = [1 + (index % 80) for index in range(count)]
        scores = [0.95 if index < 60 else 0.1 for index in range(count)]
        objects = worker.normalize_detections(boxes, labels, scores, 10, 10, 0.3, 32)
        self.assertEqual(len(objects), 32)
        self.assertTrue(all(obj["confidence"] == 0.95 for obj in objects))
        self.assertEqual([obj["confidence"] for obj in objects], sorted((obj["confidence"] for obj in objects), reverse=True))
        json.dumps(objects, allow_nan=False)
        self.assertLessEqual(len(worker.normalize_detections(boxes, labels, scores, 10, 10, 0.0, 32)), 32)

    def test_confidences_are_rounded_to_four_decimals_and_stay_sorted(self):
        objects = worker.normalize_detections(
            [[0, 0, 5, 5], [0, 0, 5, 5], [0, 0, 5, 5]], [1, 2, 3], [0.123456, 0.123449, 0.999999], 20, 20, 0.0, 32,
        )
        self.assertEqual([o["confidence"] for o in objects], [1.0, 0.1235, 0.1234])


class HandleRequestLogicTests(unittest.TestCase):
    def _handle(self, req, session, times):
        header = proto.validate_header(req)
        with mock.patch.object(proto, "now_ms", side_effect=times) as now_mock:
            response, exit_after = worker.handle_detect_request(req, header, session)
        return response, exit_after, now_mock.call_count

    def test_ok_echoes_request_and_returns_finite_objects(self):
        req = detect_request("ok-1", 7, 1100, 8, 6)
        session = StubSession()
        response, exit_after, calls = self._handle(req, session, [1000, 1000, 1050])
        self.assertEqual(calls, 3)
        self.assertEqual(session.calls, 1)
        self.assertFalse(exit_after)
        self.assertEqual(response["status"], "ok")
        for key in ("request_id", "generation", "expires_at_ms"):
            self.assertEqual(response[key], req[key])
        self.assertEqual(response["completed_at_ms"], 1050)
        self.assertEqual((response["width"], response["height"]), (8, 6))
        self.assertEqual(response["objects"], [VALID_OBJECT])
        self.assertEqual(response["memory"]["budget_mib"], 512)
        self.assertEqual(set(response["memory"]), {"budget_mib", "peak_allocated_mib", "allocated_mib", "reserved_mib", "free_mib"})
        json.dumps(response, allow_nan=False)

    def test_already_expired_at_start_is_half_open_and_never_calls_inference(self):
        req = detect_request("exp-0", 1, 1000)
        session = StubSession()
        response, exit_after, calls = self._handle(req, session, [1000])
        self.assertEqual(calls, 1)
        self.assertEqual(session.calls, 0)
        self.assertFalse(exit_after)
        self.assertEqual(response["status"], "expired")
        self.assertEqual(response["reason"], "expired_before_inference")
        self.assertEqual(response["observed_at_ms"], 1000)
        self.assertNotIn("objects", response)
        self.assertNotIn("completed_at_ms", response)

    def test_expiry_during_decode_is_caught_before_inference(self):
        req = detect_request("exp-1", 1, 1000)
        session = StubSession()
        response, _exit_after, calls = self._handle(req, session, [900, 1000])
        self.assertEqual(calls, 2)
        self.assertEqual(session.calls, 0)
        self.assertEqual(response["status"], "expired")
        self.assertEqual(response["reason"], "expired_before_inference")
        self.assertEqual(response["observed_at_ms"], 1000)
        self.assertNotIn("objects", response)

    def test_expiry_after_inference_discards_completed_objects(self):
        req = detect_request("exp-2", 1, 1000)
        session = StubSession()
        response, _exit_after, calls = self._handle(req, session, [900, 900, 1000])
        self.assertEqual(calls, 3)
        self.assertEqual(session.calls, 1)
        self.assertEqual(response["status"], "expired")
        self.assertEqual(response["reason"], "expired_after_inference")
        self.assertEqual(response["observed_at_ms"], 1000)
        self.assertNotIn("objects", response)
        self.assertNotIn("completed_at_ms", response)
        self.assertEqual(response["request_id"], "exp-2")

    def test_completed_just_before_expiry_is_ok(self):
        req = detect_request("exp-3", 1, 1000)
        session = StubSession()
        response, _exit_after, _calls = self._handle(req, session, [900, 900, 999])
        self.assertEqual(response["status"], "ok")
        self.assertEqual(response["completed_at_ms"], 999)
        self.assertEqual(response["objects"], [VALID_OBJECT])

    def test_invalid_image_is_refused_with_exact_echo_and_no_inference(self):
        for mutate, expected_code in (
            (lambda q: q["image"].__setitem__("format", "rgb8"), "invalid_request"),
            (lambda q: q["image"].__setitem__("width", 0), "invalid_request"),
            (lambda q: q["image"].__setitem__("data", "AAAA"), "invalid_request"),
            (lambda q: (q["image"].__setitem__("width", 4096), q["image"].__setitem__("height", 4096)), "frame_too_large"),
        ):
            req = detect_request("bad-img", 5, 1100)
            mutate(req)
            session = StubSession()
            with mock.patch.object(proto, "now_ms", return_value=1000):
                response, exit_after = worker.handle_detect_request(req, proto.validate_header(req), session)
            self.assertEqual(session.calls, 0)
            self.assertFalse(exit_after)
            self.assertEqual(response["status"], "refused")
            self.assertEqual(response["code"], expected_code)
            self.assertEqual((response["request_id"], response["generation"], response["expires_at_ms"]), ("bad-img", 5, 1100))
            self.assertFalse(response["cpu_fallback"])
            self.assertFalse(response["retry_local"])
            self.assertNotIn("objects", response)
            self.assertIsInstance(response["message"], str)

    def test_inference_refusal_is_typed_without_objects(self):
        for code, exit_after in (("cuda_oom", True), ("vram_budget_exceeded", True), ("invalid_engine_output", False), ("worker_internal", True)):
            session = StubSession(refusal=worker.InferenceRefusal(code, "typed test refusal", exit_after=exit_after))
            response, got_exit, calls = self._handle(detect_request("ref-1", 3, 1100), session, [1000, 1000])
            self.assertEqual(calls, 2)
            self.assertEqual(response["status"], "refused")
            self.assertEqual(response["code"], code)
            self.assertEqual(response["message"], "typed test refusal")
            self.assertEqual(got_exit, exit_after)
            self.assertEqual((response["request_id"], response["generation"], response["expires_at_ms"]), ("ref-1", 3, 1100))
            self.assertNotIn("objects", response)
            self.assertFalse(response["cpu_fallback"])
            self.assertFalse(response["retry_local"])

    def test_ok_response_rejects_nan_when_serialized(self):
        bad_object = {**VALID_OBJECT, "confidence": float("nan")}
        session = StubSession(result=([bad_object], 1.0, dict(MEMORY)))
        response, _exit_after, _calls = self._handle(detect_request("nan-1", 3, 1100), session, [1000, 1000, 1050])
        with self.assertRaises(ValueError):
            json.dumps(response, allow_nan=False)


class SanitizeTextTests(unittest.TestCase):
    def test_paths_long_tokens_newlines_and_length_are_bounded(self):
        secret = "C:\\Users\\alice\\AppData\\Local\\weights\\ssdlite.pth"
        raw = "failed at " + secret + "\nwith token " + "A" * 300 + " and more"
        cleaned = worker.sanitize_text(raw, limit=120, redactions=(secret,))
        self.assertNotIn("alice", cleaned)
        self.assertNotIn("C:\\Users", cleaned)
        self.assertNotIn("A" * 160, cleaned)
        self.assertNotIn("\n", cleaned)
        self.assertLessEqual(len(cleaned), 120)
        self.assertIn("failed at", cleaned)
        self.assertIn("<redacted>", cleaned)

    def test_home_prefix_is_removed(self):
        home = __import__("os").path.expanduser("~")
        cleaned = worker.sanitize_text("bad " + home + "\\private\\data.txt")
        self.assertNotIn(home, cleaned)
        self.assertIn("<home>", cleaned)


class ManifestAndEvidenceAuditTests(unittest.TestCase):
    def test_model_manifest_matches_pinned_constants_and_defaults(self):
        manifest = json.loads((TOOLS_DIR / "model-manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["engine"], proto.ENGINE)
        self.assertEqual(manifest["protocol"], proto.PROTOCOL)
        model = manifest["model"]
        self.assertEqual(model["filename"], proto.MODEL_FILENAME)
        self.assertEqual(model["bytes"], proto.MODEL_BYTES)
        self.assertEqual(model["sha256"], proto.MODEL_SHA256)
        self.assertEqual(model["source_url"], proto.MODEL_URL)
        self.assertEqual(model["license"], proto.MODEL_LICENSE)
        table = model["category_table"]
        self.assertEqual(table["slots"], len(proto.COCO_CATEGORIES))
        self.assertEqual(table["background_slot_ids"], [0])
        self.assertEqual(table["placeholder_na_slot_ids"], [i for i, name in enumerate(proto.COCO_CATEGORIES) if name == "N/A"])
        self.assertEqual(table["valid_object_class_ids_count"], len(proto.COCO_CLASS_IDS))
        defaults = manifest["defaults"]
        self.assertEqual(defaults["vram_budget_mib"], proto.DEFAULT_VRAM_BUDGET_MIB)
        self.assertEqual(defaults["min_confidence"], proto.DEFAULT_MIN_CONFIDENCE)
        self.assertEqual(defaults["max_objects"], proto.DEFAULT_MAX_OBJECTS)
        self.assertEqual(defaults["max_dim"], proto.MAX_DIM)
        self.assertEqual(defaults["max_frame_bytes"], proto.DEFAULT_MAX_FRAME_BYTES)
        offline = manifest["offline_contract"]
        self.assertFalse(offline["worker_downloads"])
        self.assertTrue(offline["no_cpu_fallback"])
        self.assertIn("weights=None", offline["builder_call"])
        self.assertIn("weights_backbone=None", offline["builder_call"])
        self.assertIn("weights_only=True", offline["state_load"])
        notice = (TOOLS_DIR / "NOTICE").read_text(encoding="utf-8")
        self.assertIn("BSD 3-Clause License", notice)
        self.assertIn(proto.MODEL_SHA256, notice)
        self.assertIn("torchvision", notice)
        self.assertIn("No\nUltralytics/YOLO or AGPL model, code or weights are used", notice)

    def test_deliverables_contain_no_weights_images_or_raw_evidence(self):
        forbidden_suffixes = {".pth", ".pt", ".bin", ".onnx", ".png", ".jpg", ".jpeg", ".gif", ".bmp", ".webp", ".rgba8"}
        files = [path for path in TOOLS_DIR.rglob("*") if path.is_file() and "__pycache__" not in path.parts]
        self.assertTrue(files)
        for path in files:
            self.assertNotIn(path.suffix.lower(), forbidden_suffixes, str(path))
        evidence_files = sorted((TOOLS_DIR / "evidence").glob("*.json"))
        self.assertEqual([p.name for p in evidence_files], ["gpu-protocol-smoke-2026-12-30.json", "gpu-selftest-2026-12-30.json"])
        for path in evidence_files:
            text = path.read_text(encoding="utf-8")
            payload = json.loads(text)
            self.assertTrue({"evidence", "protocol"}.issubset(payload), path.name)
            self.assertIsNone(re.search(r"(?i)(?:[A-Z]:[\\/]|/Users/|/home/|/mnt/[a-z]/)", text), path.name)
            self.assertNotIn("HyperReactor-Workspace", text)
            self.assertNotIn("local-vision-cache", text)
            self.assertIsNone(re.search(r"[A-Za-z0-9+/]{160,}={0,2}", text), path.name)
            self.assertNotIn(chr(34) + "data" + chr(34) + ":", text)
            self.assertNotIn(chr(34) + "image" + chr(34) + ":", text)


if __name__ == "__main__":
    unittest.main()
    unittest.main()
