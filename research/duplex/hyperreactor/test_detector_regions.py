import math
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from detector_regions import MAX_REGIONS, canonicalize_regions, observe_detector_regions


class DetectorRegionAdapterTests(unittest.TestCase):
    def test_canonical_payload_and_digest_are_stable(self):
        result = observe_detector_regions(
            regions=[{"score": .91, "y2": .8, "x2": .7, "y1": .2, "x1": .1, "label": "person"}],
            confidence=.91,
            model_revision="fasterrcnn@local",
            input_revision="frame-7",
            current_revision="frame-7",
            observation_id=7,
            observed_at_us=990_000,
            now_us=1_000_000,
            complete=True,
        )
        self.assertEqual(result["advice"]["status"], "suggestion")
        self.assertFalse(result["advice"]["execution_authorized"])
        self.assertEqual(result["regions"][0]["x1"], .1)
        self.assertEqual(len(result["payload_sha256"]), 64)
        self.assertEqual(result["advice"]["payload_sha256"], result["payload_sha256"])

    def test_empty_detection_is_a_valid_complete_observation(self):
        result = observe_detector_regions(
            regions=[],
            confidence=.85,
            model_revision="detector@local",
            input_revision="frame-8",
            current_revision="frame-8",
            observation_id=8,
            observed_at_us=999_000,
            now_us=1_000_000,
            complete=True,
        )
        self.assertEqual(result["regions"], [])
        self.assertEqual(result["advice"]["status"], "suggestion")

    def test_lifecycle_refusals_still_apply(self):
        result = observe_detector_regions(
            regions=[{"x1": .1, "y1": .1, "x2": .4, "y2": .4, "score": .9}],
            confidence=.9,
            model_revision="detector@local",
            input_revision="old",
            current_revision="new",
            observation_id=9,
            observed_at_us=999_000,
            now_us=1_000_000,
            complete=True,
        )
        self.assertEqual(result["advice"]["status"], "abstain")
        self.assertIn("stale", result["advice"]["reason"])

    def test_invalid_regions_fail_closed(self):
        valid = {"x1": .1, "y1": .1, "x2": .4, "y2": .4, "score": .9}
        for bad in (
            {"x1": .4, "y1": .1, "x2": .1, "y2": .4, "score": .9},
            {"x1": -.1, "y1": .1, "x2": .4, "y2": .4, "score": .9},
            {"x1": .1, "y1": .1, "x2": .4, "y2": .4, "score": math.nan},
            {"x1": .1, "y1": .1, "x2": .4, "y2": .4},
            {"x1": .1, "y1": .1, "x2": .4, "y2": .4, "score": .9, "label": ""},
        ):
            with self.assertRaises(ValueError):
                canonicalize_regions([bad])
        with self.assertRaises(ValueError):
            canonicalize_regions([valid] * (MAX_REGIONS + 1))


if __name__ == "__main__":
    unittest.main()
