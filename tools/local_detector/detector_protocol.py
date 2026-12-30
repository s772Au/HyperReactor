#!/usr/bin/env python3
"""Shared wire contract for the local detector prototype (stdlib only).

This module is import-safe without torch, torchvision, Pillow or a GPU.  The real
worker and the deterministic fake both use these constants and validators so a
request that one rejects cannot be accepted by the other.  Nothing here opens a
file, a socket or a subprocess and nothing here logs frame data.
"""
from __future__ import annotations

import base64
import json
import re
import time
from typing import Any, BinaryIO, Iterator

PROTOCOL = 1
ENGINE = "ssdlite320_mobilenet_v3_large_coco_v1"

# Pinned torchvision SSDLite320 MobileNetV3-Large COCO_V1 checkpoint.  The worker
# never downloads it; these constants are the offline identity check.
MODEL_FILENAME = "ssdlite320_mobilenet_v3_large_coco-a79551df.pth"
MODEL_SHA256 = "a79551df90c79834bcd3bb3845ef9d966b5449a3a9b2833ae8404778ca5d65d2"
MODEL_BYTES = 14_069_355
MODEL_URL = "https://download.pytorch.org/models/ssdlite320_mobilenet_v3_large_coco-a79551df.pth"
MODEL_LICENSE = "BSD-3-Clause"
MODEL_SOURCE = "torchvision (pytorch/vision) SSDLite320_MobileNet_V3_Large_Weights.COCO_V1"

DEFAULT_VRAM_BUDGET_MIB = 512
DEFAULT_MIN_CONFIDENCE = 0.30
DEFAULT_MAX_OBJECTS = 32
MAX_OBJECTS_LIMIT = 256
MAX_DIM = 4096
DEFAULT_MAX_FRAME_BYTES = 24 * 1024 * 1024
MAX_FRAME_BYTES_LIMIT = MAX_DIM * MAX_DIM * 4
MAX_REQUEST_ID_LEN = 64
MAX_U63 = (1 << 63) - 1
# Base64 is 4/3 of the decoded frame; the numeric header and JSON punctuation fit
# comfortably in this fixed allowance.  Lines above it are rejected unparsed.
LINE_OVERHEAD_BYTES = 4096

REQUEST_ID_PATTERN = re.compile(r"[A-Za-z0-9_.:-]{1,64}")

# torchvision COCO label table: 91 slots = 1 background + 80 object classes + 10 "N/A"
# padding slots.  Numeric label ids below are torchvision's original slot ids, not
# a compact 0..79 index.  The runtime metadata is asserted against this table.
COCO_CATEGORIES: tuple[str, ...] = (
    "__background__", "person", "bicycle", "car", "motorcycle", "airplane", "bus",
    "train", "truck", "boat", "traffic light", "fire hydrant", "N/A", "stop sign",
    "parking meter", "bench", "bird", "cat", "dog", "horse", "sheep", "cow",
    "elephant", "bear", "zebra", "giraffe", "N/A", "backpack", "umbrella", "N/A",
    "N/A", "handbag", "tie", "suitcase", "frisbee", "skis", "snowboard", "sports ball",
    "kite", "baseball bat", "baseball glove", "skateboard", "surfboard", "tennis racket",
    "bottle", "N/A", "wine glass", "cup", "fork", "knife", "spoon", "bowl", "banana",
    "apple", "sandwich", "orange", "broccoli", "carrot", "hot dog", "pizza", "donut",
    "cake", "chair", "couch", "potted plant", "bed", "N/A", "dining table", "N/A",
    "N/A", "toilet", "N/A", "tv", "laptop", "mouse", "remote", "keyboard", "cell phone",
    "microwave", "oven", "toaster", "sink", "refrigerator", "N/A", "book", "clock",
    "vase", "scissors", "teddy bear", "hair drier", "toothbrush",
)
PLACEHOLDER_LABELS = frozenset({"__background__", "N/A"})
COCO_CLASS_IDS: tuple[int, ...] = tuple(
    index for index, name in enumerate(COCO_CATEGORIES) if name not in PLACEHOLDER_LABELS
)
COCO_CLASS_BY_ID: dict[int, str] = {index: COCO_CATEGORIES[index] for index in COCO_CLASS_IDS}
CLASS_ID_BY_NAME: dict[str, int] = {name: index for index, name in COCO_CLASS_BY_ID.items()}

assert len(COCO_CATEGORIES) == 91
assert len(COCO_CLASS_IDS) == 80
assert COCO_CATEGORIES[0] == "__background__"
assert sorted(CLASS_ID_BY_NAME) == sorted(
    {name for name in COCO_CATEGORIES if name not in PLACEHOLDER_LABELS}
)

REQUEST_KEYS = frozenset({"type", "request_id", "generation", "expires_at_ms", "image"})
IMAGE_KEYS = frozenset({"format", "width", "height", "data"})


def now_ms() -> int:
    """Wall-clock epoch milliseconds; expiry checks are half-open: now >= expires."""
    return int(time.time() * 1000)


