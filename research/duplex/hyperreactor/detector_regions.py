"""Validated full-frame detector payloads for the advisory Trigger adapter.

This module keeps detector output as data. It canonicalizes a bounded list of
normalized boxes, computes the payload digest carried by the envelope, and
delegates freshness, cancellation and confidence decisions to
specialist_observation_adapter.observe. It never maps a region to a device
coordinate or invokes an effect.
"""
from __future__ import annotations

import hashlib
import json
import math
from typing import Any, Iterable, Mapping

try:
    from .specialist_observation_adapter import observe
except ImportError:
    from specialist_observation_adapter import observe

MAX_REGIONS = 256
MAX_LABEL_BYTES = 64
_REQUIRED = ("x1", "y1", "x2", "y2", "score")


def _finite_unit(value: Any, field: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"{field} must be a number")
    number = float(value)
    if not math.isfinite(number) or not 0.0 <= number <= 1.0:
        raise ValueError(f"{field} must be finite and within [0,1]")
    return number


def canonicalize_regions(regions: Iterable[Mapping[str, Any]]) -> list[dict[str, Any]]:
    """Validate and canonicalize normalized detector regions.

    Empty detections are valid for a complete frame. Coordinates are normalized
    to [0,1], boxes must have positive area, scores are bounded, and the list
    is capped to avoid unbounded Trigger payloads.
    """
    if isinstance(regions, (str, bytes, bytearray)) or not isinstance(regions, Iterable):
        raise ValueError("regions must be an iterable of mappings")
    canonical: list[dict[str, Any]] = []
    for index, region in enumerate(regions):
        if index >= MAX_REGIONS:
            raise ValueError(f"regions exceeds {MAX_REGIONS} entries")
        if not isinstance(region, Mapping):
            raise ValueError("each region must be a mapping")
        missing = [field for field in _REQUIRED if field not in region]
        if missing:
            raise ValueError(f"region is missing required fields: {','.join(missing)}")
        x1 = _finite_unit(region["x1"], "x1")
        y1 = _finite_unit(region["y1"], "y1")
        x2 = _finite_unit(region["x2"], "x2")
        y2 = _finite_unit(region["y2"], "y2")
        score = _finite_unit(region["score"], "score")
        if x2 <= x1 or y2 <= y1:
            raise ValueError("region box must have positive area")
        item: dict[str, Any] = {
            "x1": x1,
            "y1": y1,
            "x2": x2,
            "y2": y2,
            "score": score,
        }
        if "label" in region:
            label = region["label"]
            if not isinstance(label, str) or not label or len(label.encode("utf-8")) > MAX_LABEL_BYTES:
                raise ValueError(f"label must be a non-empty UTF-8 string <= {MAX_LABEL_BYTES} bytes")
            item["label"] = label
        canonical.append(item)
    return canonical


def payload_sha256(regions: Iterable[Mapping[str, Any]]) -> tuple[list[dict[str, Any]], str]:
    canonical = canonicalize_regions(regions)
    encoded = json.dumps(canonical, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return canonical, hashlib.sha256(encoded).hexdigest()


def observe_detector_regions(
    *,
    regions: Iterable[Mapping[str, Any]],
    confidence: float,
    model_revision: str,
    input_revision: str,
    current_revision: str,
    observation_id: int,
    observed_at_us: int,
    now_us: int,
    complete: bool,
    revoked: bool = False,
    cancelled: bool = False,
    max_age_us: int = 100_000,
    threshold: float = 0.70,
) -> dict[str, Any]:
    """Return a validated detector payload and an effect-free advice envelope."""
    canonical, digest = payload_sha256(regions)
    advice = observe(
        source="detector",
        kind="target_regions",
        confidence=confidence,
        model_revision=model_revision,
        input_revision=input_revision,
        current_revision=current_revision,
        observation_id=observation_id,
        observed_at_us=observed_at_us,
        now_us=now_us,
        complete=complete,
        payload_sha256=digest,
        revoked=revoked,
        cancelled=cancelled,
        max_age_us=max_age_us,
        threshold=threshold,
    )
    return {"regions": canonical, "payload_sha256": digest, "advice": advice}
