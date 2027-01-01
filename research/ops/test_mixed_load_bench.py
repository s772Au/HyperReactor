import argparse
import json
import unittest
from pathlib import Path

import mixed_load_bench as bench


class MixedLoadBenchTests(unittest.TestCase):
    def args(self, **overrides):
        values = {
            "plan": Path(__file__).with_name("resource-plan.example.json"),
            "devices": "gpuhub-a,gpuhub-b,dragonrange",
            "model_pools": "deepseek-go-1,deepseek-go-2,deepseek-pro",
            "branches": 12,
            "workers": 2,
            "lease_us": 60_000_000,
            "timeout_s": 1.0,
            "real_provider": False,
            "provider_url": None,
            "key_env": "MISSING_TEST_KEY",
            "model": "deepseek-chat",
        }
        values.update(overrides)
        return argparse.Namespace(**values)

    def test_synthetic_mixed_load_is_redacted_and_balanced(self):
        result = bench.run(self.args())
        self.assertEqual(result["mode"], "synthetic")
        self.assertEqual(result["admitted"], 12)
        self.assertEqual(result["completed"], 12)
        self.assertEqual(result["latency_ms"]["samples"], 0)
        self.assertNotIn("response", json.dumps(result))
        self.assertNotIn("key", json.dumps(result))

    def test_live_mode_requires_endpoint_and_key(self):
        with self.assertRaises(bench.scheduler.PlanError):
            bench.run(self.args(real_provider=True, provider_url="https://example.invalid"))


if __name__ == "__main__":
    unittest.main()

