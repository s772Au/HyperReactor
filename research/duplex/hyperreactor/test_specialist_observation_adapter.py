import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from .specialist_observation_adapter import SCHEMA, observe, run_observation_contract_tests
else:
    from specialist_observation_adapter import SCHEMA, observe, run_observation_contract_tests


class SpecialistObservationAdapterTests(unittest.TestCase):
    def test_contract_cases_are_effect_free(self):
        report = run_observation_contract_tests()
        self.assertEqual(report["schema"], SCHEMA)
        self.assertTrue(report["all_effect_free"])
        self.assertEqual(
            [case["status"] for case in report["cases"]],
            ["suggestion", "defer", "abstain", "abstain", "abstain", "abstain", "abstain"],
        )

    def test_invalid_digest_and_source_are_rejected(self):
        common = dict(
            kind="target_regions", confidence=.9, model_revision="detector@local",
            input_revision="r1", current_revision="r1", observation_id=1,
            observed_at_us=990_000, now_us=1_000_000, complete=True,
        )
        with self.assertRaises(ValueError):
            observe(source="vision", payload_sha256="a" * 64, **common)
        with self.assertRaises(ValueError):
            observe(source="detector", payload_sha256="short", **common)

    def test_current_observation_is_only_a_suggestion(self):
        result = observe(
            source="ocr", kind="text_regions", confidence=.92,
            model_revision="easyocr@local", input_revision="r4",
            current_revision="r4", observation_id=4, observed_at_us=999_000,
            now_us=1_000_000, complete=True, payload_sha256="b" * 64,
        )
        self.assertEqual(result["status"], "suggestion")
        self.assertFalse(result["execution_authorized"])


if __name__ == "__main__":
    unittest.main()

