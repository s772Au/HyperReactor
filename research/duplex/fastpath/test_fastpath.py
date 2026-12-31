"""Contract tests for the deterministic Ring2 fast-path fixture."""
import unittest

import run


class FastPathContracts(unittest.TestCase):
    def test_public_fixture_is_strictly_validated_and_hashed(self):
        fixtures, sha256 = run.load_gate_fixtures(run.FIXTURE_PATH)
        self.assertEqual(len(fixtures), 3)
        self.assertEqual(len(sha256), 64)
        self.assertEqual(sha256, run.GATE_FIXTURE_SHA256)
        self.assertEqual(run.simulate_gate(fixtures)["receipt_order_correct"], True)

    def test_fixture_validator_rejects_duplicate_keys_and_non_monotonic_events(self):
        with self.assertRaises(ValueError):
            run._unique_pairs([("schema", run.FIXTURE_SCHEMA), ("schema", "other")])
        bad = {
            "schema": run.FIXTURE_SCHEMA,
            "fixtures": [{
                "id": "bad",
                "active_task": "task",
                "events": [
                    {"utterance_id": 1, "seq": 2, "text": "a", "final": False, "audio": "speech", "at_ms": 4},
                    {"utterance_id": 1, "seq": 1, "text": "b", "final": True, "audio": "speech", "at_ms": 3},
                ],
                "expected_receipts": ["queued", "finalized"],
                "expected_interruption": False,
                "expected_correction": False,
            }],
        }
        with self.assertRaises(ValueError):
            run.validate_gate_fixtures(bad)
        bad["fixtures"][0]["events"][0]["audio"] = []
        bad["fixtures"][0]["events"][1]["seq"] = 2
        bad["fixtures"][0]["events"][1]["at_ms"] = 4
        with self.assertRaises(ValueError):
            run.validate_gate_fixtures(bad)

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
        fixture = {
            "intent": "demo.tsv",
            "gate": run.GATE_FIXTURES,
            "gate_path": "host-a/fixture.json",
            "gate_sha256": run.GATE_FIXTURE_SHA256,
            "seed": 17,
        }
        a = {
            "schema": run.SCHEMA,
            "fixture": fixture,
            "audio": {"silence": run.audio_features("silence")},
            "gate": run.simulate_gate(),
            "replay": [],
            "rule": {"metrics": {"accuracy": 1}},
            "environment": {"host": "a"},
            "timing": {"p95_ns": 1},
        }
        b = dict(
            a,
            fixture=dict(fixture, gate_path="host-b/fixture.json"),
            environment={"host": "different"},
            timing={"p95_ns": 999},
        )
        self.assertEqual(run.deterministic_payload(a), run.deterministic_payload(b))
        self.assertEqual(
            run.digest(run.deterministic_payload(a)),
            run.digest(run.deterministic_payload(b)),
        )


if __name__ == "__main__":
    unittest.main()
