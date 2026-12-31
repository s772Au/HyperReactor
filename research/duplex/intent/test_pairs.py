"""Standard library checks for pairs.py. No devices or model downloads."""
import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import pairs


ROW = "stop\tnone\tStop now.\tActually,\tI only quote\tPlease continue."
RECEIPT = {"advice": "defer", "committed": 2, "cancelled": [11], "effects": 0}


def records(*items):
    return "".join(json.dumps(item) + "\n" for item in items).encode()


class PairReplay(unittest.TestCase):
    def test_demo(self):
        data = Path(__file__).with_name("pairs.tsv").read_bytes()
        suite = pairs.cases(data)
        self.assertEqual(len(suite), 4)
        for key in ("first", "second"):
            self.assertEqual({getattr(row, key) for row in suite}, set(pairs.LABELS))

    def test_rows(self):
        unicode_row = ROW.replace("Stop now.", "请暂停。")
        for ending in ("", "\n", "\r\n"):
            case, = pairs.cases((unicode_row + ending).encode())
            self.assertEqual(case.partial, "请暂停。")
            self.assertEqual(case.correction, "请暂停。 Actually, Please continue.")
            self.assertEqual(case.quotation, "请暂停。 I only quote Please continue.")
        for data in (
            b"", b"\xff", b"x" * (pairs.MAX_BYTES + 1),
            (ROW + "\n\n").encode(), (ROW + "\tmore").encode(),
            ROW.replace("none", "stop").encode(), ROW.replace("none", "unknown").encode(),
            ROW.replace("Stop now.", "?!").encode(), ROW.replace("Please continue.", "STOP NOW").encode(),
            ROW.replace("Actually,", "a" * 110).encode(),
            ROW.replace("Actually,", "I ONLY QUOTE!").encode(),
            (ROW + "\n" + ROW.lower()).encode(),
            *(ROW.replace("now", "no" + char + "w").encode() for char in "\r\0\x85\u2028\u2029"),
        ):
            with self.subTest(data=data[:48]), self.assertRaises(ValueError):
                pairs.cases(data)

    def test_last_link_shares_both_requests_until_the_final(self):
        here = Path(__file__).parent
        initial = pairs.cases((here / "pairs.tsv").read_bytes())
        data = (here / "tail.tsv").read_bytes()
        rows = pairs.cases(data, link_last=True)
        self.assertEqual(len(rows), len(initial))
        for old, row, line in zip(initial, rows, data.decode().splitlines()):
            first, second, a, change, keep, b = line.split("\t")
            self.assertEqual((first, second, a), (old.first, old.second, old.partial))
            self.assertTrue(old.correction.endswith(" " + b))
            self.assertEqual(row.partial, f"{a} {b}")
            self.assertEqual(row.correction, f"{a} {b} {change}")
            self.assertEqual(row.quotation, f"{a} {b} {keep}")
        replies = iter(label for row in initial for label in (row.second, row.first))
        counts = pairs.evaluate(rows, lambda *_: next(replies))
        self.assertEqual(counts["both_correct"], len(initial))

    def test_last_link_validates_the_completed_text(self):
        # Only the assembled final transcripts collide after normalization.
        one = "query\tstop\tHow tall\tignore that\tjust quoting\tstop"
        two = "query\tstop\tHow\tIgnore that!\tthat was a quote\ttall stop"
        data = (one + "\n" + two).encode()
        self.assertEqual(len(pairs.cases(data)), 2)
        with self.assertRaisesRegex(ValueError, "row 2"):
            pairs.cases(data, link_last=True)
        extra = "汉" * (128 - len("Stop now. Please continue. "))
        at_limit = ROW.replace("I only quote", extra)
        self.assertEqual(len(pairs.cases(at_limit.encode(), link_last=True)[0].quotation), 128)
        with self.assertRaises(ValueError):
            pairs.cases(at_limit.replace("汉", "汉汉", 1).encode(), link_last=True)

    def test_boundaries(self):
        data = "\n".join(ROW.replace("now", str(i)) for i in range(pairs.MAX_PAIRS))
        self.assertEqual(len(pairs.cases(data.encode())), pairs.MAX_PAIRS)
        with self.assertRaises(ValueError):
            pairs.cases((data + "\n" + ROW).encode())
        at_limit = ROW.replace("I only quote", "汉" * (128 - len("Stop now.  Please continue.")))
        self.assertEqual(len(pairs.cases(at_limit.encode())[0].quotation), 128)
        with self.assertRaises(ValueError):
            pairs.cases(at_limit.replace("汉", "汉汉", 1).encode())

    def test_bad_host_outcomes(self):
        for bad in (
            dict(RECEIPT, committed=1), dict(RECEIPT, cancelled=[12]),
            dict(RECEIPT, effects=1), dict(RECEIPT, effects=False),
            dict(RECEIPT, cancelled=[11.0]), dict(RECEIPT, advice="stop"), {},
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                pairs.advice(records(bad), False)
        for text in (b"", b"{}\n{}\n", b'{"effects": 1, ' + records(RECEIPT)[1:]):
            with self.assertRaises(ValueError):
                pairs.advice(text, False)

    def test_defer_is_not_a_stop_even_when_candidate_is_stop(self):
        score = {"candidate": "stop", "probability": 1.0}
        self.assertEqual(pairs.advice(records(RECEIPT, score), True), "defer")
        self.assertEqual(pairs.advice(records(dict(RECEIPT, advice="stop"), score), True), "stop")
        for output in (
            records(RECEIPT), records(dict(RECEIPT, advice="query"), score),
            records(RECEIPT, dict(score, candidate="pause")),
            records(RECEIPT, dict(score, probability=True)),
            records(RECEIPT, dict(score, probability=float("nan"))),
            records(RECEIPT, dict(score, probability=1.01)),
        ):
            with self.assertRaises(ValueError):
                pairs.advice(output, True)

    @patch("pairs.subprocess.run")
    def test_submission_and_failure(self, run):
        run.return_value.stdout = records(RECEIPT)
        self.assertEqual(pairs.replay("host", None, "暂停", "继续"), "defer")
        args, kw = run.call_args
        self.assertEqual(args[0], ["host", "--revisions"])
        self.assertEqual(kw["input"], "暂停\n继续\n".encode())
        self.assertTrue(kw["check"])
        run.side_effect = subprocess.CalledProcessError(1, "host")
        with self.assertRaises(subprocess.CalledProcessError):
            pairs.replay("host", "weights", "暂停", "继续")
        self.assertEqual(run.call_args.args[0], ["host", "weights", "--revisions"])

    def test_pair_counts(self):
        row, = pairs.cases(ROW.encode())
        replies = iter(["none", "stop", "stop", "stop", "none", "none", "defer", "query"])
        calls = []

        def submit(partial, final):
            calls.append((partial, final))
            return next(replies)

        counts = pairs.evaluate([row] * 4, submit)
        self.assertEqual(calls, [(row.partial, row.correction), (row.partial, row.quotation)] * 4)
        self.assertEqual(counts, {
            "pairs": 4, "both_correct": 1, "both_first": 1, "both_second": 1,
            "correction": {"correct": 2, "wrong": 1, "deferred": 1},
            "quotation": {"correct": 2, "wrong": 2, "deferred": 0},
        })


if __name__ == "__main__":
    unittest.main()
