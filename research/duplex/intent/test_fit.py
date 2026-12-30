"""CPU-only contract tests. No training packages or model download needed."""
from collections import Counter
from pathlib import Path
import unittest

import fit


class Contracts(unittest.TestCase):
    def test_shared_feature_vectors(self):
        self.assertEqual(fit.features("Stop!"), [
            13, 13198, 3247, 6290, 14051, 10303, 12921, 10512, 2657, 13214,
            13791, 5320, 13212, 15148, 3752, 11746, 8630, 11842, 15910,
        ])
        self.assertEqual(fit.features("别停"), [
            13, 15857, 16012, 10303, 4937, 4869, 5520, 2908, 1974, 15729,
        ])
        self.assertEqual(fit.normalize(" Don’t... STOP! 继续，a1 "), "dont stop继续a1")
        self.assertTrue(fit.features("听" * 128))
        self.assertEqual(fit.features("听" * 129), [])
        self.assertEqual(fit.features("?!"), [])

    def test_demo(self):
        raw = Path(__file__).with_name("demo.tsv").read_text(encoding="utf-8")
        data = fit.rows(raw)
        self.assertEqual(Counter(y for y, _ in data), {0: 12, 1: 12, 2: 12, 3: 12})
        self.assertTrue(all(fit.features(text) for _, text in data))

    def test_bad_input_is_never_silently_relabelled_or_clipped(self):
        good = "stop\tpause\nredirect\tchange topic\nquery\twhat\nnone\tyes\n"
        for bad in ("stop\t", "none\tPause!", "other\tfoo", "query\t?!",
                    "stop\tline\ttwo", "none\tstart\0end", "query\t" + "a" * 129):
            with self.subTest(row=bad):
                with self.assertRaises(ValueError):
                    fit.rows(good + bad)
        with self.assertRaises(ValueError):
            fit.rows("stop\twait\n")


if __name__ == "__main__":
    unittest.main()
