import unittest

from optical_flow_motion import forecast_from_flow


class OpticalFlowMotionTests(unittest.TestCase):
    def kwargs(self):
        return {
            "flow_samples": [
                {"dx_px": 2.0, "dy_px": -1.0, "confidence": 0.9},
                {"dx_px": 4.0, "dy_px": -1.0, "confidence": 0.6},
            ],
            "center_px": (10.0, 20.0),
            "model_revision": "farneback@local",
            "input_revision": "r1",
            "current_revision": "r1",
            "observation_id": 1,
            "observed_at_us": 990_000,
            "now_us": 1_000_000,
        }

    def test_forecast_is_advisory(self):
        result = forecast_from_flow(**self.kwargs())
        self.assertEqual(result["advice"]["status"], "suggestion")
        self.assertFalse(result["advice"]["execution_authorized"])
        self.assertAlmostEqual(result["forecast"][0]["x_px"], 12.8)
        self.assertAlmostEqual(result["forecast"][3]["y_px"], 16.0)

    def test_partial_flow_defers(self):
        values = self.kwargs()
        values.update(complete=False, observation_id=2)
        result = forecast_from_flow(**values)
        self.assertEqual(result["advice"]["status"], "defer")

    def test_stale_and_cancelled_abstain(self):
        stale_values = self.kwargs()
        stale_values.update(input_revision="r0", observation_id=2)
        cancelled_values = self.kwargs()
        cancelled_values.update(cancelled=True, observation_id=3)
        stale = forecast_from_flow(**stale_values)
        cancelled = forecast_from_flow(**cancelled_values)
        self.assertEqual(stale["advice"]["status"], "abstain")
        self.assertEqual(cancelled["advice"]["status"], "abstain")


if __name__ == "__main__":
    unittest.main()
