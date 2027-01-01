"""Effect-free optical-flow motion adapter for HyperReactor Trigger.

The frame backend may use OpenCV Farneback, DIS, or another implementation.
This module accepts already-extracted per-region displacement samples and keeps
the resulting four-step forecast inside the specialist observation envelope.
It never emits device coordinates or invokes an effect.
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

MAX_FLOW_SAMPLES = 64
MAX_HORIZON = 16


def _finite(value: Any, field: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"{field} must be a number")
    number = float(value)
    if not math.isfinite(number):
        raise ValueError(f"{field} must be finite")
    return number


def _samples(flow_samples: Iterable[Mapping[str, Any]]) -> list[dict[str, float]]:
    if isinstance(flow_samples, (str, bytes, bytearray)):
        raise ValueError("flow_samples must be an iterable of mappings")
    result: list[dict[str, float]] = []
    for index, item in enumerate(flow_samples):
        if index >= MAX_FLOW_SAMPLES:
            raise ValueError(f"flow_samples exceeds {MAX_FLOW_SAMPLES} entries")
        if not isinstance(item, Mapping):
            raise ValueError("each flow sample must be a mapping")
        missing = [field for field in ("dx_px", "dy_px", "confidence") if field not in item]
        if missing:
            raise ValueError(f"flow sample is missing: {','.join(missing)}")
        dx = _finite(item["dx_px"], "dx_px")
        dy = _finite(item["dy_px"], "dy_px")
        confidence = _finite(item["confidence"], "confidence")
        if not 0.0 <= confidence <= 1.0:
            raise ValueError("flow confidence outside [0,1]")
        result.append({"dx_px": dx, "dy_px": dy, "confidence": confidence})
    if not result:
        raise ValueError("at least one flow sample is required")
    return result


def forecast_from_flow(
    *,
    flow_samples: Iterable[Mapping[str, Any]],
    center_px: tuple[float, float],
    horizon: int = 4,
    source: str = "motion",
    kind: str = "optical_flow_forecast",
    model_revision: str,
    input_revision: str,
    current_revision: str,
    observation_id: int,
    observed_at_us: int,
    now_us: int,
    complete: bool = True,
    revoked: bool = False,
    cancelled: bool = False,
    max_age_us: int = 100_000,
    threshold: float = 0.70,
) -> dict[str, Any]:
    """Aggregate flow and return a forecast plus advisory Trigger advice."""
    if type(horizon) is not int or horizon <= 0 or horizon > MAX_HORIZON:
        raise ValueError("invalid forecast horizon")
    cx, cy = _finite(center_px[0], "center_px.x"), _finite(center_px[1], "center_px.y")
    samples = _samples(flow_samples)
    total_weight = sum(max(item["confidence"], 1e-6) for item in samples)
    dx = sum(item["dx_px"] * max(item["confidence"], 1e-6) for item in samples) / total_weight
    dy = sum(item["dy_px"] * max(item["confidence"], 1e-6) for item in samples) / total_weight
    confidence = sum(item["confidence"] for item in samples) / len(samples)
    forecast = [{"x_px": cx + step * dx, "y_px": cy + step * dy} for step in range(1, horizon + 1)]
    payload = {
        "center_px": {"x": cx, "y": cy},
        "velocity_px": {"dx": dx, "dy": dy},
        "forecast": forecast,
        "flow_confidence": confidence,
    }
    encoded = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    digest = hashlib.sha256(encoded).hexdigest()
    advice = observe(
        source=source,
        kind=kind,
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
    return {"forecast": forecast, "velocity_px": {"dx": dx, "dy": dy}, "flow_confidence": confidence, "payload_sha256": digest, "advice": advice}


if __name__ == "__main__":
    import json
    print(json.dumps(forecast_from_flow(
        flow_samples=[{"dx_px": 2.0, "dy_px": -1.0, "confidence": 0.9}],
        center_px=(10.0, 20.0),
        model_revision="farneback@local",
        input_revision="r1",
        current_revision="r1",
        observation_id=1,
        observed_at_us=990_000,
        now_us=1_000_000,
    ), ensure_ascii=False, indent=2))
