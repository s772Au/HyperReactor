import io
import json
from pathlib import Path
import subprocess
import sys
import unittest

import replay


HERE = Path(__file__).resolve().parent
SAMPLE = (HERE / "example.json").read_bytes()


def frame(end, speech=0, advice=0, final=False):
    return dict(end_sample=end, speech_us=speech, advice_ns=advice, text="ok", final=final)


def run(*frames, setup=0):
    data = json.dumps([dict(setup_us=setup, frames=frames)]).encode()
    return replay.render(io.BytesIO(data), False)[0]


def cli(data, *args):
    return subprocess.run(
        [sys.executable, "-I", "-B", str(HERE / "replay.py"), *args],
        input=data, capture_output=True, timeout=5,
    )


class ReplayTests(unittest.TestCase):
    def test_latest_speech_keeps_in_flight_work_and_recomputes_start_times(self):
        # Recognition finishes at 3 ms. The new capture wins the tie with
        # the queued one, leaving time to score the actual last partial.
        frames = [
            frame(16, 2000), frame(32, 9000),
            dict(frame(48, 1000, 100000), text="change"),
            dict(frame(80, 500, 50000, True), text="change pace"),
        ]
        packet = json.dumps([dict(setup_us=0, frames=frames)]).encode()
        self.assertEqual(run(*frames)["final_lag_ns"], 8550000)
        result = cli(packet, "--latest-speech")
        self.assertEqual(result.returncode, 0, result.stderr)
        report, = json.loads(result.stdout)
        self.assertEqual(report["final_lag_ns"], 550000)
        self.assertEqual([r["status"] for r in report["frames"]],
                         ["skipped", "coalesced", "delivered", "delivered"])
        self.assertEqual([r["heard_ns"] for r in report["frames"]], [3000000, None, 4000000, 5500000])
        self.assertEqual([r["ready_ns"] for r in report["frames"]], [None, None, 4100000, 5550000])
        self.assertNotIn(b"change", result.stdout)
        self.assertEqual(cli(packet, "--revision-pair", "1").returncode, 2)
        self.assertEqual(cli(packet, "--latest-speech", "--revision-pair", "1").stdout,
                         b"change\nchange pace\n")

    def test_latest_speech_setup_and_same_offset_close_keep_the_final(self):
        frames = [frame(16, 1000), frame(32, 2000), frame(32, 300, 0, True)]
        data = json.dumps([dict(setup_us=2000, frames=frames)]).encode()
        report, = json.loads(cli(data, "--latest-speech").stdout)
        self.assertEqual([r["status"] for r in report["frames"]],
                         ["coalesced", "coalesced", "delivered"])
        self.assertEqual(report["final_lag_ns"], 300000)
        self.assertEqual(json.loads(cli(data, "--latest-speech", "--finals").stdout), ["ok"])
        result = cli(data, "--latest-speech", "--revision-pair", "1")
        self.assertEqual((result.returncode, result.stdout), (2, b""))

    def test_latest_speech_does_not_release_a_busy_advice_worker(self):
        frames = [frame(16, 0, 5500000), frame(32, 2500), frame(48, 1000),
                  frame(64, 1000, 100000, True)]
        data = json.dumps([dict(setup_us=0, frames=frames)]).encode()
        report, = json.loads(cli(data, "--latest-speech").stdout)
        self.assertEqual([r["status"] for r in report["frames"]],
                         ["stale", "skipped", "coalesced", "delivered"])
        self.assertEqual(report["frames"][-1]["heard_ns"], 5500000)
        self.assertEqual(report["final_lag_ns"], 2600000)

    def test_latest_speech_validates_even_an_unstarted_frame(self):
        for key in ("speech_us", "advice_ns"):
            packet = json.loads(SAMPLE)
            frames = [frame(16), frame(16, final=True)]
            frames[0][key] = -1
            packet.append(dict(setup_us=0, frames=frames))
            for flags in ([], ["--finals"], ["--revision-pair", "2"]):
                result = cli(json.dumps(packet).encode(), "--latest-speech", *flags)
                self.assertEqual((result.returncode, result.stdout), (2, b""))
                self.assertEqual(result.stderr.strip(), b"invalid replay input")

    def test_fixture_and_ordered_pipe(self):
        report = cli(SAMPLE)
        self.assertEqual(report.returncode, 0, report.stderr)
        first, second = json.loads(report.stdout)
        for turn in (first, second):
            self.assertEqual(set(turn), {"frames", "final_lag_ns"})
            for item in turn["frames"]:
                self.assertEqual(set(item), {"capture_ns", "heard_ns", "ready_ns", "status"})
        self.assertEqual([r["status"] for r in first["frames"]], ["stale", "skipped", "delivered"])
        self.assertEqual([r["heard_ns"] for r in first["frames"]], [420000000, 745000000, 865000000])
        self.assertEqual(first["final_lag_ns"], 215000000)
        self.assertEqual(second["final_lag_ns"], 95000000)
        self.assertEqual(second, replay.render(io.BytesIO(json.dumps(json.loads(SAMPLE)[1:]).encode()), False)[0])
        result = cli(SAMPLE, "--finals")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), ["Read the last line.", "刚才几点？"])

    def test_only_a_delivered_partial_can_be_paired_with_its_final(self):
        result = cli(SAMPLE, "--revision-pair", "2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "刚才\n刚才几点？\n".encode())
        for args in (
            ["--revision-pair", "1"],  # stale and skipped
            ["--revision-pair", "0"],
            ["--revision-pair", "3"],
            ["--revision-pair", "2", "--finals"],
            ["--revision-pair", "1", "--revision-pair", "2"],
        ):
            rejected = cli(SAMPLE, *args)
            self.assertEqual(rejected.returncode, 2)
            self.assertEqual(rejected.stdout, b"")

    def test_adjacent_revisions_preserve_corrections_and_whitespace(self):
        packet = [dict(setup_us=0, frames=[
            dict(frame(16), text="Stop"),
            dict(frame(32), text="  Don't stop"),
            dict(frame(64, final=True), text="Don't stop. Continue. "),
        ])]
        result = cli(json.dumps(packet).encode(), "--revision-pair", "1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, b"  Don't stop\nDon't stop. Continue. \n")

    def test_a_missing_or_late_predecessor_cannot_resurrect_an_older_delivery(self):
        old = frame(16)
        final = frame(48, final=True)
        for frames in (
            [final], [old, frame(32, 1000), final],
            [old, frame(32, 0, 1000000), final], [old, frame(48), final],
        ):
            with self.subTest(frames=frames), self.assertRaises(ValueError):
                data = json.dumps([dict(setup_us=0, frames=frames)]).encode()
                replay.render(io.BytesIO(data), False, 1)

    def test_no_old_text_after_empty_or_unrepresentable_revision(self):
        last = frame(48, final=True)
        for text in ("", "  ", "改\n口", "A\0B", "A\rB", "A\u0085B", "A\u2028B", "A\u2029B", "a" * 129):
            with self.subTest(text=text), self.assertRaises(ValueError):
                turns = [dict(setup_us=0, frames=[frame(16), dict(frame(32), text=text), last])]
                replay.render(io.BytesIO(json.dumps(turns).encode()), False, 1)
        line = "𠮷" * 128
        turns = [dict(setup_us=0, frames=[dict(frame(16), text=line), last])]
        self.assertEqual(replay.render(io.BytesIO(json.dumps(turns).encode()), False, 1), [line, "ok"])
        last["text"] = "two\nlines"
        data = json.dumps(turns).encode()
        self.assertEqual(replay.render(io.BytesIO(data), True), ["two\nlines"])
        with self.assertRaises(ValueError):
            replay.render(io.BytesIO(data), False, 1)

    def test_a_bad_later_turn_aborts_the_selected_pair(self):
        packet = json.loads(SAMPLE)[::-1]
        packet[1]["frames"][-1]["final"] = False
        result = cli(json.dumps(packet).encode(), "--revision-pair", "1")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, b"")
        self.assertNotIn("刚才".encode(), result.stderr)

    def test_export_flag_needs_the_full_spelling(self):
        result = cli(SAMPLE, "--fin")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, b"")

    def test_half_microsecond_boundary_including_exact_tie(self):
        for duration in (61499, 61500, 61501):
            a, b = run(frame(5120, 1, duration), frame(5121, 3, 5, True))["frames"]
            self.assertEqual(b["capture_ns"], 320062500)
            self.assertEqual(a["status"], "delivered" if duration == 61499 else "stale")
            self.assertEqual(b["ready_ns"], 320065505)

    def test_stale_in_flight_blocks_advice_but_not_speech(self):
        result = run(frame(16, 0, 4000000), frame(32), frame(48, final=True), setup=1000)
        a, b, c = result["frames"]
        self.assertEqual(a["ready_ns"], 5000000)
        self.assertIsNone(b["ready_ns"])
        self.assertEqual(c["heard_ns"], 3000000)
        self.assertEqual(c["ready_ns"], 5000000)

    def test_setup_can_delay_decode_and_final_can_close_same_offset(self):
        a, b = run(frame(16, 100), frame(16, 150, final=True), setup=1200)["frames"]
        self.assertEqual(a["status"], "skipped")
        self.assertEqual(b["ready_ns"], 1450000)

    def test_bad_batch_emits_no_prefix_or_input_text(self):
        packet = json.loads(SAMPLE)
        packet[1]["frames"][-1]["final"] = False
        for extra in ([], ["--finals"]):
            result = cli(json.dumps(packet).encode(), *extra)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(result.stdout, b"")
            self.assertNotIn(b"read", result.stderr.lower())

    def test_reject_ambiguous_timing_or_close(self):
        end = frame(16, final=True)
        for frames in (
            [], [frame(16)], [end, end], [frame(16), frame(16), end],
            [frame(17), end], [frame(0), end], [frame(480001, final=True)],
            [dict(end, speech_us=True)], [dict(end, advice_ns=-1)], [dict(end, advice_ns=1.0)],
            [dict(end, final=1)], [dict(end, text=" ")], [dict(end, other=True)],
            [dict(end, text="\ud800")],
        ):
            with self.subTest(frames=frames), self.assertRaises(ValueError):
                run(*frames)

    def test_frame_bounds_and_empty_partial(self):
        parts = [dict(frame(i), text="") for i in range(1, 256)]
        last = frame(480000, 120000000, 120000000000, True)
        self.assertEqual(len(run(*parts, last)["frames"]), 256)
        with self.assertRaises(ValueError):
            run(*parts, frame(256), last)
        with self.assertRaises(ValueError):
            run(dict(last, speech_us=120000001))
        with self.assertRaises(ValueError):
            run(dict(last, advice_ns=120000000001))

    def test_whole_packet_bounds_and_strict_json(self):
        turn = json.loads(SAMPLE)[0]
        for blob in (
            b"[]", b"\xff", b"[" * 4000, SAMPLE + b"[]", json.dumps([turn] * 9).encode(),
            SAMPLE.replace(b'"setup_us": 0', b'"setup_us": 1, "setup_us": 0'),
            SAMPLE.replace(b'"setup_us": 0', b'"setup_us": NaN'),
            SAMPLE + b" " * (replay.LIMIT - len(SAMPLE) + 1),
        ):
            with self.assertRaises(ValueError):
                replay.render(io.BytesIO(blob), True)
        padded = SAMPLE.ljust(replay.LIMIT)
        self.assertEqual(len(replay.render(io.BytesIO(padded), True)), 2)


if __name__ == "__main__":
    unittest.main()