def max_line_bytes(max_frame_bytes: int) -> int:
    """Wire line budget for a worker configured with max_frame_bytes."""
    return 4 * ((max_frame_bytes + 2) // 3) + LINE_OVERHEAD_BYTES


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


class HeaderError(ValueError):
    """Framed request cannot be tied to a valid request id / generation / expiry."""


class ImageError(ValueError):
    """Framed request has a valid header but its image field is unusable."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


def _reject_constant(token: str) -> Any:
    raise ValueError("non-finite JSON constant: " + token)


def _without_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON object key")
        result[key] = value
    return result


def loads_strict_json(text: str) -> Any:
    """json.loads without duplicate keys or the non-standard NaN/Infinity tokens."""
    return json.loads(
        text, parse_constant=_reject_constant, object_pairs_hook=_without_duplicate_keys
    )


def validate_header(req: Any) -> dict[str, Any]:
    """Validate a detect request envelope. Returns echoes or raises HeaderError.

    Caller already checked that req is a dict whose type is "detect".
    """
    if not isinstance(req, dict):
        raise HeaderError("request must be a JSON object")
    if set(req) != REQUEST_KEYS:
        raise HeaderError(
            "request must contain exactly the fields: expires_at_ms, generation, image, request_id, type"
        )
    if req.get("type") != "detect":
        raise HeaderError("request type must be 'detect'")
    request_id = req.get("request_id")
    if not isinstance(request_id, str) or REQUEST_ID_PATTERN.fullmatch(request_id) is None:
        raise HeaderError("request_id must be 1..64 characters from [A-Za-z0-9_.:-]")
    generation = req.get("generation")
    if not _is_int(generation) or not (0 <= generation <= MAX_U63):
        raise HeaderError("generation must be an integer in 0..2^63-1")
    expires_at_ms = req.get("expires_at_ms")
    if not _is_int(expires_at_ms) or not (1 <= expires_at_ms <= MAX_U63):
        raise HeaderError("expires_at_ms must be an integer in 1..2^63-1")
    return {
        "request_id": request_id,
        "generation": generation,
        "expires_at_ms": expires_at_ms,
    }


def validate_image(image: Any, max_frame_bytes: int) -> bytes:
    """Validate the rgba8 image object and return the decoded bytes, or raise ImageError."""
    if not isinstance(image, dict) or set(image) != IMAGE_KEYS:
        raise ImageError(
            "invalid_request", "image must contain exactly the fields: data, format, height, width"
        )
    if image.get("format") != "rgba8":
        raise ImageError("invalid_request", "only raw tightly packed rgba8 frames are accepted")
    width, height = image.get("width"), image.get("height")
    if not _is_int(width) or not _is_int(height) or not (1 <= width <= MAX_DIM) or not (1 <= height <= MAX_DIM):
        raise ImageError("invalid_request", "image width/height must be integers in 1..4096")
    expected = width * height * 4
    if expected > max_frame_bytes:
        raise ImageError(
            "frame_too_large", "decoded rgba8 frame exceeds the configured max_frame_bytes"
        )
    data = image.get("data")
    if not isinstance(data, str):
        raise ImageError("invalid_request", "image.data must be a base64 string")
    encoded_len = 4 * ((expected + 2) // 3)
    if len(data) != encoded_len:
        raise ImageError(
            "invalid_request", "image.data length does not match base64 of width*height*4 bytes"
        )
    try:
        raw = base64.b64decode(data, validate=True)
    except Exception:
        raise ImageError("invalid_request", "image.data is not canonical base64") from None
    if len(raw) != expected:
        raise ImageError("invalid_request", "decoded rgba8 length does not match width*height*4")
    return raw


def refused_response(header: dict[str, Any], code: str, message: str) -> dict[str, Any]:
    """Typed refusal that echoes a validated envelope and never carries objects."""
    return {
        "type": "result",
        "status": "refused",
        "request_id": header["request_id"],
        "generation": header["generation"],
        "expires_at_ms": header["expires_at_ms"],
        "code": code,
        "message": message,
        "cpu_fallback": False,
        "retry_local": False,
    }


def expired_response(header: dict[str, Any], reason: str, observed_at_ms: int) -> dict[str, Any]:
    assert reason in ("expired_before_inference", "expired_after_inference")
    return {
        "type": "result",
        "status": "expired",
        "request_id": header["request_id"],
        "generation": header["generation"],
        "expires_at_ms": header["expires_at_ms"],
        "reason": reason,
        "observed_at_ms": observed_at_ms,
    }


def iter_bounded_lines(stream: BinaryIO, limit: int) -> Iterator[bytes | None]:
    """Yield newline-delimited payloads up to limit bytes; yield None for an oversized line.

    Reads at most limit+2 bytes at a time, so an unterminated attacker line cannot
    force unbounded buffering.  The rest of an oversized line is drained to its
    newline (or EOF) before normal framing resumes.  A final unterminated line within
    the limit is yielded; callers decide whether incomplete JSON is an error.
    """
    while True:
        chunk = stream.readline(limit + 2)
        if not chunk:
            return
        if chunk.endswith(b"\n"):
            payload = chunk[:-1]
            if payload.endswith(b"\r"):
                payload = payload[:-1]
            yield payload if len(payload) <= limit else None
            continue
        if len(chunk) <= limit:
            # EOF (or the short read before newline) with a payload within budget.
            yield chunk
            continue
        # No terminator within the allowance: drain the remainder of this line.
        while True:
            tail = stream.readline(65536)
            if not tail or tail.endswith(b"\n"):
                break
        yield None
