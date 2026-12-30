#!/usr/bin/env python3
"""Local object detector prototype worker: SSDLite320 on CUDA, JSONL on stdio.

This is phase 1 of docs/LOCAL-DETECTOR.md: a Python worker speaking protocol 1.
It is intentionally independent from the local OCR tool and its wire names.

Runtime properties:
* One torchvision SSDLite320 MobileNetV3-Large COCO model, pinned by size AND
  SHA-256.  The checkpoint is read from an explicit local --weights path.  The
  architecture is built with weights=None and weights_backbone=None, then the
  state_dict is loaded with torch.load(..., weights_only=True).  No URL loader
  or download fallback is reachable from this worker.
* CUDA-only.  Missing CUDA, an unusable device, insufficient free VRAM, a tiny
  allocator budget, or a CUDA OOM are typed startup/request refusals with a
  non-zero exit.  There is no CPU inference branch and no retry on CPU.
* Only labels, xyxy boxes, confidences, sizes, generation/expiry echoes and
  numeric timing/VRAM diagnostics leave the process.  Frame bytes stay in local
  memory and are never logged, saved or echoed.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import importlib.metadata
import json
import math
import os
import platform
import re
import stat
import sys
import time
from datetime import datetime, timezone
from typing import Any

try:
    from . import detector_protocol as proto
except ImportError:  # direct script execution: tools/local_detector is sys.path[0]
    import detector_protocol as proto

MIB = 1024.0 * 1024.0
BBOX_EPS = 1e-3
BUDGET_EPS_MIB = 0.05
WARMUP_SIDE = 320
BBOX_DECIMALS = 2
CONFIDENCE_DECIMALS = 4

EXIT_OK = 0
EXIT_BAD_ARGS = 1
EXIT_CUDA_UNAVAILABLE = 2
EXIT_VRAM_INSUFFICIENT = 3
EXIT_MODEL = 4
EXIT_VRAM_BUDGET_EXCEEDED = 5
EXIT_CUDA_OOM = 6
EXIT_INTERNAL = 7


class StartupError(Exception):
    """Fatal, typed startup failure. Nothing has been served when this is raised."""

    def __init__(self, code: str, message: str, exit_code: int, details: dict | None = None):
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_code = exit_code
        self.details = details or {}


class InferenceRefusal(Exception):
    """Typed per-request refusal; exit_after means the child cannot serve more work."""

    def __init__(self, code: str, message: str, exit_after: bool = False):
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_after = exit_after


class InvalidEngineOutput(ValueError):
    """The model produced a value outside the detector result contract."""


class UsageError(Exception):
    """argparse usage error routed into the typed JSON protocol instead of stderr+exit."""


class JsonArgumentParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        raise UsageError(message)


def emit(obj: dict) -> None:
    """One strict JSON line on stdout. allow_nan=False is deliberate."""
    sys.stdout.write(json.dumps(obj, ensure_ascii=False, separators=(",", ":"), allow_nan=False) + "\n")
    sys.stdout.flush()


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sanitize_text(text: str, limit: int = 400, redactions: tuple[str, ...] = ()) -> str:
    """Bound diagnostic text and strip local paths / token-like runs / newlines."""
    for value in redactions:
        if value:
            text = text.replace(value, "<redacted>")
    home = os.path.expanduser("~")
    if home and home not in ("~", "/"):
        text = text.replace(home, "<home>")
    text = text.replace("\r", " ").replace("\n", " ").strip()
    text = re.sub(r"(?:[A-Za-z]:[\\/]|\\\\)[^\s'\"<>]+", "<local-path>", text)
    text = re.sub(r"[A-Za-z0-9+/=_-]{160,}", "<redacted-long-token>", text)
    return text[:limit]


def startup_error_response(code: str, message: str, details: dict | None = None) -> dict:
    return {
        "type": "startup_error",
        "protocol": proto.PROTOCOL,
        "code": code,
        "message": message,
        "details": details or {},
        "cpu_fallback": False,
        "retry_local": False,
    }


def exit_code_for_refusal_code(code: str) -> int:
    if code == "cuda_oom":
        return EXIT_CUDA_OOM
    if code == "vram_budget_exceeded":
        return EXIT_VRAM_BUDGET_EXCEEDED
    if code in ("cuda_unavailable", "torch_unavailable"):
        return EXIT_CUDA_UNAVAILABLE
    if code == "vram_insufficient":
        return EXIT_VRAM_INSUFFICIENT
    if code in ("model_missing", "model_checksum_mismatch", "model_load_failed", "engine_unavailable"):
        return EXIT_MODEL
    return EXIT_INTERNAL


def _is_plain_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def normalize_detections(
    boxes: Any,
    labels: Any,
    scores: Any,
    width: int,
    height: int,
    min_confidence: float,
    max_objects: int,
) -> list[dict]:
    """Validate raw SSDLite outputs, drop placeholders/thresholded rows, sort and cap.

    boxes: N x [x1, y1, x2, y2] in input pixels, labels: integer torchvision COCO
    slot ids, scores: confidences.  Any malformed raw row that is not a filtered
    background/N/A slot raises InvalidEngineOutput; no bad numeric or label is ever
    emitted.  Output objects are sorted by confidence descending (raw index breaks
    ties), rounded to 4 decimals, and contain only label, label_id, confidence and
    bbox.  Bbox is x1,y1,x2,y2 in the original frame's pixel coordinates.
    """
    if not (isinstance(boxes, (list, tuple)) and isinstance(labels, (list, tuple)) and isinstance(scores, (list, tuple))):
        raise InvalidEngineOutput("raw boxes, labels and scores must be sequences")
    if not (len(boxes) == len(labels) == len(scores)):
        raise InvalidEngineOutput("raw boxes, labels and scores lengths differ")
    kept: list[tuple[float, int, str, int, list[float]]] = []
    for index in range(len(labels)):
        label_id = labels[index]
        if not isinstance(label_id, int) or isinstance(label_id, bool):
            raise InvalidEngineOutput(f"raw detection {index}: label_id is not an integer")
        if not (0 <= label_id < len(proto.COCO_CATEGORIES)):
            raise InvalidEngineOutput(f"raw detection {index}: label_id is outside the 91-slot COCO table")
        label = proto.COCO_CATEGORIES[label_id]
        if label in proto.PLACEHOLDER_LABELS:
            # Background (slot 0) and the ten N/A padding slots are not objects.
            continue
        score = scores[index]
        if not _is_plain_number(score) or not (0.0 <= float(score) <= 1.0):
            raise InvalidEngineOutput(f"raw detection {index}: confidence must be finite in [0, 1]")
        box = boxes[index]
        if not isinstance(box, (list, tuple)) or len(box) != 4:
            raise InvalidEngineOutput(f"raw detection {index}: bbox must be [x1, y1, x2, y2]")
        if not all(_is_plain_number(value) for value in box):
            raise InvalidEngineOutput(f"raw detection {index}: bbox coordinates must be finite numbers")
        x1, y1, x2, y2 = (float(value) for value in box)
        if x1 < -BBOX_EPS or y1 < -BBOX_EPS or x2 > width + BBOX_EPS or y2 > height + BBOX_EPS:
            raise InvalidEngineOutput(f"raw detection {index}: bbox lies outside the {width}x{height} frame")
        x1 = min(max(x1, 0.0), float(width))
        x2 = min(max(x2, 0.0), float(width))
        y1 = min(max(y1, 0.0), float(height))
        y2 = min(max(y2, 0.0), float(height))
        if not (x1 < x2 and y1 < y2):
            raise InvalidEngineOutput(f"raw detection {index}: bbox is reversed or has zero area")
        bbox = [round(x1, BBOX_DECIMALS), round(y1, BBOX_DECIMALS), round(x2, BBOX_DECIMALS), round(y2, BBOX_DECIMALS)]
        if not (0.0 <= bbox[0] < bbox[2] <= width and 0.0 <= bbox[1] < bbox[3] <= height):
            raise InvalidEngineOutput(f"raw detection {index}: bbox is empty or outside the frame after rounding")
        kept.append((float(score), index, label, label_id, bbox))
    selected = [row for row in kept if row[0] >= min_confidence]
    selected.sort(key=lambda row: (-row[0], row[1]))
    objects: list[dict] = []
    for score, _index, label, label_id, bbox in selected[:max_objects]:
        confidence = round(score, CONFIDENCE_DECIMALS)
        if not math.isfinite(confidence) or not (0.0 <= confidence <= 1.0):
            raise InvalidEngineOutput("confidence became invalid after rounding")
        objects.append({"label": label, "label_id": label_id, "confidence": confidence, "bbox": bbox})
    return objects


class DetectorSession:
    """One CUDA-only SSDLite320 session with pinned local weights and a VRAM budget."""

    def __init__(self, args: argparse.Namespace):
        self.args = args
        self.weights_path = os.path.abspath(os.path.expanduser(args.weights))
        self.budget_mib = int(args.vram_budget_mib)
        self.budget_bytes = self.budget_mib * 1024 * 1024
        self.min_confidence = float(args.min_confidence)
        self.max_objects = int(args.max_objects)
        self.max_frame_bytes = int(args.max_frame_bytes)
        self.max_line_bytes = proto.max_line_bytes(self.max_frame_bytes)
        self.device_index = int(args.device_index)
        self.device: Any = None
        self.torch: Any = None
        self._verify_weights_file()
        self._load()

    def _weights_problem(self, message: str, details: dict) -> None:
        raise StartupError("model_checksum_mismatch", message, EXIT_MODEL, details)

    def _verify_weights_file(self) -> None:
        """Size + SHA-256 check before any torch import or download-capable code."""
        try:
            info = os.stat(self.weights_path)
        except FileNotFoundError:
            raise StartupError(
                "model_missing", "pinned weights file is missing at the configured local path; downloads are disabled",
                EXIT_MODEL, {"phase": "weights_check", "expected_bytes": proto.MODEL_BYTES},
            ) from None
        except OSError:
            raise StartupError(
                "model_missing", "pinned weights file cannot be read at the configured local path; downloads are disabled",
                EXIT_MODEL, {"phase": "weights_check", "expected_bytes": proto.MODEL_BYTES},
            ) from None
        if not stat.S_ISREG(info.st_mode):
            raise StartupError(
                "model_missing", "configured weights path is not a regular file; downloads are disabled",
                EXIT_MODEL, {"phase": "weights_check", "expected_bytes": proto.MODEL_BYTES},
            )
        base_details = {
            "phase": "weights_check",
            "expected_bytes": proto.MODEL_BYTES,
            "actual_bytes": int(info.st_size),
            "expected_sha256": proto.MODEL_SHA256,
        }
        if info.st_size != proto.MODEL_BYTES:
            self._weights_problem(
                f"weights file size is {info.st_size} bytes, expected {proto.MODEL_BYTES}; refusing the file",
                {**base_details, "actual_sha256": None},
            )
        digest = hashlib.sha256()
        try:
            with open(self.weights_path, "rb") as handle:
                for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                    digest.update(chunk)
        except OSError:
            raise StartupError(
                "model_missing", "pinned weights file could not be read during hash verification",
                EXIT_MODEL, {"phase": "weights_check", "expected_bytes": proto.MODEL_BYTES},
            ) from None
        actual = digest.hexdigest()
        if actual != proto.MODEL_SHA256:
            self._weights_problem(
                "weights file SHA-256 does not match the pinned torchvision checkpoint; refusing the file",
                {**base_details, "actual_sha256": actual},
            )
        self.weights_sha256 = actual
        self.weights_bytes = int(info.st_size)

    def _oom(self, exc: BaseException) -> bool:
        names = {cls.__name__ for cls in type(exc).__mro__}
        if "OutOfMemoryError" in names:
            return True
        return isinstance(exc, RuntimeError) and "out of memory" in str(exc).lower()

    def _clean_exc(self, exc: BaseException) -> str:
        return sanitize_text(
            f"{type(exc).__name__}: {exc}",
            redactions=(self.weights_path, os.path.dirname(self.weights_path), os.path.expanduser("~")),
        )

    def _memory(self) -> dict:
        torch = self.torch
        idx = self.device_index
        torch.cuda.synchronize(idx)
        free, total = torch.cuda.mem_get_info(idx)
        return {
            "budget_mib": self.budget_mib,
            "allocated_mib": round(torch.cuda.memory_allocated(idx) / MIB, 2),
            "reserved_mib": round(torch.cuda.memory_reserved(idx) / MIB, 2),
            "peak_allocated_mib": round(torch.cuda.max_memory_allocated(idx) / MIB, 2),
            "free_mib": round(free / MIB, 2),
            "total_mib": round(total / MIB, 2),
        }

    def _load(self) -> None:
        # Weights were verified before this method, so a missing/tampered file fails fast.
        try:
            import torch
        except Exception as exc:
            raise StartupError("torch_unavailable", sanitize_text(f"{type(exc).__name__}: {exc}"), EXIT_CUDA_UNAVAILABLE) from None
        self.torch = torch
        if not bool(torch.cuda.is_available()):
            raise StartupError(
                "cuda_unavailable", "torch.cuda.is_available() is false; CPU detector inference is not permitted",
                EXIT_CUDA_UNAVAILABLE, {"cpu_fallback": False},
            )
        idx = self.device_index
        try:
            torch.cuda.set_device(idx)
            self.device = torch.device("cuda", idx)
            self.device_name = str(torch.cuda.get_device_name(idx))
            free, total = torch.cuda.mem_get_info(idx)
        except Exception as exc:
            raise StartupError("cuda_unavailable", sanitize_text(f"{type(exc).__name__}: {exc}"), EXIT_CUDA_UNAVAILABLE, {"device_index": idx}) from None
        self.total_bytes = int(total)
        self.free_bytes_before = int(free)
        self.free_mib_before = round(free / MIB, 2)
        self.total_mib = round(total / MIB, 2)
        if free < self.budget_bytes:
            raise StartupError(
                "vram_insufficient",
                f"free VRAM {free / MIB:.1f} MiB is below the declared budget {self.budget_mib} MiB",
                EXIT_VRAM_INSUFFICIENT,
                {"budget_mib": self.budget_mib, "free_mib": self.free_mib_before, "total_mib": self.total_mib},
            )
        try:
            # Hard cap for this process's torch CUDA caching allocator, set before model work.
            torch.cuda.set_per_process_memory_fraction(self.budget_bytes / self.total_bytes, idx)
        except Exception as exc:
            raise StartupError(
                "vram_budget_failed", "could not install the per-process CUDA allocator budget: " + self._clean_exc(exc),
                EXIT_INTERNAL, {"budget_mib": self.budget_mib},
            ) from None
        try:
            import torchvision
            from torchvision.models.detection import ssdlite320_mobilenet_v3_large, SSDLite320_MobileNet_V3_Large_Weights
            from PIL import Image
        except Exception as exc:
            raise StartupError("engine_unavailable", "torchvision/Pillow import failed: " + sanitize_text(f"{type(exc).__name__}: {exc}"), EXIT_MODEL, {"phase": "import"}) from None
        self.torchvision = torchvision
        self.Image = Image
        self.torchvision_version = str(getattr(torchvision, "__version__", "unknown"))
        try:
            self.torchvision_dist_version = str(importlib.metadata.version("torchvision"))
        except Exception:
            self.torchvision_dist_version = "unknown"
        try:
            weights_enum = SSDLite320_MobileNet_V3_Large_Weights.COCO_V1
            categories = list(weights_enum.meta.get("categories", []))
            transforms = weights_enum.transforms()
        except Exception as exc:
            raise StartupError("engine_unavailable", "could not read torchvision weight metadata/transforms: " + sanitize_text(f"{type(exc).__name__}: {exc}"), EXIT_MODEL, {"phase": "metadata"}) from None
        if tuple(categories) != proto.COCO_CATEGORIES:
            raise StartupError(
                "engine_metadata_mismatch", "runtime COCO category table does not match the pinned 91-slot table",
                EXIT_MODEL, {"expected_classes_count": len(proto.COCO_CLASS_IDS), "runtime_slots": len(categories)},
            )
        self.transforms = transforms
        load_started = time.perf_counter()
        try:
            # Both None: architecture only.  The pretrained builders (weights enum or
            # default weights_backbone) would reach a URL downloader and are not used.
            model = ssdlite320_mobilenet_v3_large(weights=None, weights_backbone=None)
        except Exception as exc:
            raise StartupError("model_load_failed", "SSDLite320 architecture construction failed: " + self._clean_exc(exc), EXIT_MODEL, {"phase": "architecture"}) from None
        try:
            state = torch.load(self.weights_path, map_location="cpu", weights_only=True)
        except Exception as exc:
            raise StartupError("model_load_failed", "torch.load(weights_only=True) failed for the verified weights: " + self._clean_exc(exc), EXIT_MODEL, {"phase": "state_load"}) from None
        if not isinstance(state, dict) or not state:
            raise StartupError("model_load_failed", "verified weights file did not contain a non-empty state_dict", EXIT_MODEL, {"phase": "state_load"})
        try:
            model.load_state_dict(state, strict=True)
        except Exception as exc:
            raise StartupError("model_load_failed", "state_dict does not match the SSDLite320 architecture: " + self._clean_exc(exc), EXIT_MODEL, {"phase": "state_load"}) from None
        model.eval()
        model.requires_grad_(False)
        try:
            model = model.to(self.device)
        except Exception as exc:
            if self._oom(exc):
                raise StartupError("cuda_oom", "CUDA out of memory while moving the model to the device", EXIT_CUDA_OOM, {"phase": "to_device", "budget_mib": self.budget_mib}) from None
            raise StartupError("model_load_failed", "moving SSDLite320 to CUDA failed: " + self._clean_exc(exc), EXIT_MODEL, {"phase": "to_device"}) from None
        self.model = model
        # Fail closed if any tensor fell back to CPU or another device.
        elsewhere: list[str] = []
        for name, tensor in list(model.named_parameters()) + list(model.named_buffers()):
            if tensor.device.type != "cuda" or tensor.device.index != idx:
                elsewhere.append(name)
        if elsewhere:
            raise StartupError(
                "cpu_fallback_refused", f"{len(elsewhere)} model tensor(s) are not on cuda:{idx}; refusing CPU execution",
                EXIT_INTERNAL, {"phase": "device_check", "non_cuda_tensors": len(elsewhere)},
            )
        self.load_ms = round((time.perf_counter() - load_started) * 1000.0, 2)
        self.warmup = self._warmup()
        self.vram = self._memory()
        self.vram["free_mib_before_load"] = self.free_mib_before
        self._check_budget(self.vram, phase="warmup", startup=True)

    def _warmup(self) -> dict:
        torch = self.torch
        idx = self.device_index
        try:
            probe_image = self.Image.new("RGB", (WARMUP_SIDE, WARMUP_SIDE), (127, 127, 127))
            tensor = self.transforms(probe_image).to(self.device)
            torch.cuda.synchronize(idx)
        except Exception as exc:
            raise StartupError("model_load_failed", "warmup input preparation failed: " + self._clean_exc(exc), EXIT_MODEL, {"phase": "warmup"}) from None
        started = time.perf_counter()
        try:
            with torch.inference_mode():
                self.model([tensor])
            torch.cuda.synchronize(idx)
        except Exception as exc:
            if self._oom(exc):
                raise StartupError("cuda_oom", "CUDA out of memory during warmup", EXIT_CUDA_OOM, {"phase": "warmup", "budget_mib": self.budget_mib}) from None
            raise StartupError("model_load_failed", "warmup forward failed: " + self._clean_exc(exc), EXIT_MODEL, {"phase": "warmup"}) from None
        return {
            "runs": 1,
            "width": WARMUP_SIDE,
            "height": WARMUP_SIDE,
            "ms": round((time.perf_counter() - started) * 1000.0, 3),
        }

    def _check_budget(self, memory: dict, phase: str, *, startup: bool, exit_after: bool = False) -> None:
        used = max(memory["peak_allocated_mib"], memory["reserved_mib"])
        if used <= self.budget_mib + BUDGET_EPS_MIB:
            return
        message = (
            f"CUDA allocator used peak {memory['peak_allocated_mib']} MiB / reserved {memory['reserved_mib']} MiB "
            f"above the declared budget {self.budget_mib} MiB"
        )
        details = {
            "budget_mib": self.budget_mib, "peak_allocated_mib": memory["peak_allocated_mib"],
            "reserved_mib": memory["reserved_mib"], "phase": phase,
        }
        if startup:
            raise StartupError("vram_budget_exceeded", message, EXIT_VRAM_BUDGET_EXCEEDED, details)
        raise InferenceRefusal("vram_budget_exceeded", message, exit_after=exit_after)

    def ready_info(self) -> dict:
        return {
            "type": "ready",
            "protocol": proto.PROTOCOL,
            "engine": proto.ENGINE,
            "engine_version": self.torchvision_version,
            "engine_dist_version": self.torchvision_dist_version,
            "torch": str(self.torch.__version__),
            "cuda": str(self.torch.version.cuda),
            "python": platform.python_version(),
            "device": f"cuda:{self.device_index}",
            "device_name": self.device_name,
            "model_filename": proto.MODEL_FILENAME,
            "model_sha256": proto.MODEL_SHA256,
            "weights_bytes": proto.MODEL_BYTES,
            "model_license": proto.MODEL_LICENSE,
            "vram": self.vram,
            "load_ms": self.load_ms,
            "warmup": self.warmup,
            "classes_count": len(proto.COCO_CLASS_IDS),
            "min_confidence": self.min_confidence,
            "max_objects": self.max_objects,
            "max_dim": proto.MAX_DIM,
            "max_frame_bytes": self.max_frame_bytes,
            "network": "local_weights_only_downloads_disabled",
            "cpu_fallback": False,
        }

    def detect_raw(self, raw: bytes, width: int, height: int) -> tuple[list[dict], float, dict]:
        if len(raw) != width * height * 4:
            raise InferenceRefusal("invalid_request", "rgba8 byte length does not match width*height*4")
        try:
            # Alpha is dropped, not composited; RGB channels are passed through unchanged.
            image = self.Image.frombytes("RGBA", (width, height), raw).convert("RGB")
        except Exception as exc:
            raise InferenceRefusal("invalid_request", "rgba8 frame could not be converted to RGB: " + self._clean_exc(exc)) from None
        return self.detect_image(image, width, height)

    def detect_image(self, image: Any, width: int, height: int) -> tuple[list[dict], float, dict]:
        torch = self.torch
        idx = self.device_index
        try:
            torch.cuda.synchronize(idx)
            torch.cuda.reset_peak_memory_stats(idx)
        except Exception as exc:
            if self._oom(exc):
                raise InferenceRefusal("cuda_oom", "CUDA out of memory while synchronizing inference", exit_after=True) from None
            raise InferenceRefusal("worker_internal", "CUDA synchronization failed before inference: " + self._clean_exc(exc), exit_after=True) from None
        started = time.perf_counter()
        try:
            try:
                tensor = self.transforms(image)
            except Exception as exc:
                raise InferenceRefusal("invalid_request", "frame preprocessing failed: " + self._clean_exc(exc)) from None
            tensor = tensor.to(self.device)
            with torch.inference_mode():
                predictions = self.model([tensor])
            torch.cuda.synchronize(idx)
            if not isinstance(predictions, (list, tuple)) or len(predictions) != 1:
                raise InvalidEngineOutput("model must return exactly one prediction dict for one input image")
            prediction = predictions[0]
            if not isinstance(prediction, dict) or any(key not in prediction for key in ("boxes", "labels", "scores")):
                raise InvalidEngineOutput("prediction must be a dict containing boxes, labels and scores")
            boxes_tensor, labels_tensor, scores_tensor = prediction["boxes"], prediction["labels"], prediction["scores"]
            if getattr(boxes_tensor, "ndim", None) != 2 or tuple(boxes_tensor.shape[1:]) != (4,):
                raise InvalidEngineOutput("prediction boxes must have shape N x 4")
            if getattr(labels_tensor, "ndim", None) != 1 or getattr(scores_tensor, "ndim", None) != 1:
                raise InvalidEngineOutput("prediction labels and scores must be one-dimensional")
            if not (int(boxes_tensor.shape[0]) == int(labels_tensor.shape[0]) == int(scores_tensor.shape[0])):
                raise InvalidEngineOutput("prediction boxes, labels and scores counts differ")
            boxes = boxes_tensor.detach().to("cpu").tolist()
            labels = labels_tensor.detach().to("cpu").tolist()
            scores = scores_tensor.detach().to("cpu").tolist()
        except InferenceRefusal:
            raise
        except InvalidEngineOutput:
            raise
        except Exception as exc:
            if self._oom(exc):
                raise InferenceRefusal("cuda_oom", "CUDA out of memory during detection; no CPU retry is permitted", exit_after=True) from None
            raise InferenceRefusal("worker_internal", "detection failed: " + self._clean_exc(exc), exit_after=True) from None
        latency_ms = round((time.perf_counter() - started) * 1000.0, 3)
        try:
            memory = self._memory()
        except Exception as exc:
            raise InferenceRefusal("worker_internal", "CUDA memory accounting failed: " + self._clean_exc(exc), exit_after=True) from None
        self._check_budget(memory, phase="inference", startup=False, exit_after=True)
        try:
            objects = normalize_detections(boxes, labels, scores, width, height, self.min_confidence, self.max_objects)
        except InvalidEngineOutput as exc:
            raise InferenceRefusal("invalid_engine_output", str(exc), exit_after=False) from None
        return objects, latency_ms, memory


def handle_detect_request(req: dict, header: dict, session: DetectorSession) -> tuple[dict, bool]:
    """Return (result response, exit_after) for a request with an already validated header."""
    expires_at_ms = header["expires_at_ms"]
    started_at = proto.now_ms()
    if started_at >= expires_at_ms:
        return proto.expired_response(header, "expired_before_inference", started_at), False
    try:
        raw = proto.validate_image(req.get("image"), session.max_frame_bytes)
    except proto.ImageError as exc:
        return proto.refused_response(header, exc.code, exc.message), False
    width = req["image"]["width"]
    height = req["image"]["height"]
    before_inference = proto.now_ms()
    if before_inference >= expires_at_ms:
        return proto.expired_response(header, "expired_before_inference", before_inference), False
    try:
        objects, latency_ms, memory = session.detect_raw(raw, width, height)
    except InferenceRefusal as refusal:
        return proto.refused_response(header, refusal.code, refusal.message), refusal.exit_after
    completed_at_ms = proto.now_ms()
    if completed_at_ms >= expires_at_ms:
        return proto.expired_response(header, "expired_after_inference", completed_at_ms), False
    response = {
        "type": "result",
        "status": "ok",
        "request_id": header["request_id"],
        "generation": header["generation"],
        "expires_at_ms": expires_at_ms,
        "completed_at_ms": completed_at_ms,
        "width": width,
        "height": height,
        "objects": objects,
        "latency_ms": latency_ms,
        "memory": {key: memory[key] for key in ("budget_mib", "peak_allocated_mib", "allocated_mib", "reserved_mib", "free_mib")},
    }
    return response, False


def _ms_stats(values: list[float]) -> dict:
    if not values:
        return {"count": 0, "min": None, "p50": None, "p95": None, "max": None}
    ordered = sorted(values)
    def pct(q: float) -> float:
        return ordered[min(len(ordered) - 1, max(0, math.ceil(q * len(ordered)) - 1))]
    return {
        "count": len(ordered), "min": round(ordered[0], 3), "p50": round(pct(0.5), 3),
        "p95": round(pct(0.95), 3), "max": round(ordered[-1], 3),
    }


def run_self_test(session: DetectorSession, runs: int, out_path: str | None = None) -> int:
    """In-process protocol-handler smoke on the procedural synthetic icon scene.

    This is pipeline evidence, not UI accuracy: it sends the same rgba8 frame to
    the same session's handle_detect_request path runs times after one load.
    """
    try:
        from . import make_fixture
    except ImportError:
        import make_fixture
    image = make_fixture.render_synthetic_scene()
    raw = make_fixture.rgba8_bytes(image)
    width, height = image.size
    results: list[dict] = []
    failed = False
    exit_after_code: str | None = None
    for index in range(runs):
        request_id = f"selftest-{index}"
        generation = index + 1
        expires = proto.now_ms() + 60000
        request = {
            "type": "detect",
            "request_id": request_id,
            "generation": generation,
            "expires_at_ms": expires,
            "image": {
                "format": "rgba8", "width": width, "height": height,
                "data": base64.b64encode(raw).decode("ascii"),
            },
        }
        header = proto.validate_header(request)
        started = time.perf_counter()
        response, exit_after = handle_detect_request(request, header, session)
        wall_ms = round((time.perf_counter() - started) * 1000.0, 3)
        entry: dict[str, Any] = {
            "run": index, "request_id": request_id, "generation": generation,
            "status": response.get("status"), "wall_ms": wall_ms,
        }
        if response.get("status") == "ok":
            entry.update({
                "echo_ok": response.get("request_id") == request_id and response.get("generation") == generation and response.get("expires_at_ms") == expires,
                "completed_at_ms": response.get("completed_at_ms"), "expires_at_ms": response.get("expires_at_ms"),
                "width": response.get("width"), "height": response.get("height"),
                "objects": response.get("objects"), "object_count": len(response.get("objects", [])),
                "latency_ms": response.get("latency_ms"), "memory": response.get("memory"),
            })
        else:
            failed = True
            entry.update({"code": response.get("code"), "reason": response.get("reason")})
            if exit_after:
                exit_after_code = str(response.get("code"))
        results.append(entry)
        if exit_after:
            break
    ok_entries = [entry for entry in results if entry.get("status") == "ok"]
    warm_wall = [entry["wall_ms"] for entry in ok_entries[1:]]
    warm_latency = [entry["latency_ms"] for entry in ok_entries[1:]]
    counts = [entry["object_count"] for entry in ok_entries]
    labels_seen = sorted({obj["label"] for entry in ok_entries for obj in entry["objects"]})
    phone_runs = [entry for entry in ok_entries if any(obj["label"] == "cell phone" for obj in entry["objects"])]
    phone_conf = [max(obj["confidence"] for obj in entry["objects"] if obj["label"] == "cell phone") for entry in phone_runs]
    evidence = {
        "type": "evidence",
        "evidence": "local_detector_worker_self_test",
        "protocol": proto.PROTOCOL,
        "generated_at_utc": utc_now(),
        "scope": "In-process handle_detect_request smoke after one model load on a procedural Pillow icon scene; checks pipeline, filtering, echoes and expiry; NOT UI accuracy, throughput, co-residency or a latency guarantee.",
        "fixture": {
            "description": make_fixture.DESCRIPTION,
            "width": width, "height": height,
            "rgba8_sha256": hashlib.sha256(raw).hexdigest(),
            "png_sha256": make_fixture.png_sha256(image),
        },
        "environment": {
            "os": platform.platform(), "python": platform.python_version(),
            "torch": str(session.torch.__version__),
            "torchvision": session.torchvision_version,
            "torchvision_dist_version": session.torchvision_dist_version,
            "cuda_runtime": str(session.torch.version.cuda),
            "device_name": session.device_name,
        },
        "worker": session.ready_info(),
        "runs": results,
        "summary": {
            "runs_requested": runs, "runs_completed": len(results), "ok_runs": len(ok_entries),
            "all_ok": (not failed) and len(results) == runs and len(ok_entries) == runs,
            "all_echo_ok": bool(ok_entries) and all(entry.get("echo_ok") for entry in ok_entries),
            "object_counts": counts,
            "labels_seen": labels_seen,
            "cell_phone_detected_runs": len(phone_runs),
            "cell_phone_confidences": phone_conf,
            "warm_wall_ms_runs": warm_wall,
            "warm_wall_ms": _ms_stats(warm_wall),
            "warm_latency_ms_runs": warm_latency,
            "warm_latency_ms": _ms_stats(warm_latency),
            "max_peak_allocated_mib": max((entry["memory"]["peak_allocated_mib"] for entry in ok_entries), default=None),
            "max_reserved_mib": max((entry["memory"]["reserved_mib"] for entry in ok_entries), default=None),
        },
    }
    if out_path:
        try:
            with open(os.path.expanduser(out_path), "w", encoding="utf-8", newline="\n") as handle:
                json.dump(evidence, handle, ensure_ascii=False, indent=2, allow_nan=False)
                handle.write("\n")
        except Exception:
            emit(startup_error_response("bad_args", "could not write the self-test --out file", {"phase": "self_test_out"}))
            return EXIT_BAD_ARGS
    emit(evidence)
    if not evidence["summary"]["all_ok"]:
        if exit_after_code:
            return exit_code_for_refusal_code(exit_after_code)
        return EXIT_INTERNAL
    return EXIT_OK


def build_parser() -> argparse.ArgumentParser:
    parser = JsonArgumentParser(description="CUDA-only local SSDLite320 detector worker (JSONL over stdio)")
    parser.add_argument("--weights", required=True, help="path to the pinned local .pth checkpoint; never downloaded")
    parser.add_argument("--vram-budget-mib", type=int, default=proto.DEFAULT_VRAM_BUDGET_MIB)
    parser.add_argument("--min-confidence", type=float, default=proto.DEFAULT_MIN_CONFIDENCE)
    parser.add_argument("--max-objects", type=int, default=proto.DEFAULT_MAX_OBJECTS)
    parser.add_argument("--max-frame-bytes", type=int, default=proto.DEFAULT_MAX_FRAME_BYTES)
    parser.add_argument("--device-index", type=int, default=0)
    parser.add_argument("--self-test", action="store_true", help="run an in-process synthetic smoke and emit sanitized evidence JSON")
    parser.add_argument("--runs", type=int, default=4, help="self-test runs after one load")
    parser.add_argument("--out", default=None, help="optional scratch path for the sanitized self-test evidence (outside the repo)")
    return parser


def validate_cli_args(args: argparse.Namespace) -> str | None:
    if args.vram_budget_mib < 1:
        return "--vram-budget-mib must be a positive integer"
    if not math.isfinite(args.min_confidence) or not (0.0 <= args.min_confidence <= 1.0):
        return "--min-confidence must be finite and within [0, 1]"
    if not (1 <= args.max_objects <= proto.MAX_OBJECTS_LIMIT):
        return f"--max-objects must be an integer in 1..{proto.MAX_OBJECTS_LIMIT}"
    if not (1 <= args.max_frame_bytes <= proto.MAX_FRAME_BYTES_LIMIT):
        return f"--max-frame-bytes must be an integer in 1..{proto.MAX_FRAME_BYTES_LIMIT}"
    if args.device_index < 0:
        return "--device-index must be non-negative"
    if args.runs < 1 or args.runs > 1000:
        return "--runs must be an integer in 1..1000"
    return None


def serve_requests(session: DetectorSession) -> int:
    """Serve stdin JSONL until shutdown/EOF; malformed input never escapes as a traceback."""
    for line in proto.iter_bounded_lines(sys.stdin.buffer, session.max_line_bytes):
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
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "invalid_request",
                  "message": "request must be a JSON object"})
            continue
        request_type = request.get("type")
        if request_type == "shutdown":
            break
        if request_type != "detect":
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "invalid_request",
                  "message": "request type must be 'detect' or 'shutdown'"})
            continue
        try:
            header = proto.validate_header(request)
        except proto.HeaderError as exc:
            emit({"type": "error", "protocol": proto.PROTOCOL, "code": "invalid_request", "message": str(exc)})
            continue
        try:
            response, exit_after = handle_detect_request(request, header, session)
        except Exception as exc:
            # Unexpected error after a valid envelope: typed echo, no traceback, stop.
            emit(proto.refused_response(header, "worker_internal", "unexpected worker error: " + session._clean_exc(exc)))
            return EXIT_INTERNAL
        try:
            emit(response)
        except Exception:
            return EXIT_INTERNAL
        if exit_after:
            return exit_code_for_refusal_code(str(response.get("code")))
    return EXIT_OK


def main(argv: list[str] | None = None) -> int:
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="strict")
        sys.stderr.reconfigure(encoding="utf-8", errors="strict")
    except Exception:
        pass
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except UsageError as exc:
        emit(startup_error_response("bad_args", sanitize_text(str(exc), limit=240), {"phase": "args"}))
        return EXIT_BAD_ARGS
    problem = validate_cli_args(args)
    if problem is not None:
        emit(startup_error_response("bad_args", problem, {"phase": "args"}))
        return EXIT_BAD_ARGS
    try:
        session = DetectorSession(args)
    except StartupError as exc:
        emit(startup_error_response(exc.code, exc.message, exc.details))
        return exc.exit_code
    except Exception as exc:
        emit(startup_error_response("worker_internal", sanitize_text(f"{type(exc).__name__}: {exc}", redactions=(str(args.weights),)), {"phase": "startup"}))
        return EXIT_INTERNAL
    if args.self_test:
        try:
            return run_self_test(session, args.runs, args.out)
        except StartupError as exc:
            emit(startup_error_response(exc.code, exc.message, exc.details))
            return exc.exit_code
        except Exception as exc:
            emit(startup_error_response("worker_internal", sanitize_text(f"{type(exc).__name__}: {exc}"), {"phase": "self_test"}))
            return EXIT_INTERNAL
    try:
        emit(session.ready_info())
    except Exception as exc:
        emit(startup_error_response("worker_internal", sanitize_text(f"{type(exc).__name__}: {exc}"), {"phase": "ready"}))
        return EXIT_INTERNAL
    try:
        return serve_requests(session)
    except KeyboardInterrupt:
        return 130
    except BrokenPipeError:
        return EXIT_OK
    except Exception as exc:
        try:
            emit(startup_error_response("worker_internal", sanitize_text(f"{type(exc).__name__}: {exc}"), {"phase": "serve"}))
        except Exception:
            pass
        return EXIT_INTERNAL


if __name__ == "__main__":
    raise SystemExit(main())
