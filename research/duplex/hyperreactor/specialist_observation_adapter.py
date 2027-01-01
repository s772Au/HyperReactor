"""Effect-free Trigger envelope for local OCR, detector and motion observations.

The envelope carries specialist provenance and freshness through a Program
Trigger boundary. It never maps a visual observation to permission or device
coordinates, and it never performs an effect. A Host remains responsible for
rights, cancellation, receipts and any downstream policy decision.
"""
from __future__ import annotations

from dataclasses import asdict, dataclass

SCHEMA = "hyperreactor.trigger.specialist-observation/1"
SOURCES = {"ocr", "detector", "motion"}


@dataclass(frozen=True)
class ObservationAdvice:
    schema: str
    status: str
    source: str
    kind: str
    confidence: float
    model_revision: str
    input_revision: str
    observation_id: int
    observed_at_us: int
    payload_sha256: str
    execution_authorized: bool
    reason: str


def observe(
    *,
    source: str,
    kind: str,
    confidence: float,
    model_revision: str,
    input_revision: str,
    current_revision: str,
    observation_id: int,
    observed_at_us: int,
    now_us: int,
    complete: bool,
    payload_sha256: str,
    revoked: bool = False,
    cancelled: bool = False,
    max_age_us: int = 100_000,
    threshold: float = 0.70,
) -> dict:
    if source not in SOURCES or not isinstance(kind, str) or not kind:
        raise ValueError("unsupported specialist source or kind")
    if not isinstance(model_revision, str) or not model_revision:
        raise ValueError("model_revision is required")
    if not isinstance(input_revision, str) or not input_revision:
        raise ValueError("input_revision is required")
    if not isinstance(payload_sha256, str) or len(payload_sha256) != 64:
        raise ValueError("payload_sha256 must be a SHA-256 hex digest")
    if type(observation_id) is not int or observation_id <= 0:
        raise ValueError("invalid observation identity")
    if type(observed_at_us) is not int or observed_at_us < 0:
        raise ValueError("invalid observation timestamp")
    if not 0.0 <= confidence <= 1.0:
        raise ValueError("confidence outside [0,1]")
    if max_age_us < 0 or threshold < 0.0 or threshold > 1.0:
        raise ValueError("invalid freshness or threshold bound")

    age = max(0, now_us - observed_at_us)
    status = "suggestion"
    reason = "candidate"
    if revoked:
        status, reason = "abstain", "observation grant revoked"
    elif cancelled:
        status, reason = "abstain", "observation cancelled"
    elif not complete:
        status, reason = "defer", "specialist result is incomplete"
    elif input_revision != current_revision:
        status, reason = "abstain", "input revision is stale"
    elif age > max_age_us:
        status, reason = "abstain", "observation age exceeded freshness bound"
    elif confidence < threshold:
        status, reason = "abstain", "confidence below advisory threshold"
    return asdict(ObservationAdvice(
        schema=SCHEMA,
        status=status,
        source=source,
        kind=kind,
        confidence=float(confidence),
        model_revision=model_revision,
        input_revision=input_revision,
        observation_id=observation_id,
        observed_at_us=observed_at_us,
        payload_sha256=payload_sha256,
        execution_authorized=False,
        reason=reason,
    ))


def run_observation_contract_tests() -> dict:
    now = 1_000_000
    digest = "a" * 64
    cases = [
        observe(source="detector", kind="target_regions", confidence=.93,
                model_revision="ssdlite@local", input_revision="r1",
                current_revision="r1", observation_id=1,
                observed_at_us=now-10_000, now_us=now, complete=True,
                payload_sha256=digest),
        observe(source="ocr", kind="text_regions", confidence=.91,
                model_revision="easyocr@local", input_revision="r1",
                current_revision="r1", observation_id=2,
                observed_at_us=now-10_000, now_us=now, complete=False,
                payload_sha256=digest),
        observe(source="motion", kind="short_horizon_forecast", confidence=.88,
                model_revision="motion@local", input_revision="r0",
                current_revision="r1", observation_id=3,
                observed_at_us=now-10_000, now_us=now, complete=True,
                payload_sha256=digest),
        observe(source="ocr", kind="text_regions", confidence=.92,
                model_revision="easyocr@local", input_revision="r1",
                current_revision="r1", observation_id=4,
                observed_at_us=now-10_000, now_us=now, complete=True,
                payload_sha256=digest, revoked=True),
        observe(source="detector", kind="target_regions", confidence=.92,
                model_revision="ssdlite@local", input_revision="r1",
                current_revision="r1", observation_id=5,
                observed_at_us=now-10_000, now_us=now, complete=True,
                payload_sha256=digest, cancelled=True),
        observe(source="motion", kind="short_horizon_forecast", confidence=.92,
                model_revision="motion@local", input_revision="r1",
                current_revision="r1", observation_id=6,
                observed_at_us=now-200_000, now_us=now, complete=True,
                payload_sha256=digest),
        observe(source="detector", kind="target_regions", confidence=.40,
                model_revision="ssdlite@local", input_revision="r1",
                current_revision="r1", observation_id=7,
                observed_at_us=now-10_000, now_us=now, complete=True,
                payload_sha256=digest),
    ]
    expected = ["suggestion", "defer", "abstain", "abstain", "abstain", "abstain", "abstain"]
    assert [case["status"] for case in cases] == expected
    assert all(case["schema"] == SCHEMA and not case["execution_authorized"] for case in cases)
    return {"schema": SCHEMA, "cases": cases, "all_effect_free": True}


if __name__ == "__main__":
    import json
    print(json.dumps(run_observation_contract_tests(), ensure_ascii=False, indent=2))

