"""Contract tests for the deterministic Ring2 fast-path fixture."""
import unittest

import run


class FastPathContracts(unittest.TestCase):
    def test_rule_priority_and_false_stop_control(self):
        self.assertEqual(run.rule_label("Actually, use the short version instead."), "redirect")
        self.assertEqual(run.rule_label("The sign says stop."), "none")
        self.assertEqual(run.rule_label("请先暂停讲解。"), "stop")
        self.assertEqual(run.rule_label("Why is the lake deep?"), "query")

    def test_gate_receipts_and_control_semantics(self):
        report = run.simulate_gate()
        self.assertTrue(report["receipt_order_correct"])
        self.assertTrue(report["interruption_correct"])
        self.assertTrue(report["correction_correct"])
        self.assertEqual(
            [item["receipts"] for item in report["fixtures"]],
            [["queued", "finalized", "rejected"], ["queued", "finalized"], ["finalized"]],
        )

    def test_audio_fixture_is_bounded_and_distinguishes_silence(self):
        silence = run.audio_features("silence")
        speech = run.audio_features("speech")
        self.assertEqual(silence["samples"], 320)
        self.assertEqual(silence["rms"], 0)
        self.assertGreater(speech["rms"], 0)
        self.assertGreater(speech["zero_crossings"], 0)

    def test_split_is_fixed_and_disjoint(self):
        train, test = run.split_rows(run.load_rows())
        self.assertEqual(len(train), 36)
        self.assertEqual(len(test), 12)
        self.assertTrue(set(train).isdisjoint(test))

    def test_replay_digest_ignores_host_timing_fields(self):
        a = {
            "schema": run.SCHEMA,
            "fixture": run.GATE_FIXTURES,
            "audio": {"silence": run.audio_features("silence")},
            "gate": run.simulate_gate(),
            "replay": [],
            "rule": {"metrics": {"accuracy": 1}},
            "environment": {"host": "a"},
            "timing": {"p95_ns": 1},
        }
        b = dict(a, environment={"host": "different"}, timing={"p95_ns": 999})
        self.assertEqual(run.deterministic_payload(a), run.deterministic_payload(b))
        self.assertEqual(
            run.digest(run.deterministic_payload(a)),
            run.digest(run.deterministic_payload(b)),
        )


if __name__ == "__main__":
    unittest.main()
