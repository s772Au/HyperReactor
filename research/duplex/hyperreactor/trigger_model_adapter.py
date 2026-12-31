"""Effect-free fusion-to-Trigger adapter for the local model artifacts."""
from __future__ import annotations

import json
from pathlib import Path
from typing import Any

try:
    from .trigger_adapter_contract import SCHEMA, advise
except ImportError:
    from trigger_adapter_contract import SCHEMA, advise



def checkpoint_revision(result_path: str | Path, source: str) -> str:
    result = json.loads(Path(result_path).read_text(encoding="utf-8"))
    digest = str(result.get("checkpoint_sha256", ""))
    if not digest:
        raise ValueError(f"missing checkpoint_sha256 in {result_path}")
    return f"{source}@{digest[:16]}"


def fusion_revision(*result_paths: str | Path) -> str:
    revisions = [checkpoint_revision(path, "fusion") for path in result_paths]
    return "+".join(revisions)


def fusion_advice(
    *,
    audio_intent: str,
    audio_confidence: float,
    text_intent: str,
    text_confidence: float,
    model_revision: str,
    input_revision: str,
    current_revision: str,
    utterance_id: int,
    observed_at_us: int,
    now_us: int,
    final: bool,
) -> dict[str, Any]:
    conflict = audio_intent != text_intent
    intent = audio_intent if audio_confidence >= text_confidence else text_intent
    confidence = min(audio_confidence, text_confidence) if not conflict else max(audio_confidence, text_confidence)
    return advise(
        source="fusion",
        intent=intent,
        confidence=confidence,
        model_revision=model_revision,
        input_revision=input_revision,
        current_revision=current_revision,
        utterance_id=utterance_id,
        observed_at_us=observed_at_us,
        now_us=now_us,
        final=final,
        conflict=conflict,
    )


def run_adapter_tests(result_dir: str | Path = "artifacts") -> dict[str, Any]:
    root = Path(result_dir)
    fixture_paths = (
        root / "hr-hyperreactor-fixture-fusion-v1-20261231" / "result.json",
        root / "hr-hyperreactor-fixture-fusion-v1-seed62-20261231" / "result.json",
    )
    if not all(path.exists() for path in fixture_paths):
        fixture_paths = (
            root / "hr-minds14-fusion-head-v1-20261231" / "result.json",
            root / "hr-minds14-fusion-head-v1-seed44-20261231" / "result.json",
        )
    revision = fusion_revision(
        *fixture_paths,
    )
    now_us = 1_000_000
    cases = [
        fusion_advice(
            audio_intent="query", audio_confidence=.94,
            text_intent="query", text_confidence=.91,
            model_revision=revision, input_revision="r1", current_revision="r1",
            utterance_id=101, observed_at_us=now_us - 10_000, now_us=now_us, final=True,
        ),
        fusion_advice(
            audio_intent="stop", audio_confidence=.98,
            text_intent="query", text_confidence=.97,
            model_revision=revision, input_revision="r1", current_revision="r1",
            utterance_id=102, observed_at_us=now_us - 10_000, now_us=now_us, final=True,
        ),
        fusion_advice(
            audio_intent="redirect", audio_confidence=.94,
            text_intent="redirect", text_confidence=.90,
            model_revision=revision, input_revision="r1", current_revision="r1",
            utterance_id=103, observed_at_us=now_us - 10_000, now_us=now_us, final=False,
        ),
        fusion_advice(
            audio_intent="stop", audio_confidence=.98,
            text_intent="stop", text_confidence=.96,
            model_revision=revision, input_revision="r0", current_revision="r1",
            utterance_id=104, observed_at_us=now_us - 10_000, now_us=now_us, final=True,
        ),
    ]
    assert [case["status"] for case in cases] == ["suggestion", "abstain", "defer", "abstain"]
    assert all(case["schema"] == SCHEMA and not case["execution_authorized"] for case in cases)
    return {"schema": "hyperreactor.trigger.fusion-adapter-tests/1", "model_revision": revision, "cases": cases, "all_effect_free": True}


if __name__ == "__main__":
    print(json.dumps(run_adapter_tests(), ensure_ascii=False, indent=2))
