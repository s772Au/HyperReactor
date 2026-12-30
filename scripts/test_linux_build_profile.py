"""Exercise the profiler without building a second kernel in the test suite."""

import contextlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

if __package__:
    from . import linux_build_profile as profile
else:
    import linux_build_profile as profile


@unittest.skipUnless(sys.platform == "linux", "Linux wait4 and du")
class LinuxBuildProfile(unittest.TestCase):
    def test_clean_export_and_edits_do_not_touch_checkout_or_user_target(self):
        edits = ("kernel/src/bin/hr-host.rs", "kernel/src/lib.rs")
        before = [(profile.ROOT / file).read_bytes() for file in edits]
        touched = []
        with tempfile.TemporaryDirectory() as folder:
            user_target = Path(folder)
            sentinel = user_target / "untouched"
            sentinel.write_text("keep")

            def capture(command, source, env):
                self.assertNotEqual(source, profile.ROOT)
                self.assertNotEqual(Path(env["CARGO_TARGET_DIR"]), user_target)
                self.assertEqual(env["CARGO_BUILD_BUILD_DIR"], env["CARGO_TARGET_DIR"])
                self.assertEqual(env["CARGO_INCREMENTAL"], "1")
                self.assertIn("--locked", command)
                self.assertIn("--offline", command)
                touched.append([(source / file).read_bytes().endswith(profile.EDIT) for file in edits])
                return {"exit_code": 0}

            with patch.dict(os.environ, CARGO_TARGET_DIR=folder, CARGO_BUILD_BUILD_DIR=folder), patch.object(
                profile, "measure", capture
            ), contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(profile.main(["build"]), 0)
            self.assertEqual(list(user_target.iterdir()), [sentinel])
            self.assertEqual(sentinel.read_text(), "keep")
        self.assertEqual(touched, [[False, False], [False, False], [True, False], [True, True]])
        self.assertEqual(before, [(profile.ROOT / file).read_bytes() for file in edits])

    def test_check_touch_changes_only_the_exported_library_timestamp(self):
        library = Path("kernel/src/lib.rs")
        original = profile.ROOT / library
        content = original.read_bytes()
        mtime = original.stat().st_mtime_ns
        observed = []
        copies = []

        def capture(command, source, env):
            self.assertEqual(command[:2], ["cargo", "check"])
            self.assertIn("--all-targets", command)
            self.assertEqual(env["CARGO_INCREMENTAL"], "1")
            copy = source / library
            self.assertNotEqual(copy, original)
            copies.append(copy.read_bytes())
            if not observed:
                # Make the timestamp change deterministic even on coarse filesystems.
                os.utime(copy, (1, 1))
            observed.append(copy.stat().st_mtime_ns)
            return {"exit_code": 0}

        output = io.StringIO()
        with patch.object(profile, "measure", capture), contextlib.redirect_stdout(output):
            self.assertEqual(profile.main(["check-touch"]), 0)
        phases = [json.loads(line)["phase"] for line in output.getvalue().splitlines()]
        self.assertEqual(phases, ["clean", "unchanged", "lib-touch", "post-touch"])
        self.assertEqual(observed[0], observed[1])
        self.assertGreater(observed[2], observed[1])
        self.assertEqual(observed[2], observed[3])
        self.assertEqual(len(set(copies)), 1)
        self.assertEqual(original.stat().st_mtime_ns, mtime)
        self.assertEqual(original.read_bytes(), content)

    def test_first_failure_is_reported_and_stops_the_run(self):
        output = io.StringIO()
        with patch.object(profile, "measure", return_value={"exit_code": 101}) as invoke:
            with contextlib.redirect_stdout(output):
                self.assertEqual(profile.main(["check"]), 101)
        invoke.assert_called_once()
        result = json.loads(output.getvalue())
        self.assertEqual((result["phase"], result["exit_code"]), ("clean", 101))
        self.assertIn("--all-targets", result["command"])
        self.assertFalse(invoke.call_args.args[1].exists())

    def test_interrupted_phase_does_not_reuse_the_previous_report(self):
        def simulate(command, source, env):
            reports = Path(env["CARGO_TARGET_DIR"]) / "cargo-timings"
            if reports.exists():
                return {"exit_code": -15}
            reports.mkdir()
            (reports / "cargo-timing.html").write_text("clean")
            return {"exit_code": 0}

        with tempfile.TemporaryDirectory() as folder, patch.object(profile, "measure", simulate):
            reports = Path(folder) / "reports"
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertEqual(profile.main(["check", "--timings-dir", str(reports)]), 143)
            records = list(map(json.loads, output.getvalue().splitlines()))
            self.assertEqual([row["exit_code"] for row in records], [0, -15])
            self.assertEqual((reports / "clean.html").read_text(), "clean")
            self.assertFalse((reports / "unchanged.html").exists())

    def test_test_binaries_are_built_first_and_run_only_once(self):
        compile_step, run_step = profile.phases("test")
        self.assertIn("--no-run", compile_step[1])
        self.assertNotIn("--no-run", run_step[1])
        self.assertEqual(compile_step[1][:-1], run_step[1])
        self.assertEqual(run_step[1].count("--test"), 4)

    def test_library_runs_cold_then_warm_with_the_same_arguments(self):
        with patch.object(profile, "measure", return_value={"exit_code": 0}) as invoke:
            with contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(profile.main(["lib", "--commit", "HEAD", "--jobs", "3"]), 0)
        cold, warm = map(json.loads, output.getvalue().splitlines())
        self.assertEqual((cold["phase"], warm["phase"]), ("clean", "unchanged"))
        self.assertEqual(cold["command"], warm["command"])
        self.assertEqual(cold["command"][:2], ["cargo", "test"])
        self.assertEqual(cold["command"][-1], "--lib")
        self.assertEqual(cold["command"][cold["command"].index("--jobs") + 1], "3")
        self.assertRegex(cold["commit"], r"^[0-9a-f]{40}$")
        self.assertEqual(cold["commit"], warm["commit"])
        self.assertEqual(invoke.call_count, 2)

    def test_existing_output_and_invalid_job_count_are_rejected(self):
        with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stderr(io.StringIO()):
            for extra in (["--jobs", "0"], ["--jobs", "-1"], ["--timings-dir", folder],
                          ["--commit", "HEAD:kernel/Cargo.lock"]):
                with self.subTest(extra=extra), self.assertRaises(SystemExit) as error:
                    profile.main(["build", *extra])
                self.assertEqual(error.exception.code, 2)

    def test_real_child_status_and_usage(self):
        start = time.monotonic()
        child = [sys.executable, "-c", "import time; time.sleep(0.05); raise SystemExit(7)"]
        result = profile.measure(child, profile.ROOT, os.environ)
        elapsed = time.monotonic() - start
        self.assertEqual(result["exit_code"], 7)
        self.assertGreaterEqual(result["wall_s"], 0.05)
        self.assertLessEqual(result["wall_s"], elapsed + 0.0001)
        self.assertGreater(result["max_rss_kib"], 0)


if __name__ == "__main__":
    unittest.main()
