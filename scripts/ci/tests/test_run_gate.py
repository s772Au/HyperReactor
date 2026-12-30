#!/usr/bin/env python3
"""Tests for scripts/ci/run_gate.py using only stdlib and fake commands.

Every CLI test runs against a fresh temporary git repository.  Step commands
are short Python programs, not project builds.  Set PYTHONDONTWRITEBYTECODE=1
when invoking the suite if bytecode files next to the runner are undesirable.
"""

from __future__ import annotations

import datetime as dt
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
CI_DIR = HERE.parent
if str(CI_DIR) not in sys.path:
    sys.path.insert(0, str(CI_DIR))

import run_gate

RUNNER = CI_DIR / "run_gate.py"


def _py(script: str) -> list[str]:
    return ["python", "-c", script]


def _libtest_line(passed: int, failed: int = 0, ignored: int = 0, filtered: int = 0) -> str:
    status = "ok" if failed == 0 else "FAILED"
    return (
        f"test result: {status}. {passed} passed; {failed} failed; {ignored} ignored; "
        f"0 measured; {filtered} filtered out; finished in 0.01s"
    )


class TempRepo:
    """A disposable git repo with one committed .gitignore entry for artifacts."""

    def __init__(self, base: Path):
        self.base = base
        self.root = base / "repo"
        self.root.mkdir(parents=True)
        (self.root / ".gitignore").write_text("artifacts/\n", encoding="utf-8")
        self.git("init", "--quiet")
        self.git("config", "core.autocrlf", "false")
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "user.email", "gate-tests@example.invalid")
        self.git("config", "user.name", "Gate Tests")
        self.git("symbolic-ref", "HEAD", "refs/heads/gate/test")
        self.git("add", "--", ".gitignore")
        self.git("commit", "--quiet", "-m", "initial commit")

    def git(self, *args: str) -> str:
        cp = subprocess.run(
            ["git", "-C", str(self.root), *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=20,
        )
        if cp.returncode != 0:
            raise AssertionError(
                f"git {' '.join(args)} failed ({cp.returncode}): {cp.stdout}\n{cp.stderr}"
            )
        return cp.stdout.strip()

    def write_manifest(
        self,
        layers: dict,
        *,
        commit: bool = True,
        rel_path: str = "scripts/ci/gates.json",
    ) -> Path:
        path = self.root / rel_path
        path.parent.mkdir(parents=True, exist_ok=True)
        document = {"schema": run_gate.MANIFEST_SCHEMA, "layers": layers}
        path.write_text(json.dumps(document, ensure_ascii=False, indent=2), encoding="utf-8")
        if commit:
            self.git("add", "--", rel_path)
            self.git("commit", "--quiet", "-m", "add gate manifest")
        return path

    def run_cli(self, *args: str, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env["PYTHONUTF8"] = "1"
        env["PYTHONIOENCODING"] = "utf-8"
        return subprocess.run(
            [sys.executable, str(RUNNER), *args],
            cwd=str(cwd or self.root),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=45,
        )


class CountParserTests(unittest.TestCase):
    def test_libtest_sums_multiple_results_and_ignored(self) -> None:
        output = "\n".join(
            [
                "running 3 tests",
                _libtest_line(2, 0, 1, 0),
                "     Running tests/next.rs",
                "running 3 tests",
                _libtest_line(1, 1, 2, 4),
            ]
        )
        self.assertEqual(
            run_gate.parse_libtest_counts(output),
            {"passed": 3, "failed": 1, "ignored": 3, "cancelled": 0},
        )
        zero = run_gate.parse_libtest_counts(_libtest_line(0, 0, 2, 5))
        self.assertEqual(zero, {"passed": 0, "failed": 0, "ignored": 2, "cancelled": 0})
        self.assertIsNone(run_gate.parse_libtest_counts("no summary at all"))

    def test_node_tap_sums_multiple_blocks_and_ignored(self) -> None:
        first = "\n".join(
            [
                "TAP version 13",
                "# tests 5",
                "# suites 0",
                "# pass 2",
                "# fail 1",
                "# cancelled 1",
                "# skipped 1",
                "# todo 1",
                "# duration_ms 10.5",
            ]
        )
        second = "\n".join(
            [
                "TAP version 13",
                "# tests 4",
                "# pass 3",
                "# fail 0",
                "# cancelled 0",
                "# skipped 1",
                "# todo 0",
            ]
        )
        counts = run_gate.parse_node_test_counts(first + "\nnot a summary line\n" + second)
        self.assertEqual(
            counts,
            {"passed": 5, "failed": 1, "ignored": 3, "cancelled": 1},
        )
        self.assertIsNone(run_gate.parse_node_test_counts("TAP without a final summary"))
        self.assertIsNone(run_gate.parse_node_test_counts("# tests 5\n# pass 5"))  # incomplete block

    def test_node_spec_sums_multiple_blocks_and_ignored(self) -> None:
        info = "\u2139"
        first = "\n".join(
            [
                f"{info} tests 6",
                f"{info} suites 1",
                f"{info} pass 3",
                f"{info} fail 1",
                f"{info} cancelled 1",
                f"{info} skipped 1",
                f"{info} todo 2",
                f"{info} duration_ms 8.5",
            ]
        )
        second = "\n".join(
            [
                f"{info} tests 2",
                f"{info} pass 2",
                f"{info} fail 0",
                f"{info} cancelled 0",
                f"{info} skipped 0",
                f"{info} todo 0",
            ]
        )
        counts = run_gate.parse_node_test_counts(first + "\nnoise\n" + second)
        self.assertEqual(
            counts,
            {"passed": 5, "failed": 1, "ignored": 3, "cancelled": 1},
        )

    def test_node_parser_accumulates_both_reporter_formats(self) -> None:
        info = "\u2139"
        tap = "# tests 2\n# pass 1\n# fail 0\n# cancelled 0\n# skipped 1\n# todo 0\n"
        spec = f"{info} tests 3\n{info} pass 2\n{info} fail 1\n{info} cancelled 0\n{info} skipped 0\n{info} todo 0"
        self.assertEqual(
            run_gate.parse_node_test_counts(tap + "\n" + spec),
            {"passed": 3, "failed": 1, "ignored": 1, "cancelled": 0},
        )

    def test_kind_selects_parser_and_other_kinds_autodetect(self) -> None:
        node_output = "# tests 3\n# pass 3\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n"
        lib_output = _libtest_line(4, 0, 1, 2)
        self.assertEqual(
            run_gate.parse_test_counts(node_output, "node-test"),
            {"passed": 3, "failed": 0, "ignored": 0, "cancelled": 0},
        )
        self.assertIsNone(run_gate.parse_test_counts(node_output, "cargo-test"))
        self.assertEqual(
            run_gate.parse_test_counts(lib_output, "cargo-test"),
            {"passed": 4, "failed": 0, "ignored": 1, "cancelled": 0},
        )
        self.assertIsNone(run_gate.parse_test_counts(lib_output, "node-test"))
        self.assertEqual(
            run_gate.parse_test_counts(node_output, "test"),
            {"passed": 3, "failed": 0, "ignored": 0, "cancelled": 0},
        )
        self.assertEqual(
            run_gate.parse_test_counts(lib_output, "custom-test"),
            {"passed": 4, "failed": 0, "ignored": 1, "cancelled": 0},
        )

    def test_error_hint_and_helpers(self) -> None:
        self.assertEqual(
            run_gate.extract_error_hint("starting\nAssertionError: boom detail\n}\n"),
            "AssertionError: boom detail",
        )
        self.assertIsNone(run_gate.extract_error_hint("   \n\n"))
        long_hint = run_gate.extract_error_hint("x" * 1000, max_chars=40)
        self.assertIsNotNone(long_hint)
        self.assertLessEqual(len(long_hint), 40)
        missing = "hr-ci-definitely-no-such-tool-5d3f"
        self.assertEqual(run_gate.detect_toolchain([missing]), {missing: None})
        self.assertEqual(run_gate.resolve_argv(["python", "-c", "pass"])[0], sys.executable)
        self.assertEqual(run_gate.resolve_argv(["python3", "-c", "pass"])[0], "python3")
        self.assertEqual(run_gate.resolve_argv(["python"] * 2), [sys.executable, "python"])


class GateRunnerCliTests(unittest.TestCase):
    maxDiff = None

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="hr-gate-tests-")
        self.addCleanup(self._tmp.cleanup)
        self.repo = TempRepo(Path(self._tmp.name))

    def _read_summary(self, layer: str = "unit", output_rel: str = "artifacts/ci") -> tuple[dict, Path]:
        path = self.repo.root / output_rel / f"{layer}-summary.json"
        self.assertTrue(path.is_file(), f"missing summary {path}")
        return json.loads(path.read_text(encoding="utf-8")), path

    def test_passing_run_metadata_markdown_dirty_tree_and_python_rewrite(self) -> None:
        rust_script = "\n".join(
            [
                "import sys",
                "print('FULL_LOG_MARKER: rust stdout')",
                "print('rust stderr marker', file=sys.stderr)",
                "print(" + repr(_libtest_line(2, 0, 1, 3)) + ")",
                "print(" + repr(_libtest_line(1, 0, 0, 0)) + ")",
                "print('PYEXE=' + sys.executable)",
                "sys.stdout.flush()",
            ]
        )
        info = "\u2139"
        spec_lines = ["tests 4", "pass 3", "fail 0", "cancelled 0", "skipped 1", "todo 0"]
        node_spec_script = "\n".join(f"print({(info + ' ' + line)!r})" for line in spec_lines)
        tap_script = "\n".join(
            [
                "print('TAP version 13')",
                "print('# tests 2')",
                "print('# pass 2')",
                "print('# fail 0')",
                "print('# cancelled 0')",
                "print('# skipped 0')",
                "print('# todo 0')",
            ]
        )
        build_script = (
            "print('building only')\n"
            "print("
            + repr(_libtest_line(9, 0, 0, 0))
            + ")\n"
        )
        layers = {
            "unit": {
                "description": "Unit checks for metadata",
                "steps": [
                    {
                        "id": "rust-unit",
                        "run": _py(rust_script),
                        "features": ["rust", "unit"],
                        "kind": "cargo-test",
                        "expect_tests": True,
                        "timeout_seconds": 60,
                    },
                    {
                        "id": "node-spec",
                        "run": _py(node_spec_script),
                        "features": ["node", "unit"],
                        "kind": "node-test",
                        "expect_tests": True,
                    },
                    {
                        "id": "node-tap",
                        "run": _py(tap_script),
                        "features": ["node", "tap"],
                        "kind": "node-test",
                        "expect_tests": True,
                    },
                    {
                        "id": "build-data",
                        "run": _py(build_script),
                        "cwd": "scripts/ci",
                        "features": ["build"],
                        "kind": "build",
                        "expect_tests": False,
                    },
                ],
            }
        }
        self.repo.write_manifest(layers)
        expected_sha = self.repo.git("rev-parse", "HEAD")

        cp = self.repo.run_cli("--layer", "unit", cwd=self.repo.root / "scripts" / "ci")
        self.assertEqual(cp.returncode, 0, cp.stdout + "\n" + cp.stderr)
        self.assertNotIn("FULL_LOG_MARKER", cp.stdout)
        self.assertNotIn("rust stderr marker", cp.stdout)

        summary, json_path = self._read_summary()
        expected_top = {
            "schema",
            "layer",
            "repo_commit_sha",
            "branch",
            "working_tree_dirty",
            "platform",
            "toolchain",
            "started_at",
            "finished_at",
            "duration_s",
            "outcome",
            "steps",
            "totals",
            "features",
            "git",
        }
        self.assertEqual(set(summary), expected_top)
        self.assertEqual(summary["schema"], "hyperreactor-ci-summary-v1")
        self.assertEqual(summary["layer"], "unit")
        self.assertEqual(summary["outcome"], "passed")
        self.assertEqual(summary["repo_commit_sha"], expected_sha)
        self.assertEqual(summary["branch"], "gate/test")
        self.assertIs(summary["working_tree_dirty"], False)
        self.assertEqual(summary["git"], {"sha": expected_sha, "branch": "gate/test", "dirty": False})
        self.assertEqual(set(summary["platform"]), {"system", "release", "machine"})
        self.assertTrue(all(isinstance(value, str) and value for value in summary["platform"].values()))
        self.assertEqual(set(summary["toolchain"]), {"rustc", "cargo", "node", "npm"})
        self.assertTrue(all(value is None or (isinstance(value, str) and value) for value in summary["toolchain"].values()))
        self.assertGreaterEqual(summary["duration_s"], 0.0)
        started = dt.datetime.fromisoformat(summary["started_at"].replace("Z", "+00:00"))
        finished = dt.datetime.fromisoformat(summary["finished_at"].replace("Z", "+00:00"))
        self.assertGreaterEqual(finished, started)
        self.assertEqual(
            summary["features"], ["build", "node", "rust", "tap", "unit"]
        )

        steps = summary["steps"]
        self.assertEqual([step["id"] for step in steps], ["rust-unit", "node-spec", "node-tap", "build-data"])
        expected_step_keys = {"id", "argv", "kind", "features", "exit_code", "status", "duration_s", "counts", "log"}
        for step in steps:
            self.assertEqual(set(step), expected_step_keys)
            self.assertEqual(step["status"], "passed")
            self.assertEqual(step["exit_code"], 0)
            self.assertGreaterEqual(step["duration_s"], 0.0)
            self.assertTrue(step["log"].startswith("artifacts/ci/logs/unit/"), step["log"])
            log_path = self.repo.root / step["log"]
            self.assertTrue(log_path.is_file(), step["log"])

        rust_step, spec_step, tap_step, build_step = steps
        self.assertEqual(rust_step["argv"], [sys.executable, "-c", rust_script])
        self.assertEqual(rust_step["counts"], {"passed": 3, "failed": 0, "ignored": 1, "cancelled": 0})
        self.assertEqual(spec_step["counts"], {"passed": 3, "failed": 0, "ignored": 1, "cancelled": 0})
        self.assertEqual(tap_step["counts"], {"passed": 2, "failed": 0, "ignored": 0, "cancelled": 0})
        self.assertIsNone(build_step["counts"])
        raw_log = (self.repo.root / rust_step["log"]).read_text(encoding="utf-8", errors="replace")
        self.assertIn("FULL_LOG_MARKER: rust stdout", raw_log)
        self.assertIn("rust stderr marker", raw_log)
        self.assertIn("PYEXE=" + sys.executable, raw_log)
        self.assertIn("TAP version 13", (self.repo.root / tap_step["log"]).read_text(encoding="utf-8"))

        self.assertEqual(summary["totals"], {"passed": 8, "failed": 0, "ignored": 2, "steps": 4})
        md_path = json_path.with_name("unit-summary.md")
        self.assertTrue(md_path.is_file())
        markdown = md_path.read_text(encoding="utf-8")
        for needle in [
            "# CI gate summary",
            "Outcome:**",
            "passed",
            expected_sha,
            "gate/test",
            "rust-unit",
            "node-spec",
            "node-tap",
            "build-data",
            "Platform",
            "Toolchain",
            "rustc",
            "cargo",
            "node",
            "npm",
            "Features",
            "passed=8",
            "ignored=2",
            "steps=4",
            "artifacts/ci/logs/unit/rust-unit.log",
        ]:
            self.assertIn(needle, markdown)
        self.assertNotIn("@@BT@@", markdown)
        self.assertIn("artifacts/ci/unit-summary.json", cp.stdout)

        # Start state must be captured before the runner creates output.  An
        # untracked file now makes both JSON copies and Markdown report dirty.
        (self.repo.root / "dirty-note.txt").write_text("uncommitted\n", encoding="utf-8")
        cp_dirty = self.repo.run_cli("--layer", "unit", "--output-dir", "artifacts/ci-dirty")
        self.assertEqual(cp_dirty.returncode, 0, cp_dirty.stdout + "\n" + cp_dirty.stderr)
        dirty_summary, dirty_json = self._read_summary(output_rel="artifacts/ci-dirty")
        self.assertIs(dirty_summary["working_tree_dirty"], True)
        self.assertIs(dirty_summary["git"]["dirty"], True)
        self.assertEqual(dirty_summary["git"]["sha"], expected_sha)
        self.assertEqual(dirty_summary["git"]["branch"], "gate/test")
        dirty_md = dirty_json.with_name("unit-summary.md").read_text(encoding="utf-8")
        self.assertIn("Working tree dirty", dirty_md)
        self.assertIn("true", dirty_md)
        self.assertIn(expected_sha, dirty_md)

    def test_zero_tests_fail_even_when_process_exits_zero(self) -> None:
        zero_script = "print('all tests filtered out')\nprint(" + repr(_libtest_line(0, 0, 2, 5)) + ")\n"
        silent_script = "print('everything looks fine, but no test summary was printed')"
        sentinel = self.repo.root / "artifacts" / "after-zero-tests.txt"
        after_script = (
            "from pathlib import Path; "
            f"Path({str(sentinel)!r}).write_text('ran', encoding='utf-8'); "
            "print('after ran')"
        )
        layers = {
            "unit": {
                "description": "Zero-test guard",
                "steps": [
                    {
                        "id": "filters-all",
                        "run": _py(zero_script),
                        "features": ["rust"],
                        "kind": "cargo-test",
                        "expect_tests": True,
                    },
                    {
                        "id": "silent-no-summary",
                        "run": _py(silent_script),
                        "features": ["node"],
                        "kind": "node-test",
                        "expect_tests": True,
                    },
                    {
                        "id": "after",
                        "run": _py(after_script),
                        "features": ["tooling"],
                        "kind": "tool",
                        "expect_tests": False,
                    },
                ],
            }
        }
        self.repo.write_manifest(layers)
        cp = self.repo.run_cli("--layer", "unit", "--keep-going")
        self.assertEqual(cp.returncode, 1, cp.stdout + "\n" + cp.stderr)
        self.assertIn("FAILED  step=filters-all", cp.stdout)
        self.assertIn("FAILED  step=silent-no-summary", cp.stdout)
        self.assertIn("passed=0", cp.stdout)
        self.assertTrue(sentinel.is_file(), "keep-going should run the later non-test step")

        summary, _ = self._read_summary()
        self.assertEqual(summary["outcome"], "failed")
        steps = summary["steps"]
        self.assertEqual([step["id"] for step in steps], ["filters-all", "silent-no-summary", "after"])
        filtered, silent, after = steps
        self.assertEqual(filtered["status"], "failed")
        self.assertEqual(filtered["exit_code"], 0)
        self.assertEqual(filtered["counts"], {"passed": 0, "failed": 0, "ignored": 2, "cancelled": 0})
        self.assertIn("parsed passed=0", filtered["error_hint"])
        self.assertIn("zero-test", filtered["error_hint"])
        self.assertEqual(silent["status"], "failed")
        self.assertEqual(silent["exit_code"], 0)
        self.assertEqual(silent["counts"], {"passed": 0, "failed": 0, "ignored": 0, "cancelled": 0})
        self.assertIn("no cargo/libtest or Node test summary was parsed", silent["error_hint"])
        self.assertEqual(after["status"], "passed")
        self.assertNotIn("error_hint", after)
        self.assertIsNone(after["counts"])
        self.assertEqual(summary["totals"], {"passed": 0, "failed": 0, "ignored": 2, "steps": 3})

    def test_failure_stops_by_default_keep_going_continues_and_clue_is_bounded(self) -> None:
        clue_script = "\n".join(
            [
                "import sys",
                "print('FULL_LOG_SHOULD_NOT_BE_ON_TERMINAL: noise')",
                "print(" + repr(_libtest_line(7, 0, 0, 0)) + ")",
                "sys.stdout.flush()",
                "print('AssertionError: boom-final-clue', file=sys.stderr)",
                "raise SystemExit(3)",
            ]
        )
        sentinel = self.repo.root / "artifacts" / "after-failure.txt"
        after_script = (
            "from pathlib import Path; "
            f"Path({str(sentinel)!r}).write_text('ran', encoding='utf-8'); "
            "print('next step ran')"
        )
        layers = {
            "unit": {
                "description": "Failure shutdown behavior",
                "steps": [
                    {
                        "id": "broken",
                        "run": _py(clue_script),
                        "features": ["diagnostics"],
                        "kind": "tool",
                        "expect_tests": False,
                    },
                    {
                        "id": "next",
                        "run": _py(after_script),
                        "features": ["continuation"],
                        "kind": "tool",
                        "expect_tests": False,
                    },
                ],
            }
        }
        self.repo.write_manifest(layers)

        cp = self.repo.run_cli("--layer", "unit")
        self.assertEqual(cp.returncode, 1, cp.stdout + "\n" + cp.stderr)
        combined = cp.stdout + "\n" + cp.stderr
        self.assertIn("FAILED  step=broken", combined)
        self.assertIn("status=failed", combined)
        self.assertIn("exit_code=3", combined)
        log_display = "artifacts/ci/logs/unit/broken.log"
        self.assertIn("log=" + log_display, combined)
        self.assertIn("boom-final-clue", combined)
        self.assertNotIn("FULL_LOG_SHOULD_NOT_BE_ON_TERMINAL", combined)
        self.assertFalse(sentinel.exists(), "default mode must stop at the failing step")

        summary, json_path = self._read_summary()
        self.assertEqual(summary["outcome"], "failed")
        self.assertEqual([step["id"] for step in summary["steps"]], ["broken"])
        failed = summary["steps"][0]
        self.assertEqual(failed["status"], "failed")
        self.assertEqual(failed["exit_code"], 3)
        self.assertIsNone(failed["counts"])
        self.assertEqual(failed["log"], log_display)
        self.assertEqual(failed["error_hint"], "AssertionError: boom-final-clue")
        self.assertEqual(summary["totals"], {"passed": 0, "failed": 0, "ignored": 0, "steps": 1})
        raw_log = (self.repo.root / log_display).read_text(encoding="utf-8", errors="replace")
        self.assertIn("FULL_LOG_SHOULD_NOT_BE_ON_TERMINAL: noise", raw_log)
        self.assertIn("AssertionError: boom-final-clue", raw_log)
        markdown = json_path.with_name("unit-summary.md").read_text(encoding="utf-8")
        self.assertIn("Diagnostics", markdown)
        self.assertIn("boom-final-clue", markdown)

        cp_keep = self.repo.run_cli("--layer", "unit", "--keep-going")
        self.assertEqual(cp_keep.returncode, 1, cp_keep.stdout + "\n" + cp_keep.stderr)
        self.assertTrue(sentinel.is_file(), "keep-going should execute the next step")
        self.assertNotIn("FULL_LOG_SHOULD_NOT_BE_ON_TERMINAL", cp_keep.stdout + "\n" + cp_keep.stderr)
        keep_summary, _ = self._read_summary()
        self.assertEqual(keep_summary["outcome"], "failed")
        self.assertEqual([step["id"] for step in keep_summary["steps"]], ["broken", "next"])
        self.assertEqual([step["status"] for step in keep_summary["steps"]], ["failed", "passed"])
        self.assertEqual(keep_summary["totals"]["steps"], 2)

    def test_timeout_marks_step_kills_process_tree_and_stops(self) -> None:
        survived = self.repo.root / "child-survived.txt"
        child_code = (
            "import time; "
            "time.sleep(1.2); "
            f"open({str(survived)!r}, 'w', encoding='utf-8').write('survived')"
        )
        parent_code = (
            "import subprocess, sys, time; "
            f"subprocess.Popen([sys.executable, '-c', {child_code!r}]); "
            "print('parent waiting', flush=True); "
            "time.sleep(30)"
        )
        sentinel = self.repo.root / "artifacts" / "after-timeout.txt"
        after_script = (
            "from pathlib import Path; "
            f"Path({str(sentinel)!r}).write_text('ran', encoding='utf-8')"
        )
        layers = {
            "unit": {
                "description": "Timeout process-tree kill",
                "steps": [
                    {
                        "id": "hang-tree",
                        "run": _py(parent_code),
                        "features": ["timeout"],
                        "kind": "tool",
                        "expect_tests": False,
                        "timeout_seconds": 0.5,
                    },
                    {
                        "id": "after-timeout",
                        "run": _py(after_script),
                        "features": ["continuation"],
                        "kind": "tool",
                        "expect_tests": False,
                    },
                ],
            }
        }
        self.repo.write_manifest(layers)
        cp = self.repo.run_cli("--layer", "unit")
        self.assertEqual(cp.returncode, 1, cp.stdout + "\n" + cp.stderr)
        combined = cp.stdout + "\n" + cp.stderr
        self.assertIn("TIMEOUT  step=hang-tree", combined)
        self.assertIn("status=timed_out", combined)
        log_display = "artifacts/ci/logs/unit/hang-tree.log"
        self.assertIn("log=" + log_display, combined)
        self.assertIn("timed out after 0.5s", combined)
        self.assertFalse(sentinel.exists(), "a timeout must stop later steps by default")

        summary, _ = self._read_summary()
        self.assertEqual(summary["outcome"], "timed_out")
        self.assertEqual([step["id"] for step in summary["steps"]], ["hang-tree"])
        step = summary["steps"][0]
        self.assertEqual(step["status"], "timed_out")
        self.assertIsInstance(step["exit_code"], int)
        self.assertIsNone(step["counts"])
        self.assertIn("timed out after 0.5s", step["error_hint"])
        self.assertGreaterEqual(step["duration_s"], 0.4)
        self.assertLess(step["duration_s"], 15.0)
        self.assertEqual(step["log"], log_display)
        self.assertIn("parent waiting", (self.repo.root / log_display).read_text(encoding="utf-8", errors="replace"))

        # The child sleeps 1.2 s before writing a survival marker.  Give a
        # wrongly-surviving grandchild ample time to prove the tree was not killed.
        time.sleep(1.4)
        self.assertFalse(survived.exists(), "timeout must kill the descendant process too")

        # --step-timeout overrides the manifest's per-step timeout.
        override_script = (
            "import time; time.sleep(0.25); "
            "print(" + repr(_libtest_line(1, 0, 0, 0)) + ")"
        )
        override_layers = {
            "unit": {
                "description": "CLI timeout override",
                "steps": [
                    {
                        "id": "override",
                        "run": _py(override_script),
                        "features": ["timeout"],
                        "kind": "cargo-test",
                        "expect_tests": True,
                        "timeout_seconds": 0.05,
                    }
                ],
            }
        }
        self.repo.write_manifest(override_layers)
        cp_override = self.repo.run_cli("--layer", "unit", "--step-timeout", "5")
        self.assertEqual(cp_override.returncode, 0, cp_override.stdout + "\n" + cp_override.stderr)
        override_summary, _ = self._read_summary()
        self.assertEqual(override_summary["outcome"], "passed")
        self.assertEqual(override_summary["steps"][0]["status"], "passed")
        self.assertEqual(override_summary["steps"][0]["counts"]["passed"], 1)

    def test_missing_command_is_environment_error_and_summary_is_still_written(self) -> None:
        missing_command = "hr-ci-no-such-command-40f1"
        sentinel = self.repo.root / "artifacts" / "after-env-error.txt"
        after_script = (
            "from pathlib import Path; "
            f"Path({str(sentinel)!r}).write_text('ran', encoding='utf-8')"
        )
        layers = {
            "unit": {
                "description": "Missing command classification",
                "steps": [
                    {
                        "id": "missing-tool",
                        "run": [missing_command],
                        "features": ["environment"],
                        "kind": "tool",
                        "expect_tests": False,
                    },
                    {
                        "id": "after-env-error",
                        "run": _py(after_script),
                        "kind": "tool",
                        "expect_tests": False,
                    },
                ],
            }
        }
        self.repo.write_manifest(layers)
        cp = self.repo.run_cli("--layer", "unit")
        self.assertEqual(cp.returncode, 2, cp.stdout + "\n" + cp.stderr)
        combined = cp.stdout + "\n" + cp.stderr
        self.assertIn("ENVIRONMENT_ERROR  step=missing-tool", combined)
        self.assertIn("status=environment_error", combined)
        self.assertIn("exit_code=null", combined)
        self.assertIn("command not found: " + missing_command, combined)
        log_display = "artifacts/ci/logs/unit/missing-tool.log"
        self.assertIn("log=" + log_display, combined)
        self.assertTrue((self.repo.root / log_display).is_file())
        self.assertFalse(sentinel.exists())

        summary, json_path = self._read_summary()
        self.assertEqual(summary["outcome"], "environment_error")
        self.assertEqual([step["id"] for step in summary["steps"]], ["missing-tool"])
        step = summary["steps"][0]
        self.assertEqual(step["status"], "environment_error")
        self.assertIsNone(step["exit_code"])
        self.assertIsNone(step["counts"])
        self.assertIn("command not found", step["error_hint"])
        self.assertEqual(summary["totals"], {"passed": 0, "failed": 0, "ignored": 0, "steps": 1})
        markdown = json_path.with_name("unit-summary.md").read_text(encoding="utf-8")
        self.assertIn("environment_error", markdown)
        self.assertIn("Diagnostics", markdown)

    def test_allow_failure_is_recorded_truthfully_but_nonblocking(self) -> None:
        optional_script = "\n".join(
            [
                "import sys",
                "print('optional bomb output')",
                "sys.stdout.flush()",
                "print('optional smoke failed: expected', file=sys.stderr)",
                "raise SystemExit(4)",
            ]
        )
        sentinel = self.repo.root / "artifacts" / "after-allowed-failure.txt"
        required_script = (
            "from pathlib import Path; "
            f"Path({str(sentinel)!r}).write_text('ran', encoding='utf-8'); "
            "print('required step ran')"
        )
        layers = {
            "unit": {
                "description": "Allowed failure semantics",
                "steps": [
                    {
                        "id": "optional-smoke",
                        "run": _py(optional_script),
                        "features": ["optional"],
                        "kind": "tool",
                        "expect_tests": False,
                        "allow_failure": True,
                    },
                    {
                        "id": "required-pass",
                        "run": _py(required_script),
                        "features": ["required"],
                        "kind": "tool",
                        "expect_tests": False,
                    },
                ],
            }
        }
        self.repo.write_manifest(layers)
        cp = self.repo.run_cli("--layer", "unit")
        self.assertEqual(cp.returncode, 0, cp.stdout + "\n" + cp.stderr)
        self.assertIn("FAILED (allow_failure)  step=optional-smoke", cp.stdout)
        self.assertIn("PASS  required-pass", cp.stdout)
        self.assertIn("outcome=passed", cp.stdout)
        self.assertTrue(sentinel.is_file(), "an allowed failure must not stop later steps")

        summary, json_path = self._read_summary()
        self.assertEqual(summary["outcome"], "passed")
        optional_step, required_step = summary["steps"]
        self.assertEqual(optional_step["status"], "failed")
        self.assertEqual(optional_step["exit_code"], 4)
        self.assertIn("expected", optional_step["error_hint"])
        self.assertEqual(required_step["status"], "passed")
        self.assertEqual(summary["totals"]["steps"], 2)
        markdown = json_path.with_name("unit-summary.md").read_text(encoding="utf-8")
        self.assertIn("failed (allow_failure)", markdown)
        self.assertIn("passed", markdown)

    def test_dry_run_and_list_do_not_execute_or_write(self) -> None:
        sentinel = self.repo.root / "dry-run-sentinel.txt"
        writer = (
            "from pathlib import Path; "
            f"Path({str(sentinel)!r}).write_text('ran', encoding='utf-8'); "
            "print('would have run')"
        )
        layers = {
            "unit": {
                "description": "Unit dry run layer",
                "steps": [
                    {
                        "id": "write-sentinel",
                        "run": _py(writer),
                        "features": ["dry"],
                        "kind": "tool",
                        "expect_tests": False,
                        "timeout_seconds": 12,
                    },
                    {
                        "id": "second-step",
                        "run": _py("print('second')"),
                        "features": ["dry"],
                        "kind": "tool",
                        "expect_tests": False,
                    },
                ],
            },
            "other": {
                "description": "Other listing layer",
                "steps": [
                    {
                        "id": "other-step",
                        "run": _py("print('other')"),
                        "kind": "tool",
                        "expect_tests": False,
                    }
                ],
            },
        }
        self.repo.write_manifest(layers)

        cp_dry = self.repo.run_cli("--layer", "unit", "--dry-run")
        self.assertEqual(cp_dry.returncode, 0, cp_dry.stdout + "\n" + cp_dry.stderr)
        self.assertIn("DRY RUN layer=unit", cp_dry.stdout)
        self.assertIn("STEP write-sentinel", cp_dry.stdout)
        self.assertIn("STEP second-step", cp_dry.stdout)
        argv_lines = [line.strip()[5:] for line in cp_dry.stdout.splitlines() if line.strip().startswith("argv=")]
        self.assertEqual(len(argv_lines), 2)
        parsed_first = json.loads(argv_lines[0])
        self.assertEqual(parsed_first[0], sys.executable)
        self.assertEqual(parsed_first[1:3], ["-c", writer])
        self.assertFalse(sentinel.exists(), "--dry-run must not execute the step")
        self.assertFalse((self.repo.root / "artifacts").exists(), "--dry-run must not write artifacts")

        cp_list = self.repo.run_cli("--list")
        self.assertEqual(cp_list.returncode, 0, cp_list.stdout + "\n" + cp_list.stderr)
        for needle in [
            "LAYER unit: Unit dry run layer",
            "STEP write-sentinel",
            "STEP second-step",
            "LAYER other: Other listing layer",
            "STEP other-step",
        ]:
            self.assertIn(needle, cp_list.stdout)
        self.assertFalse(sentinel.exists())
        self.assertFalse((self.repo.root / "artifacts").exists())

        cp_one = self.repo.run_cli("--list", "--layer", "other")
        self.assertEqual(cp_one.returncode, 0)
        self.assertIn("LAYER other", cp_one.stdout)
        self.assertIn("STEP other-step", cp_one.stdout)
        self.assertNotIn("write-sentinel", cp_one.stdout)

    def test_steps_filter_runs_only_selected_in_manifest_order(self) -> None:
        order_file = self.repo.root / "artifacts" / "selection-order.txt"

        def record_script(label: str, passed: int) -> str:
            return "\n".join(
                [
                    "from pathlib import Path",
                    f"p = Path({str(order_file)!r})",
                    "old = p.read_text(encoding='utf-8') if p.exists() else ''",
                    f"p.write_text(old + {label!r} + '\\n', encoding='utf-8')",
                    f"print({_libtest_line(passed)!r})",
                ]
            )

        layers = {
            "unit": {
                "description": "Step selection",
                "steps": [
                    {
                        "id": "first",
                        "run": _py(record_script("first", 1)),
                        "features": ["alpha", "shared"],
                        "kind": "cargo-test",
                        "expect_tests": True,
                    },
                    {
                        "id": "second",
                        "run": _py(record_script("second", 5)),
                        "features": ["beta"],
                        "kind": "cargo-test",
                        "expect_tests": True,
                    },
                    {
                        "id": "third",
                        "run": _py(record_script("third", 2)),
                        "features": ["gamma", "shared"],
                        "kind": "cargo-test",
                        "expect_tests": True,
                    },
                ],
            }
        }
        self.repo.write_manifest(layers)
        cp = self.repo.run_cli("--layer", "unit", "--steps", "third,first")
        self.assertEqual(cp.returncode, 0, cp.stdout + "\n" + cp.stderr)
        self.assertNotIn("RUN   unit/second", cp.stdout)
        summary, _ = self._read_summary()
        self.assertEqual([step["id"] for step in summary["steps"]], ["first", "third"])
        self.assertEqual(order_file.read_text(encoding="utf-8").splitlines(), ["first", "third"])
        self.assertEqual(summary["totals"], {"passed": 3, "failed": 0, "ignored": 0, "steps": 2})
        self.assertEqual(summary["features"], ["alpha", "gamma", "shared"])

    def test_duplicate_json_keys_are_rejected_for_layers_and_step_run(self) -> None:
        step_one = '{"id":"probe","run":["python","-c","print(1)"],"kind":"tool","expect_tests":false}'
        layers_first = '{"description":"first","steps":[' + step_one + ']}'
        cases = [
            (
                "duplicate top-level layers key",
                '{"schema":"SCHEMA","layers":{},"layers":{}}',
                "layers",
            ),
            (
                "duplicate layer name",
                '{"schema":"SCHEMA","layers":{"unit":'
                + layers_first
                + ',"unit":'
                + layers_first.replace("first", "second")
                + "}}",
                "unit",
            ),
            (
                "duplicate layer steps key",
                '{"schema":"SCHEMA","layers":{"unit":{"description":"d","steps":['
                + step_one
                + '],"steps":['
                + step_one
                + "]}}}",
                "steps",
            ),
            (
                "duplicate step run key",
                '{"schema":"SCHEMA","layers":{"unit":{"description":"d","steps":['
                '{"id":"probe","run":["python","-c","print(1)"],"run":["python","-c","print(2)"],'
                '"kind":"tool","expect_tests":false}]}}}',
                "run",
            ),
        ]
        duplicate_path = self.repo.root / "scripts" / "ci" / "duplicate.json"
        duplicate_path.parent.mkdir(parents=True, exist_ok=True)
        last_raw = ""
        for label, raw, duplicate_key in cases:
            with self.subTest(label=label):
                duplicate_path.write_text(raw.replace("SCHEMA", run_gate.MANIFEST_SCHEMA), encoding="utf-8")
                with self.assertRaises(run_gate.ManifestError) as caught:
                    run_gate.load_manifest(duplicate_path, self.repo.root)
                message = str(caught.exception)
                self.assertIn("duplicate JSON object key", message)
                self.assertIn(repr(duplicate_key), message)
                last_raw = raw
        duplicate_path.write_text(last_raw.replace("SCHEMA", run_gate.MANIFEST_SCHEMA), encoding="utf-8")
        cp = self.repo.run_cli("--manifest", "scripts/ci/duplicate.json", "--layer", "unit")
        self.assertEqual(cp.returncode, 2, cp.stdout + "\n" + cp.stderr)
        self.assertIn("manifest error", cp.stderr)
        self.assertIn("duplicate JSON object key 'run'", cp.stderr)
        self.assertFalse((self.repo.root / "artifacts").exists())

    def test_nonfinite_timeout_values_remain_rejected(self) -> None:
        prefix = (
            '{"schema":"SCHEMA","layers":{"unit":{"description":"d","steps":'
            '[{"id":"probe","run":["python","-c","pass"],"kind":"tool",'
            '"expect_tests":false,"timeout_seconds":'
        )
        path = self.repo.root / "scripts" / "ci" / "nonfinite.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        for literal in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(literal=literal):
                path.write_text(
                    (prefix + literal + "}]}}}").replace("SCHEMA", run_gate.MANIFEST_SCHEMA),
                    encoding="utf-8",
                )
                with self.assertRaisesRegex(run_gate.ManifestError, "positive finite number"):
                    run_gate.load_manifest(path, self.repo.root)

    def test_detached_head_records_null_branch_in_summary_and_markdown(self) -> None:
        layers = {
            "unit": {
                "description": "Detached metadata",
                "steps": [
                    {
                        "id": "noop",
                        "run": _py("print('noop')"),
                        "kind": "tool",
                        "expect_tests": False,
                    }
                ],
            }
        }
        self.repo.write_manifest(layers)
        self.repo.git("checkout", "--quiet", "--detach", "HEAD")
        sha = self.repo.git("rev-parse", "HEAD")
        info = run_gate.collect_git_info(self.repo.root)
        self.assertEqual(info, {"sha": sha, "branch": None, "dirty": False})

        cp = self.repo.run_cli("--layer", "unit")
        self.assertEqual(cp.returncode, 0, cp.stdout + "\n" + cp.stderr)
        summary, json_path = self._read_summary()
        self.assertEqual(summary["repo_commit_sha"], sha)
        self.assertIsNone(summary["branch"])
        self.assertEqual(summary["git"], {"sha": sha, "branch": None, "dirty": False})
        markdown = json_path.with_name("unit-summary.md").read_text(encoding="utf-8")
        self.assertIn("**Branch:**", markdown)
        self.assertIn("detached HEAD or unavailable", markdown)
        self.assertNotIn("**Branch:** " + chr(96) + "HEAD" + chr(96), markdown)

    def test_timeout_kills_orphaned_grandchild_after_intermediate_parent_exits(self) -> None:
        # parent stays alive; child starts a grandchild and exits immediately.
        # At timeout taskkill /T cannot see the grandchild via live parent
        # links.  The Windows job (or POSIX process group) must still kill it.
        scratch = self.repo.root / ".gate-tree-probe"
        scratch.mkdir()
        child_done = scratch / "child-exited.txt"
        survivor = scratch / "grandchild-survived.txt"
        grand_code = (
            "import time; "
            "time.sleep(1.8); "
            f"open({str(survivor)!r}, 'w', encoding='utf-8').write('grandchild survived')"
        )
        child_code = (
            "import subprocess, sys; "
            "subprocess.Popen("
            f"[sys.executable, '-c', {grand_code!r}], "
            "stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); "
            f"open({str(child_done)!r}, 'w', encoding='utf-8').write('child exited'); "
            "raise SystemExit(0)"
        )
        parent_code = (
            "import subprocess, sys, time; "
            "subprocess.Popen("
            f"[sys.executable, '-c', {child_code!r}], "
            "stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); "
            "print('parent waiting; child exits immediately leaving a grandchild', flush=True); "
            "time.sleep(30)"
        )
        log_path = scratch / "timeout.log"
        step = run_gate.Step(
            id="hang-orphan",
            run=(sys.executable, "-c", parent_code),
            cwd=scratch,
            cwd_text=".gate-tree-probe",
            features=(),
            kind="tool",
            expect_tests=False,
            timeout_seconds=1.0,
        )
        started = time.monotonic()
        record = run_gate.execute_step(
            step, log_path=log_path, log_display=".gate-tree-probe/timeout.log"
        )
        elapsed = time.monotonic() - started
        self.assertEqual(record["status"], "timed_out", record)
        self.assertLess(elapsed, 15.0)

        deadline = time.monotonic() + 1.0
        while not child_done.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        self.assertTrue(child_done.exists(), "intermediate parent never exited before timeout")
        self.assertIn("parent waiting", log_path.read_text(encoding="utf-8", errors="replace"))

        # If the grandchild were left alive it would write its marker at 1.8 s.
        time.sleep(2.0)
        self.assertFalse(survivor.exists(), "orphaned grandchild survived the step timeout")

    @unittest.skipUnless(os.name == "nt", "Windows kill-on-close job cleanup")
    def test_normal_completion_closes_windows_job_and_cleans_residual_child(self) -> None:
        scratch = self.repo.root / ".gate-normal-probe"
        scratch.mkdir()
        survivor = scratch / "residual-child-survived.txt"
        child_code = (
            "import time; "
            "time.sleep(1.0); "
            f"open({str(survivor)!r}, 'w', encoding='utf-8').write('residual child survived')"
        )
        parent_code = (
            "import subprocess, sys; "
            f"subprocess.Popen([sys.executable, '-c', {child_code!r}], "
            "stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); "
            "print('parent done; child is still sleeping', flush=True)"
        )
        log_path = scratch / "normal.log"
        step = run_gate.Step(
            id="leave-child",
            run=(sys.executable, "-c", parent_code),
            cwd=scratch,
            cwd_text=".gate-normal-probe",
            features=(),
            kind="tool",
            expect_tests=False,
            timeout_seconds=5.0,
        )
        record = run_gate.execute_step(step, log_path=log_path, log_display=".gate-normal-probe/normal.log")
        self.assertEqual(record["status"], "passed", record)
        self.assertEqual(record["exit_code"], 0)
        time.sleep(1.4)
        self.assertFalse(survivor.exists(), "normal step completion did not clean up its residual child")

    def test_invalid_arguments_and_manifest_exit_2_without_summary(self) -> None:
        layers = {
            "unit": {
                "description": "Argument validation",
                "steps": [
                    {
                        "id": "noop",
                        "run": _py("print('not executed')"),
                        "kind": "tool",
                        "expect_tests": False,
                    }
                ],
            }
        }
        manifest_path = self.repo.write_manifest(layers)

        cp_no_layer = self.repo.run_cli()
        self.assertEqual(cp_no_layer.returncode, 2)
        self.assertIn("--layer", cp_no_layer.stderr)

        cp_unknown_layer = self.repo.run_cli("--layer", "does-not-exist")
        self.assertEqual(cp_unknown_layer.returncode, 2)
        self.assertIn("unknown layer", cp_unknown_layer.stderr)

        cp_unknown_step = self.repo.run_cli("--layer", "unit", "--steps", "ghost")
        self.assertEqual(cp_unknown_step.returncode, 2)
        self.assertIn("unknown step", cp_unknown_step.stderr)

        cp_bad_timeout = self.repo.run_cli("--layer", "unit", "--step-timeout", "0")
        self.assertEqual(cp_bad_timeout.returncode, 2)
        self.assertIn("positive", cp_bad_timeout.stderr)

        self.assertFalse((self.repo.root / "artifacts").exists())
        manifest_path.write_text("{ this is not valid json", encoding="utf-8")
        cp_bad_manifest = self.repo.run_cli("--layer", "unit")
        self.assertEqual(cp_bad_manifest.returncode, 2)
        self.assertIn("manifest error", cp_bad_manifest.stderr)
        self.assertFalse((self.repo.root / "artifacts").exists(), "manifest errors happen before output creation")


if __name__ == "__main__":
    unittest.main(verbosity=2)
