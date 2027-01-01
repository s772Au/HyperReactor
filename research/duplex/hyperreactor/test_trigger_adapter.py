"""Unit tests for the effect-free Trigger model advice envelope."""
import unittest
import math

if __package__:
    from .trigger_adapter_contract import SCHEMA, advise, run_contract_tests
    from .trigger_model_adapter import fusion_advice
else:
    from trigger_adapter_contract import SCHEMA, advise, run_contract_tests
    from trigger_model_adapter import fusion_advice


class TriggerAdapterTests(unittest.TestCase):
    def test_contract_regression(self):
        result = run_contract_tests()
        self.assertEqual(result["schema"], SCHEMA)
        self.assertTrue(result["all_effect_free"])
        self.assertEqual(
            [case["status"] for case in result["cases"]],
            ["suggestion", "defer", "abstain", "abstain", "abstain", "abstain"],
        )

    def test_fusion_requires_agreement_and_final_revision(self):
        common = dict(
            model_revision="fusion@fixture",
            input_revision="r1",
            current_revision="r1",
            utterance_id=7,
            observed_at_us=990_000,
            now_us=1_000_000,
            final=True,
        )
        agreement = fusion_advice(
            audio_intent="query", audio_confidence=0.94,
            text_intent="query", text_confidence=0.91,
            **common,
        )
        conflict = fusion_advice(
            audio_intent="stop", audio_confidence=0.98,
            text_intent="query", text_confidence=0.97,
            **common,
        )
        stale = fusion_advice(
            audio_intent="query", audio_confidence=0.94,
            text_intent="query", text_confidence=0.91,
            input_revision="r0", **{k: v for k, v in common.items() if k != "input_revision"},
        )
        self.assertEqual(agreement["status"], "suggestion")
        self.assertEqual(conflict["status"], "abstain")
        self.assertEqual(stale["status"], "abstain")
        self.assertTrue(all(not case["execution_authorized"] for case in (agreement, conflict, stale)))

    def test_confidence_is_validated_before_finality_and_freshness_branches(self):
        common = dict(
            source="text",
            intent="query",
            model_revision="model@fixture",
            input_revision="r1",
            current_revision="r0",
            utterance_id=8,
            observed_at_us=0,
            now_us=1_000_000,
            final=False,
        )
        for confidence in (-0.01, 1.01, math.nan, math.inf, -math.inf):
            with self.subTest(confidence=confidence):
                with self.assertRaises(ValueError):
                    advise(confidence=confidence, **common)


    def test_confidence_is_validated_before_finality_and_freshness_branches(self):
        common = dict(
            source="text",
            intent="query",
            model_revision="model@fixture",
            input_revision="r1",
            current_revision="r0",
            utterance_id=8,
            observed_at_us=0,
            now_us=1_000_000,
            final=False,
        )
        for confidence in (-0.01, 1.01, math.nan, math.inf, -math.inf):
            with self.subTest(confidence=confidence):
                with self.assertRaises(ValueError):
                    advise(confidence=confidence, **common)


if __name__ == "__main__":
    unittest.main()
