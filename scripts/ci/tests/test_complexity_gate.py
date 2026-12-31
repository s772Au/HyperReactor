#!/usr/bin/env python3
"""Tests for scripts/ci/complexity_gate.py. Standard-library unittest only.

All tests use synthetic cargo compiler-message JSON and fake cargo/rustc
scripts; nothing compiles Rust or needs network/model credentials.
"""
from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

TESTS_DIR = Path(__file__).resolve().parent
CI_DIR = TESTS_DIR.parent
if str(CI_DIR) not in sys.path:
    sys.path.insert(0, str(CI_DIR))
try:
    import tomllib
except ModuleNotFoundError as error:  # Python 3.10 on the WSL Ubuntu 22.04 host
    raise unittest.SkipTest("complexity gate tests require Python 3.11+ (tomllib)") from error
import complexity_gate as cg  # noqa: E402
import quality_gate as qg  # noqa: E402

RUSTC_V1 = "rustc 1.99.0 (fake-aaaa 2026-01-01)"
CARGO_V1 = "cargo 1.99.0 (fake-aaaa 2026-01-01)"
RUSTC_V2 = "rustc 1.99.1 (fake-bbbb 2026-02-02)"
SHA = "0123456789abcdef0123456789abcdef01234567"
TOO_MANY_LINES = "clippy::too_many_lines"
COGNITIVE = "clippy::cognitive_complexity"
EXPECTED_COMPLEXITY_ARGS = [
    "clippy", "--locked", "--all-features", "--lib", "--bins",
    "--manifest-path", "kernel/Cargo.toml", "--message-format=json",
    "--", "-W", "clippy::too_many_lines", "-W", "clippy::cognitive_complexity",
]

SOURCE_FILES = (
    "kernel/src/lib.rs",
    "kernel/src/host/deep.rs",
    "kernel/src/bin/alias.rs",
    "kernel/tests/t.rs",
    "kernel/examples/e.rs",
    "README.md",
)


def make_source_tree(root: Path) -> None:
    for relative in SOURCE_FILES:
        target = root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(b"// placeholder for span path resolution\n")


def compiler_message(
    repo: Path,
    file_name: str,
    code: str | None,
    *,
    level: str = "warning",
    spans: list[dict] | None = None,
    text: str = "synthetic complexity warning",
    reason: str = "compiler-message",
    manifest: str | None = None,
    rendered: str | None = None,
) -> str:
    if spans is None:
        spans = [{"file_name": file_name, "is_primary": True, "line": 1, "column": 1}]
    payload = {
        "reason": reason,
        "manifest_path": str(repo / "kernel" / "Cargo.toml") if manifest is None else manifest,
        "message": {
            "level": level,
            "message": text,
            "code": None if code is None else {"code": code},
            "spans": spans,
            "rendered": rendered,
        },
    }
    return json.dumps(payload)


def raw_lines(*items: str) -> str:
    return "\n".join(items) + "\n"


class ParsingTests(unittest.TestCase):
    """Synthetic cargo JSON: lint/scope filtering, span attribution, strict input."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="cg-parse-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo = self.tmp / "repo"
        make_source_tree(self.repo)
        self.outside = self.tmp / "registry" / "src" / "dep" / "lib.rs"
        self.outside.parent.mkdir(parents=True, exist_ok=True)
        self.outside.write_bytes(b"// dependency source outside repo\n")

    def test_scope_and_lint_filters_count_only_production_complexity(self) -> None:
        root, outside = self.repo, self.outside
        items = [
            compiler_message(root, "src/lib.rs", TOO_MANY_LINES),
            compiler_message(root, "src/lib.rs", TOO_MANY_LINES),
            compiler_message(root, "src/lib.rs", COGNITIVE),
            compiler_message(root, str(root / "kernel/src/host/deep.rs"), TOO_MANY_LINES),
            compiler_message(root, "kernel/src/lib.rs", TOO_MANY_LINES),
            compiler_message(root, "src/bin/../bin/alias.rs", TOO_MANY_LINES),
            compiler_message(root, "src/lib.rs", "clippy::needless_return"),
            compiler_message(root, "tests/t.rs", TOO_MANY_LINES),
            compiler_message(root, "examples/e.rs", COGNITIVE),
            compiler_message(root, "src/lib.rs", TOO_MANY_LINES, level="note"),
            compiler_message(root, "src/lib.rs", TOO_MANY_LINES, reason="compiler-artifact"),
            compiler_message(root, str(outside), TOO_MANY_LINES),
        ]
        counts, stats = cg.complexity_counts_from_json(raw_lines(*items), root)
        self.assertEqual(counts, {
            "kernel/src/bin/alias.rs|clippy::too_many_lines": 1,
            "kernel/src/host/deep.rs|clippy::too_many_lines": 1,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
            "kernel/src/lib.rs|clippy::too_many_lines": 3,
        })
        self.assertEqual(stats["counted_in_scope"], 6)
        self.assertEqual(stats["keys_in_scope"], 4)
        self.assertEqual(stats["out_of_scope_complexity"], 2)
        self.assertEqual(stats["other_lints"], 1)
        self.assertEqual(stats["ignored_non_repo"], 1)
        self.assertEqual(stats["warnings"], 10)
        self.assertEqual(stats["compiler_messages"], 11)
        self.assertEqual(stats["invalid_json_lines"], 0)
        self.assertEqual(stats["unknown_lints"], [])

    def test_span_attribution_handles_package_relative_macros_and_multiple_primaries(self) -> None:
        root, outside = self.repo, self.outside
        rustc_macro = "/rustc/fake/library/core/src/macros/mod.rs"

        def span(file_name: str, primary: bool = True, expansion: dict | None = None) -> dict:
            return {"file_name": file_name, "is_primary": primary, "expansion": expansion}

        def expansion(call_site: dict) -> dict:
            return {"macro_decl_name": "assert_eq!", "span": call_site}

        items = [
            compiler_message(
                root, rustc_macro, TOO_MANY_LINES,
                spans=[span(rustc_macro, expansion=expansion(span("src/host/deep.rs", primary=False)))],
            ),
            compiler_message(
                root, rustc_macro, COGNITIVE,
                spans=[span(rustc_macro), {"file_name": "src/lib.rs", "is_primary": True}],
            ),
            compiler_message(
                root, str(outside), TOO_MANY_LINES,
                spans=[span(str(outside), expansion=expansion(span(str(outside), primary=False)))],
            ),
            compiler_message(
                root, rustc_macro, COGNITIVE,
                spans=[span(rustc_macro, expansion=expansion(span("tests/t.rs", primary=False)))],
            ),
            compiler_message(root, "src/lib.rs", "clippy::manual_strip", spans=[]),
        ]
        counts, stats = cg.complexity_counts_from_json(raw_lines(*items), root)
        self.assertEqual(counts, {
            "kernel/src/host/deep.rs|clippy::too_many_lines": 1,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
        })
        self.assertEqual(stats["out_of_scope_complexity"], 1)
        self.assertEqual(stats["ignored_non_repo"], 1)
        self.assertEqual(stats["unattributed"], 1)

    def test_malformed_duplicate_and_non_object_json_fail_closed(self) -> None:
        cases = [
            ("malformed", "{not json\n"),
            ("non-object", "[1, 2]\n"),
            ('missing message', '{"reason": "compiler-message", "message": "nope"}\n'),
            ('duplicate key', '{"reason": "compiler-message", "reason": "compiler-artifact"}\n'),
        ]
        for label, raw in cases:
            with self.subTest(label=label):
                with self.assertRaises(cg.GateError) as caught:
                    cg.complexity_counts_from_json(raw, self.repo)
                message = str(caught.exception)
                if label == "duplicate key":
                    self.assertIn("repeats JSON key", message)
                elif label == "malformed":
                    self.assertIn("invalid JSON", message)
                elif label == "non-object":
                    self.assertIn("non-object JSON", message)
                else:
                    self.assertIn("no message object", message)

    def test_unknown_lint_diagnostic_is_collected_for_fail_closed_handling(self) -> None:
        unknown = compiler_message(
            self.repo, "<command line>", "E0602", spans=[],
            text="unknown lint: `clippy::nope`",
        )
        scan = cg.scan_compiler_messages(raw_lines(unknown))
        self.assertEqual(scan["compiler_messages"], 1)
        self.assertEqual(len(scan["unknown_lints"]), 1)
        self.assertEqual(scan["unknown_lints"][0]["code"], "E0602")
        self.assertIn("unknown lint", scan["unknown_lints"][0]["message"])
        self.assertEqual(cg.scan_compiler_messages("")["compiler_messages"], 0)

    def test_controlled_clippy_config_pins_thresholds_and_records_digest(self) -> None:
        text = cg.controlled_clippy_config_text()
        self.assertEqual(
            text,
            "# Generated by scripts/ci/complexity_gate.py; thresholds are pinned.\n"
            "too-many-lines-threshold = 100\n"
            "cognitive-complexity-threshold = 25\n",
        )
        self.assertEqual(tomllib.loads(text), {
            "too-many-lines-threshold": 100,
            "cognitive-complexity-threshold": 25,
        })
        info = cg.controlled_clippy_config_info()
        self.assertEqual(info["env_var"], "CLIPPY_CONF_DIR")
        self.assertEqual(info["filename"], "clippy.toml")
        self.assertEqual(info["thresholds"], {TOO_MANY_LINES: 100, COGNITIVE: 25})
        self.assertEqual(info["keys"], {
            TOO_MANY_LINES: "too-many-lines-threshold",
            COGNITIVE: "cognitive-complexity-threshold",
        })
        self.assertEqual(info["sha256"], hashlib.sha256(text.encode("utf-8")).hexdigest())
        self.assertNotIn("inherited_env_overridden", info)

    def test_measured_targets_are_non_test_lib_and_bins_only(self) -> None:
        self.assertEqual(cg.COMPLEXITY_TARGET_ARGS, ["--lib", "--bins"])
        self.assertEqual(cg.COMPLEXITY_CLIPPY_ARGS, EXPECTED_COMPLEXITY_ARGS)
        for required in (
            "--locked", "--all-features", "--lib", "--bins",
            "--manifest-path", "kernel/Cargo.toml", "--message-format=json",
            "-W", TOO_MANY_LINES, "-W", COGNITIVE,
        ):
            self.assertIn(required, EXPECTED_COMPLEXITY_ARGS)
        for forbidden in (
            "--all-targets", "--tests", "--test", "--benches", "--examples", "--example",
        ):
            self.assertNotIn(forbidden, EXPECTED_COMPLEXITY_ARGS)


class BaselineTests(unittest.TestCase):
    """Baseline schema, validation, missing-file handling and comparisons."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="cg-baseline-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.path = self.tmp / "complexity-baseline.json"
        self.counts = {
            "kernel/src/lib.rs|clippy::too_many_lines": 2,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
            "kernel/src/host/deep.rs|clippy::too_many_lines": 3,
        }

    def payload(self, **overrides: object) -> dict:
        document = cg.build_complexity_baseline(
            self.counts, RUSTC_V1, CARGO_V1, measured_sha=SHA
        )
        document.update(overrides)
        return document

    def write(self, payload: object) -> Path:
        self.path.write_text(json.dumps(payload), encoding="utf-8")
        return self.path

    def test_build_document_is_canonical_and_loadable(self) -> None:
        messy = {
            "kernel/src/lib.rs|clippy::too_many_lines": 2,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
            "kernel/src/host/deep.rs|clippy::too_many_lines": 3,
            "kernel/src/zero.rs|clippy::too_many_lines": 0,
        }
        document = cg.build_complexity_baseline(
            messy, RUSTC_V1, CARGO_V1, measured_sha=SHA
        )
        self.assertEqual(document, {
            "schema": "hyperreactor-complexity-baseline-v1",
            "recorded_with": {"rustc": RUSTC_V1, "cargo": CARGO_V1},
            "measured_sha": SHA,
            "scope": "kernel/src/**",
            "lints": [TOO_MANY_LINES, COGNITIVE],
            "thresholds": {TOO_MANY_LINES: 100, COGNITIVE: 25},
            "total": 6,
            "counts": dict(sorted(self.counts.items())),
        })
        self.assertEqual(cg.load_complexity_baseline(self.write(document)), document)
        for optional in ("measured_sha", "scope", "lints", "thresholds"):
            minimal = dict(document)
            del minimal[optional]
            with self.subTest(removed=optional):
                self.assertEqual(cg.load_complexity_baseline(self.write(minimal))["total"], 6)

    def test_missing_baseline_is_a_tool_error_with_update_hint(self) -> None:
        with self.assertRaises(cg.GateError) as caught:
            cg.load_complexity_baseline(self.path)
        self.assertIn("not found", str(caught.exception))
        self.assertIn("--update-baseline", str(caught.exception))

    def test_invalid_baseline_manifests_are_rejected(self) -> None:
        invalid = [
            ("schema", {"schema": "wrong-schema"}),
            ("total-mismatch", {"total": 99}),
            ("negative-count", {"counts": {"kernel/src/lib.rs|clippy::too_many_lines": -1}, "total": -1}),
            ("bool-count", {"counts": {"kernel/src/lib.rs|clippy::too_many_lines": True}, "total": 1}),
            ("float-count", {"counts": {"kernel/src/lib.rs|clippy::too_many_lines": 1.0}, "total": 1}),
            ("bad-key", {"counts": {"no-pipe": 1}, "total": 1}),
            ("unknown-lint-key", {"counts": {"kernel/src/lib.rs|clippy::needless_return": 1}, "total": 1}),
            ("out-of-scope-key", {"counts": {"kernel/tests/t.rs|clippy::too_many_lines": 1}, "total": 1}),
            ("backslash-key", {"counts": {"kernel\\src\\lib.rs|clippy::too_many_lines": 1}, "total": 1}),
            ("dotdot-key", {"counts": {"kernel/src/../tests/t.rs|clippy::too_many_lines": 1}, "total": 1}),
            ("missing-recorded-with", {"recorded_with": None}),
            ("non-string-rustc", {"recorded_with": {"rustc": 1, "cargo": CARGO_V1}}),
            ("empty-zero-debt", {"counts": {}, "total": 0}),
            ("bad-scope", {"scope": "kernel/**"}),
            ("bad-lints", {"lints": [TOO_MANY_LINES]}),
            ("bad-thresholds", {"thresholds": {TOO_MANY_LINES: 80, COGNITIVE: 25}}),
            ("bad-sha", {"measured_sha": "not-a-sha"}),
            ("uppercase-sha", {"measured_sha": SHA.upper()}),
        ]
        for label, overrides in invalid:
            with self.subTest(label=label):
                with self.assertRaises(cg.GateError):
                    cg.load_complexity_baseline(self.write(self.payload(**overrides)))

    def test_baseline_rejects_duplicate_keys_and_nonfinite_totals(self) -> None:
        duplicate = self.path
        duplicate.write_text('{"schema":"hyperreactor-complexity-baseline-v1","total":2,"total":3}', encoding="utf-8")
        with self.assertRaises(cg.GateError) as caught:
            cg.load_complexity_baseline(duplicate)
        self.assertIn("duplicate JSON object key", str(caught.exception))

        prefix = json.dumps(self.payload())[:-1] + ', "total": '
        for literal in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(literal=literal):
                self.path.write_text(prefix + literal + "}", encoding="utf-8")
                with self.assertRaises(cg.GateError):
                    cg.load_complexity_baseline(self.path)


FAKE_RUSTC_SOURCE = "\n".join([
    'from pathlib import Path',
    'import sys',
    'state = Path(__file__).resolve().parent',
    'if sys.argv[1:] == ["--version"]:',
    '    sys.stdout.write((state / "rustc_version.txt").read_text(encoding="utf-8"))',
    'else:',
    '    print("unexpected rustc arguments: " + repr(sys.argv[1:]), file=sys.stderr)',
    '    raise SystemExit(3)',
]) + "\n"

FAKE_CARGO_SOURCE = "\n".join([
    'from pathlib import Path',
    'import json',
    'import os',
    'import sys',
    'state = Path(__file__).resolve().parent',
    'args = sys.argv[1:]',
    'if args == ["--version"]:',
    '    sys.stdout.write((state / "cargo_version.txt").read_text(encoding="utf-8"))',
    'else:',
    '    (state / "cargo_args.json").write_text(json.dumps(args), encoding="utf-8")',
    '    (state / "cargo_cwd.txt").write_text(os.getcwd(), encoding="utf-8")',
    '    conf_dir = os.environ.get("CLIPPY_CONF_DIR")',
    '    conf_text = None',
    '    if conf_dir:',
    '        conf_path = Path(conf_dir) / "clippy.toml"',
    '        if conf_path.is_file():',
    '            conf_text = conf_path.read_text(encoding="utf-8")',
    '    (state / "cargo_env.json").write_text(json.dumps({"CLIPPY_CONF_DIR": conf_dir, "conf_dir_exists": bool(conf_dir) and Path(conf_dir).is_dir(), "conf_text": conf_text}), encoding="utf-8")',
    '    raw = (state / "clippy_stdout.txt").read_bytes()',
    '    sys.stdout.buffer.write(raw)',
    '    sys.stdout.buffer.flush()',
    '    sys.stderr.write((state / "cargo_stderr.txt").read_text(encoding="utf-8"))',
    '    sys.stderr.flush()',
    '    code = int((state / "cargo_exit.txt").read_text(encoding="utf-8").strip())',
    '    raise SystemExit(code)',
]) + "\n"


class GateSubprocessTests(unittest.TestCase):
    """Real subprocess/capture/baseline I/O through fake cargo and rustc scripts."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="cg-e2e-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo = self.tmp / "repo"
        make_source_tree(self.repo)
        self.state = self.tmp / "state"
        self.state.mkdir()
        self.fake_cargo = self.state / "fake_cargo.py"
        self.fake_rustc = self.state / "fake_rustc.py"
        self.fake_cargo.write_bytes(FAKE_CARGO_SOURCE.encode("utf-8"))
        self.fake_rustc.write_bytes(FAKE_RUSTC_SOURCE.encode("utf-8"))
        self.cargo_prefix = [sys.executable, str(self.fake_cargo)]
        self.rustc_prefix = [sys.executable, str(self.fake_rustc)]
        self.baseline = self.repo / cg.DEFAULT_BASELINE
        self.baseline.parent.mkdir(parents=True, exist_ok=True)
        self.capture = self.state / "complexity-capture.jsonl"

    def write_state(
        self,
        raw_stdout: str,
        *,
        rustc_version: str = RUSTC_V1,
        cargo_version: str = CARGO_V1,
        exit_code: int = 0,
        stderr: str = "Finished dev profile\n",
    ) -> None:
        (self.state / "clippy_stdout.txt").write_bytes(raw_stdout.encode("utf-8"))
        (self.state / "cargo_stderr.txt").write_bytes(stderr.encode("utf-8"))
        (self.state / "cargo_exit.txt").write_bytes(f"{exit_code}\n".encode("utf-8"))
        (self.state / "rustc_version.txt").write_bytes(f"{rustc_version}\n".encode("utf-8"))
        (self.state / "cargo_version.txt").write_bytes(f"{cargo_version}\n".encode("utf-8"))

    def warning_json(self, file_name: str, code: str) -> str:
        return compiler_message(self.repo, file_name, code)

    def run_gate(self, **kwargs: object) -> dict:
        return cg.run_complexity_gate(
            self.repo, self.baseline,
            cargo_prefix=self.cargo_prefix, rustc_prefix=self.rustc_prefix,
            **kwargs,
        )

    def baseline_bytes(self, counts: dict[str, int] | None = None) -> bytes:
        if counts is None:
            counts = {"kernel/src/lib.rs|clippy::too_many_lines": 1}
        document = cg.build_complexity_baseline(
            counts, RUSTC_V1, CARGO_V1, measured_sha=SHA
        )
        return (json.dumps(document, ensure_ascii=False, indent=2) + "\n").encode("utf-8")

    def test_update_equal_increase_toolchain_mismatch_and_decrease(self) -> None:
        key_tml = "kernel/src/lib.rs|clippy::too_many_lines"
        key_cog = "kernel/src/lib.rs|clippy::cognitive_complexity"
        raw1 = raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
            self.warning_json("tests/t.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", "clippy::needless_return"),
        )
        counts1 = {key_cog: 1, key_tml: 2}
        self.write_state(raw1)

        r1 = self.run_gate(update_baseline=True, capture_path=self.capture)
        self.assertEqual(r1["exit_code"], 0)
        self.assertTrue(r1["ok"])
        self.assertTrue(r1["baseline_updated"])
        self.assertEqual(r1["total"], 3)
        self.assertEqual(r1["counts"], counts1)
        self.assertEqual(r1["lint_totals"], {TOO_MANY_LINES: 2, COGNITIVE: 1})
        self.assertEqual(r1["diagnostic_stats"]["warnings"], 5)
        self.assertEqual(r1["diagnostic_stats"]["counted_in_scope"], 3)
        self.assertEqual(r1["diagnostic_stats"]["out_of_scope_complexity"], 1)
        self.assertEqual(r1["diagnostic_stats"]["other_lints"], 1)
        self.assertEqual(r1["diagnostic_stats"]["invalid_json_lines"], 0)
        self.assertEqual(r1["diagnostic_stats"]["unknown_lints"], [])
        self.assertIsNone(r1["measured_sha"])
        expected_document = {
            "schema": "hyperreactor-complexity-baseline-v1",
            "recorded_with": {"rustc": RUSTC_V1, "cargo": CARGO_V1},
            "measured_sha": None,
            "scope": "kernel/src/**",
            "lints": [TOO_MANY_LINES, COGNITIVE],
            "thresholds": {TOO_MANY_LINES: 100, COGNITIVE: 25},
            "total": 3,
            "counts": counts1,
        }
        baseline_bytes = self.baseline.read_bytes()
        self.assertEqual(json.loads(baseline_bytes.decode("utf-8")), expected_document)
        self.assertEqual(self.capture.read_bytes(), raw1.encode("utf-8"))
        recorded_args = json.loads((self.state / "cargo_args.json").read_text(encoding="utf-8"))
        self.assertEqual(recorded_args, EXPECTED_COMPLEXITY_ARGS)
        recorded_cwd = Path((self.state / "cargo_cwd.txt").read_text(encoding="utf-8"))
        self.assertEqual(recorded_cwd.resolve(), self.repo.resolve())
        render1 = cg.render_complexity_report(r1)
        self.assertIn("BASELINE UPDATED", render1)
        self.assertIn("3 warnings across 2 keys", render1)
        self.assertIn(RUSTC_V1, render1)

        r2 = self.run_gate(update_baseline=False)
        self.assertEqual(r2["exit_code"], 0)
        self.assertTrue(r2["ok"])
        self.assertFalse(r2["baseline_updated"])
        self.assertTrue(r2["rustc_matches"])
        self.assertTrue(r2["cargo_matches"])
        self.assertEqual(r2["increases"], [])
        self.assertEqual(r2["decreases"], [])
        self.assertEqual(r2["baseline_total"], 3)
        self.assertEqual(r2["baseline_keys"], 2)
        self.assertEqual(r2["baseline_lint_totals"], {TOO_MANY_LINES: 2, COGNITIVE: 1})
        self.assertEqual(self.baseline.read_bytes(), baseline_bytes)
        render2 = cg.render_complexity_report(r2)
        self.assertIn("complexity gate: PASS", render2)
        self.assertIn("No key exceeds the baseline.", render2)
        self.assertNotIn("WARNING: toolchain differs", render2)

        self.write_state(raw1, rustc_version=RUSTC_V2, cargo_version=CARGO_V1)
        r3 = self.run_gate(update_baseline=False)
        self.assertEqual(r3["exit_code"], 0)
        self.assertTrue(r3["ok"])
        self.assertFalse(r3["rustc_matches"])
        self.assertTrue(r3["cargo_matches"])
        self.assertEqual(r3["recorded_with"]["rustc"], RUSTC_V2)
        self.assertEqual(r3["baseline_recorded_with"]["rustc"], RUSTC_V1)
        self.assertEqual(self.baseline.read_bytes(), baseline_bytes)
        render3 = cg.render_complexity_report(r3)
        self.assertIn("WARNING: toolchain differs", render3)
        self.assertIn(RUSTC_V1, render3)
        self.assertIn(RUSTC_V2, render3)
        self.assertIn("--update-baseline", render3)
        self.assertIn("complexity gate: PASS", render3)

        raw2 = raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        )
        self.write_state(raw2, rustc_version=RUSTC_V2, cargo_version=CARGO_V1)
        r4 = self.run_gate(update_baseline=False)
        self.assertEqual(r4["exit_code"], 1)
        self.assertFalse(r4["ok"])
        self.assertEqual(r4["total"], 4)
        self.assertEqual(r4["baseline_total"], 3)
        self.assertEqual(r4["increases"], [{
            "key": key_tml, "path": "kernel/src/lib.rs", "code": TOO_MANY_LINES,
            "baseline": 2, "current": 3, "delta": 1,
        }])
        self.assertEqual(r4["decreases"], [])
        self.assertEqual(self.baseline.read_bytes(), baseline_bytes)
        render4 = cg.render_complexity_report(r4)
        self.assertIn("WARNING: toolchain differs", render4)
        self.assertIn("complexity gate: FAIL", render4)
        self.assertIn(f"{key_tml}: 2 -> 3 (+1)", render4)
        self.assertIn("Counts above the baseline", render4)

        r5 = self.run_gate(update_baseline=True)
        self.assertEqual(r5["exit_code"], 0)
        self.assertTrue(r5["baseline_updated"])
        refreshed = json.loads(self.baseline.read_bytes().decode("utf-8"))
        self.assertEqual(refreshed["recorded_with"], {"rustc": RUSTC_V2, "cargo": CARGO_V1})
        self.assertEqual(refreshed["total"], 4)
        self.assertEqual(refreshed["counts"], {key_cog: 1, key_tml: 3})

        # A partial decrease passes; a full zero drop for one lint when the
        # baseline records debt is rejected by the per-lint guard (tested below).
        raw3 = raw_lines(
            self.warning_json("src/lib.rs", COGNITIVE),
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
        )
        self.write_state(raw3, rustc_version=RUSTC_V2, cargo_version=CARGO_V1)
        r6 = self.run_gate(update_baseline=False)
        self.assertEqual(r6["exit_code"], 0)
        self.assertTrue(r6["ok"])
        self.assertEqual(r6["total"], 2)
        self.assertEqual(r6["baseline_total"], 4)
        self.assertEqual(r6["increases"], [])
        self.assertEqual(r6["decreases"], [{
            "key": key_tml, "path": "kernel/src/lib.rs", "code": TOO_MANY_LINES,
            "baseline": 3, "current": 1, "delta": -2,
        }])
        render6 = cg.render_complexity_report(r6)
        self.assertIn("complexity gate: PASS", render6)
        self.assertIn("decreases: 1 key(s), 2 warning(s)", render6)

        raw4 = raw_lines(
            self.warning_json("src/lib.rs", COGNITIVE),
            self.warning_json("src/host/deep.rs", TOO_MANY_LINES),
        )
        self.write_state(raw4, rustc_version=RUSTC_V2, cargo_version=CARGO_V1)
        r7 = self.run_gate(update_baseline=False)
        self.assertEqual(r7["exit_code"], 1)
        self.assertEqual(r7["total"], 2)
        self.assertLess(r7["total"], r7["baseline_total"])
        self.assertEqual(r7["increases"], [{
            "key": "kernel/src/host/deep.rs|clippy::too_many_lines",
            "path": "kernel/src/host/deep.rs", "code": TOO_MANY_LINES,
            "baseline": 0, "current": 1, "delta": 1,
        }])
        self.assertEqual(len(r7["decreases"]), 1)
        self.assertIn("complexity gate: FAIL", cg.render_complexity_report(r7))

    def test_update_refuses_failure_zero_unknown_and_invalid_json_without_touching_baseline(self) -> None:
        sentinel = self.baseline_bytes({"kernel/src/lib.rs|clippy::too_many_lines": 1})
        valid = raw_lines(self.warning_json("src/lib.rs", TOO_MANY_LINES))
        zero_in_scope = raw_lines(
            self.warning_json("tests/t.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", "clippy::needless_return"),
        )
        unknown = raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            compiler_message(self.repo, "<command line>", "E0602", spans=[], text="unknown lint: `clippy::nope`"),
        )
        bad_json = raw_lines(self.warning_json("src/lib.rs", TOO_MANY_LINES), "{broken")
        duplicate = raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            '{"reason": "compiler-message", "reason": "compiler-artifact"}',
        )
        cases = [
            ("cargo-failure", valid, 7, "cargo clippy failed with exit code 7", "boom"),
            ("zero-in-scope-update", zero_in_scope, 0, "zero in-scope complexity diagnostics", "update"),
            ("zero-in-scope-check", zero_in_scope, 0, "zero in-scope complexity diagnostics", "check"),
            ("unknown-lint", unknown, 0, "unknown lint diagnostic", "update"),
            ("invalid-json", bad_json, 0, "invalid JSON", "update"),
            ("duplicate-key", duplicate, 0, "repeats JSON key", "update"),
        ]
        for label, raw, exit_code, needle, mode in cases:
            with self.subTest(label=label):
                self.baseline.write_bytes(sentinel)
                self.capture.unlink(missing_ok=True)
                self.write_state(raw, exit_code=exit_code, stderr="boom failure\n" if exit_code else "Finished\n")
                update = mode == "update"
                with self.assertRaises(cg.GateError) as caught:
                    self.run_gate(update_baseline=update, capture_path=self.capture)
                self.assertIn(needle, str(caught.exception))
                self.assertEqual(self.baseline.read_bytes(), sentinel)
                self.assertEqual(self.capture.read_bytes(), raw.encode("utf-8"))
                if exit_code:
                    self.assertIn("stderr tail", str(caught.exception))
                    self.assertIn("boom", str(caught.exception))

        # With no baseline yet, a zero-diagnostic run must not create one.
        self.baseline.unlink(missing_ok=True)
        self.write_state(zero_in_scope)
        with self.assertRaises(cg.GateError):
            self.run_gate(update_baseline=True)
        self.assertFalse(self.baseline.exists())

        # An empty successful cargo stdout also fails closed.
        self.write_state("")
        with self.assertRaises(cg.GateError) as caught:
            self.run_gate(update_baseline=False)
        self.assertIn("zero in-scope complexity diagnostics", str(caught.exception))

    def test_check_against_missing_baseline_fails_closed(self) -> None:
        self.write_state(raw_lines(self.warning_json("src/lib.rs", TOO_MANY_LINES)))
        with self.assertRaises(cg.GateError) as caught:
            self.run_gate(update_baseline=False)
        self.assertIn("not found", str(caught.exception))

    def test_migration_from_all_targets_baseline_passes_then_explicit_reviewed_update(self) -> None:
        # Legacy baseline shape: production diagnostics counted twice (normal
        # target and test harness) plus a key that only contained test code.
        old_counts = {
            "kernel/src/lib.rs|clippy::too_many_lines": 4,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 2,
            "kernel/src/host/deep.rs|clippy::cognitive_complexity": 2,
        }
        old_doc = cg.build_complexity_baseline(old_counts, RUSTC_V1, CARGO_V1, measured_sha=SHA)
        old_bytes = (json.dumps(old_doc, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
        self.baseline.write_bytes(old_bytes)
        # Production-only measurement emits each production diagnostic once and
        # emits nothing for the test-only key.
        raw = raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        )
        self.write_state(raw)
        checked = self.run_gate(update_baseline=False)
        self.assertEqual(checked["exit_code"], 0)
        self.assertTrue(checked["ok"])
        self.assertEqual(checked["total"], 3)
        self.assertEqual(checked["increases"], [])
        decreased = {entry["key"]: entry for entry in checked["decreases"]}
        self.assertEqual(set(decreased), set(old_counts))
        self.assertEqual(decreased["kernel/src/lib.rs|clippy::too_many_lines"]["current"], 2)
        self.assertEqual(decreased["kernel/src/lib.rs|clippy::cognitive_complexity"]["current"], 1)
        self.assertEqual(decreased["kernel/src/host/deep.rs|clippy::cognitive_complexity"]["current"], 0)
        self.assertEqual(self.baseline.read_bytes(), old_bytes, "check must not auto-refresh")

        updated = self.run_gate(update_baseline=True)
        self.assertTrue(updated["baseline_updated"])
        refreshed = json.loads(self.baseline.read_text(encoding="utf-8"))
        self.assertEqual(refreshed["counts"], {
            "kernel/src/lib.rs|clippy::too_many_lines": 2,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
        })
        self.assertEqual(refreshed["total"], 3)
        self.assertEqual(refreshed["scope"], cg.SCOPE_DESCRIPTION)
        self.assertEqual(refreshed["lints"], list(cg.LINT_CODES))
        self.assertEqual(refreshed["thresholds"], cg.LINT_THRESHOLDS)
        after = self.run_gate(update_baseline=False)
        self.assertEqual(after["exit_code"], 0)
        self.assertTrue(after["ok"])
        self.assertEqual(after["decreases"], [])

        # Migration must not weaken the per-key ratchet: a new production key
        # still fails even when the total is below the updated baseline.
        self.write_state(raw_lines(
            self.warning_json("src/lib.rs", COGNITIVE),
            self.warning_json("src/host/deep.rs", TOO_MANY_LINES),
        ))
        failed = self.run_gate(update_baseline=False)
        self.assertEqual(failed["exit_code"], 1)
        self.assertEqual(failed["total"], 2)
        self.assertEqual(failed["increases"], [{
            "key": "kernel/src/host/deep.rs|clippy::too_many_lines",
            "path": "kernel/src/host/deep.rs",
            "code": TOO_MANY_LINES,
            "baseline": 0,
            "current": 1,
            "delta": 1,
        }])


    def test_controlled_clippy_config_ignores_repository_and_inherited_drift(self) -> None:
        drift = "too-many-lines-threshold = 999\ncognitive-complexity-threshold = 999\n"
        (self.repo / "clippy.toml").write_text(drift, encoding="utf-8")
        (self.repo / "kernel" / "clippy.toml").write_text(drift, encoding="utf-8")
        inherited = self.tmp / "inherited-conf"
        inherited.mkdir()
        (inherited / "clippy.toml").write_text(drift, encoding="utf-8")
        raw = raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        )
        self.write_state(raw)
        with mock.patch.dict(os.environ, {"CLIPPY_CONF_DIR": str(inherited)}):
            updated = self.run_gate(update_baseline=True)
        self.assertEqual(updated["exit_code"], 0)
        self.assertTrue(updated["baseline_updated"])
        expected_text = cg.controlled_clippy_config_text()
        info = updated["clippy_config"]
        self.assertEqual(info["env_var"], "CLIPPY_CONF_DIR")
        self.assertEqual(info["filename"], "clippy.toml")
        self.assertEqual(info["thresholds"], {TOO_MANY_LINES: 100, COGNITIVE: 25})
        self.assertEqual(info["keys"], {
            TOO_MANY_LINES: "too-many-lines-threshold",
            COGNITIVE: "cognitive-complexity-threshold",
        })
        self.assertEqual(info["sha256"], hashlib.sha256(expected_text.encode("utf-8")).hexdigest())
        self.assertTrue(info["inherited_env_overridden"])
        env_record = json.loads((self.state / "cargo_env.json").read_text(encoding="utf-8"))
        conf_dir = Path(env_record["CLIPPY_CONF_DIR"]).resolve()
        self.assertTrue(env_record["conf_dir_exists"])
        self.assertEqual(env_record["conf_text"], expected_text)
        self.assertNotEqual(conf_dir, inherited.resolve())
        self.assertNotEqual(conf_dir, self.repo.resolve())
        self.assertNotEqual(conf_dir, (self.repo / "kernel").resolve())
        self.assertFalse(conf_dir.exists(), "controlled config directory must be cleaned up")
        render = cg.render_complexity_report(updated)
        self.assertIn("clippy config: controlled clippy.toml via CLIPPY_CONF_DIR", render)
        self.assertIn("too-many-lines-threshold=100", render)
        self.assertIn("cognitive-complexity-threshold=25", render)
        self.assertIn(info["sha256"][:12], render)

        checked = self.run_gate(update_baseline=False)
        self.assertEqual(checked["exit_code"], 0)
        self.assertTrue(checked["ok"])
        checked_env = json.loads((self.state / "cargo_env.json").read_text(encoding="utf-8"))
        self.assertEqual(checked_env["conf_text"], expected_text)
        self.assertFalse(checked["clippy_config"]["inherited_env_overridden"])

    def test_read_only_custom_baseline_override_still_supported(self) -> None:
        custom = self.state / "read-only-baseline.json"
        custom.write_bytes(self.baseline_bytes({
            "kernel/src/lib.rs|clippy::too_many_lines": 2,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
        }))
        before = custom.read_bytes()
        self.write_state(raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        ))
        result = cg.run_complexity_gate(
            self.repo, custom, update_baseline=False,
            cargo_prefix=self.cargo_prefix, rustc_prefix=self.rustc_prefix,
        )
        self.assertEqual(result["exit_code"], 0)
        self.assertTrue(result["ok"])
        self.assertEqual(result["baseline_total"], 3)
        self.assertEqual(result["baseline_lint_totals"], {TOO_MANY_LINES: 2, COGNITIVE: 1})
        self.assertEqual(custom.read_bytes(), before)
        self.assertFalse(self.baseline.exists())

    def test_update_baseline_rejects_noncanonical_path_without_running_cargo(self) -> None:
        custom = self.state / "custom-baseline.json"
        self.write_state(raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        ))
        with self.assertRaises(cg.GateError) as caught:
            cg.run_complexity_gate(
                self.repo, custom, update_baseline=True,
                cargo_prefix=self.cargo_prefix, rustc_prefix=self.rustc_prefix,
            )
        message = str(caught.exception)
        self.assertIn("only rewrites the canonical baseline", message)
        self.assertIn("scripts/ci/complexity-baseline.json", message)
        self.assertFalse(custom.exists())
        self.assertFalse(self.baseline.exists())
        self.assertFalse((self.state / "cargo_args.json").exists())
        self.assertFalse((self.state / "cargo_env.json").exists())

    def test_update_baseline_validates_existing_default_baseline_before_cargo(self) -> None:
        valid_doc = cg.build_complexity_baseline(
            {"kernel/src/lib.rs|clippy::too_many_lines": 1},
            RUSTC_V1, CARGO_V1, measured_sha=SHA,
        )
        corrupt_cases = [
            ("invalid-json", b"{not json\n"),
            ("wrong-schema", json.dumps({**valid_doc, "schema": "wrong"}).encode("utf-8")),
            ("total-mismatch", json.dumps({**valid_doc, "total": 5}).encode("utf-8")),
            ("counts-not-object", json.dumps({**valid_doc, "counts": []}).encode("utf-8")),
            (
                "negative-count",
                json.dumps({
                    **valid_doc,
                    "counts": {"kernel/src/lib.rs|clippy::too_many_lines": -1},
                    "total": -1,
                }).encode("utf-8"),
            ),
            (
                "duplicate-key",
                b'{"schema":"hyperreactor-complexity-baseline-v1","total":1,"total":2}\n',
            ),
            ("zero-total", json.dumps({**valid_doc, "counts": {}, "total": 0}).encode("utf-8")),
        ]
        self.write_state(raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        ))
        for label, content in corrupt_cases:
            with self.subTest(label=label):
                self.baseline.write_bytes(content)
                (self.state / "cargo_args.json").unlink(missing_ok=True)
                (self.state / "cargo_env.json").unlink(missing_ok=True)
                with self.assertRaises(cg.GateError) as caught:
                    self.run_gate(update_baseline=True)
                self.assertIn("complexity baseline", str(caught.exception))
                self.assertEqual(self.baseline.read_bytes(), content)
                self.assertFalse((self.state / "cargo_args.json").exists())
                self.assertFalse((self.state / "cargo_env.json").exists())

    def test_update_baseline_write_failure_keeps_old_baseline_and_cleans_temp(self) -> None:
        old_bytes = self.baseline_bytes({
            "kernel/src/lib.rs|clippy::too_many_lines": 5,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
        })
        self.baseline.write_bytes(old_bytes)
        self.write_state(raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        ))
        with mock.patch.object(
            cg.qg.os, "replace", side_effect=OSError("simulated replace failure")
        ):
            with self.assertRaises(cg.GateError) as caught:
                self.run_gate(update_baseline=True)
        message = str(caught.exception)
        self.assertIn("cannot write", message)
        self.assertIn("simulated replace failure", message)
        self.assertEqual(self.baseline.read_bytes(), old_bytes)
        leftovers = [
            p.name for p in self.baseline.parent.iterdir()
            if p.name.startswith("." + self.baseline.name + ".") and p.name.endswith(".tmp")
        ]
        self.assertEqual(leftovers, [])
        checked = self.run_gate(update_baseline=False)
        self.assertEqual(checked["exit_code"], 0)
        self.assertTrue(checked["ok"])
        self.assertEqual(checked["baseline_total"], 6)
        self.assertEqual(checked["decreases"], [{
            "key": "kernel/src/lib.rs|clippy::too_many_lines",
            "path": "kernel/src/lib.rs", "code": TOO_MANY_LINES,
            "baseline": 5, "current": 1, "delta": -4,
        }])

    def test_per_lint_zero_diagnostic_guard_fails_closed(self) -> None:
        old_bytes = self.baseline_bytes({
            "kernel/src/lib.rs|clippy::too_many_lines": 2,
            "kernel/src/lib.rs|clippy::cognitive_complexity": 1,
        })
        cases = [
            (
                "too_many_lines-silent",
                raw_lines(self.warning_json("src/lib.rs", COGNITIVE)),
                TOO_MANY_LINES,
            ),
            (
                "cognitive-silent",
                raw_lines(self.warning_json("src/lib.rs", TOO_MANY_LINES)),
                COGNITIVE,
            ),
        ]
        for label, raw, silent in cases:
            with self.subTest(label=label):
                self.baseline.write_bytes(old_bytes)
                self.write_state(raw)
                with self.assertRaises(cg.GateError) as caught:
                    self.run_gate(update_baseline=False)
                message = str(caught.exception)
                self.assertIn("complexity lint guard", message)
                self.assertIn("zero in-scope diagnostics", message)
                self.assertIn(silent, message)
                self.assertEqual(self.baseline.read_bytes(), old_bytes)

    def test_per_lint_zero_guard_accepts_zero_baseline_lint_and_explicit_refresh(self) -> None:
        key_tml = "kernel/src/lib.rs|clippy::too_many_lines"
        key_cog = "kernel/src/lib.rs|clippy::cognitive_complexity"
        raw = raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
        )
        self.baseline.write_bytes(self.baseline_bytes({key_tml: 2}))
        self.write_state(raw)
        passed = self.run_gate(update_baseline=False)
        self.assertEqual(passed["exit_code"], 0)
        self.assertTrue(passed["ok"])
        self.assertEqual(passed["lint_totals"], {TOO_MANY_LINES: 2, COGNITIVE: 0})
        self.assertEqual(passed["baseline_lint_totals"], {TOO_MANY_LINES: 2, COGNITIVE: 0})

        self.baseline.write_bytes(self.baseline_bytes({key_tml: 2, key_cog: 1}))
        with self.assertRaises(cg.GateError) as caught:
            self.run_gate(update_baseline=False)
        self.assertIn(COGNITIVE, str(caught.exception))
        updated = self.run_gate(update_baseline=True)
        self.assertEqual(updated["exit_code"], 0)
        self.assertTrue(updated["baseline_updated"])
        refreshed = json.loads(self.baseline.read_text(encoding="utf-8"))
        self.assertEqual(refreshed["counts"], {key_tml: 2})
        self.assertEqual(refreshed["total"], 2)
        self.assertEqual(refreshed["lints"], list(cg.LINT_CODES))
        checked = self.run_gate(update_baseline=False)
        self.assertEqual(checked["exit_code"], 0)
        self.assertTrue(checked["ok"])
        self.assertEqual(checked["baseline_lint_totals"], {TOO_MANY_LINES: 2, COGNITIVE: 0})

    def test_fake_cargo_receives_exact_cli_after_lint_flags(self) -> None:
        self.write_state(raw_lines(
            self.warning_json("src/lib.rs", TOO_MANY_LINES),
            self.warning_json("src/lib.rs", COGNITIVE),
        ))
        result = self.run_gate(update_baseline=True)
        self.assertEqual(result["exit_code"], 0)
        recorded_args = json.loads((self.state / "cargo_args.json").read_text(encoding="utf-8"))
        self.assertEqual(recorded_args, EXPECTED_COMPLEXITY_ARGS)
        self.assertEqual(recorded_args[-4:], ["-W", TOO_MANY_LINES, "-W", COGNITIVE])


class CliTests(unittest.TestCase):
    """CLI parser/list/main plumbing without invoking real cargo."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="cg-cli-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo = self.tmp / "repo"
        make_source_tree(self.repo)
        self.baseline = self.repo / cg.DEFAULT_BASELINE

    def run_main(self, args: list[str]) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(cg.qg, "discover_repo_root", return_value=self.repo):
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = cg.main(args)
        return code, out.getvalue(), err.getvalue()

    def report(self, *, ok: bool = True, exit_code: int = 0) -> dict:
        counts = {"kernel/src/lib.rs|clippy::too_many_lines": 2 if ok else 3}
        report = {
            "schema": cg.REPORT_SCHEMA,
            "gate": "complexity",
            "ok": ok,
            "exit_code": exit_code,
            "baseline_updated": False,
            "total": 2 if ok else 3,
            "counts": counts,
            "lint_totals": cg._per_lint_totals(counts),
            "baseline_total": 2,
            "baseline_keys": 1,
            "baseline_lint_totals": {TOO_MANY_LINES: 2, COGNITIVE: 0},
            "increases": [],
            "decreases": [],
            "rustc_matches": True,
            "cargo_matches": True,
            "recorded_with": {"rustc": RUSTC_V1, "cargo": CARGO_V1},
            "baseline_recorded_with": {"rustc": RUSTC_V1, "cargo": CARGO_V1},
            "measured_sha": SHA,
            "baseline_measured_sha": SHA,
            "baseline_path": cg.DEFAULT_BASELINE,
            "capture_path": None,
            "diagnostic_stats": {},
            "command": [],
            "scope": cg.SCOPE_DESCRIPTION,
            "lints": list(cg.LINT_CODES),
            "thresholds": dict(cg.LINT_THRESHOLDS),
        }
        if not ok:
            report["increases"] = [{
                "key": "kernel/src/lib.rs|clippy::too_many_lines",
                "path": "kernel/src/lib.rs", "code": TOO_MANY_LINES,
                "baseline": 2, "current": 3, "delta": 1,
            }]
        return report

    def test_help_exits_zero_and_documents_interfaces(self) -> None:
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit) as caught:
            cg.main(["--help"])
        self.assertEqual(caught.exception.code, 0)
        text = out.getvalue()
        for flag in ("--baseline", "--update-baseline", "--capture", "--json", "--list"):
            self.assertIn(flag, text)
        self.assertIn("clippy::too_many_lines", text)

    def test_list_reports_configuration_and_baseline_without_cargo(self) -> None:
        code, out, err = self.run_main(["--list"])
        self.assertEqual(code, 0)
        self.assertEqual(err, "")
        self.assertIn("complexity gate configuration", out)
        self.assertIn("scope: kernel/src/**", out)
        self.assertIn("non-test production lib/bin source only", out)
        self.assertIn("clippy::too_many_lines: threshold 100 lines", out)
        self.assertIn("clippy::cognitive_complexity: threshold 25 cognitive score", out)
        self.assertIn("command: cargo clippy --locked --all-features --lib --bins", out)
        self.assertNotIn("--all-targets", out)
        self.assertIn("baseline state: not loaded", out)

        self.baseline.parent.mkdir(parents=True, exist_ok=True)
        document = cg.build_complexity_baseline(
            {"kernel/src/lib.rs|clippy::too_many_lines": 3}, RUSTC_V1, CARGO_V1, measured_sha=SHA
        )
        self.baseline.write_text(json.dumps(document), encoding="utf-8")
        code, out, err = self.run_main(["--list"])
        self.assertEqual(code, 0)
        self.assertIn("baseline state: 3 warnings across 1 keys", out)
        self.assertIn("baseline by lint: clippy::too_many_lines=3, clippy::cognitive_complexity=0", out)
        self.assertIn(RUSTC_V1, out)
        self.assertIn(SHA, out)
        self.assertIn("baseline: " + cg.DEFAULT_BASELINE.replace("/", "/"), out)

    def test_list_rejects_combined_mutating_flags(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as caught:
            cg.main(["--list", "--update-baseline"])
        self.assertEqual(caught.exception.code, 2)
        self.assertIn("cannot be combined", err.getvalue())


    def test_update_baseline_rejects_baseline_override(self) -> None:
        custom = self.tmp / "custom-baseline.json"
        custom.write_text("{}", encoding="utf-8")
        for target in (custom, self.baseline):
            with self.subTest(target=target.name):
                err = io.StringIO()
                with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as caught:
                    cg.main(["--update-baseline", "--baseline", str(target)])
                self.assertEqual(caught.exception.code, 2)
                message = err.getvalue()
                self.assertIn("--update-baseline cannot be combined with --baseline", message)
                self.assertIn(cg.DEFAULT_BASELINE, message)
        self.assertEqual(custom.read_text(encoding="utf-8"), "{}")
        self.assertFalse(self.baseline.exists())

    def test_help_and_list_document_controlled_config_and_update_limits(self) -> None:
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit) as caught:
            cg.main(["--help"])
        self.assertEqual(caught.exception.code, 0)
        flat_help = " ".join(out.getvalue().split())
        self.assertIn("CLIPPY_CONF_DIR", flat_help)
        self.assertIn("generated temporary clippy.toml", flat_help)
        self.assertIn("--lib --bins", flat_help)
        self.assertNotIn("--all-targets", flat_help)
        self.assertIn("--update-baseline refuses --baseline", flat_help)
        self.assertIn("cannot be combined with --baseline", flat_help)
        code, listing, err = self.run_main(["--list"])
        self.assertEqual(code, 0)
        self.assertEqual(err, "")
        self.assertIn("clippy config: controlled temporary clippy.toml via CLIPPY_CONF_DIR", listing)
        self.assertIn("too-many-lines-threshold=100", listing)
        self.assertIn("cognitive-complexity-threshold=25", listing)

    def test_main_writes_json_and_maps_exit_codes(self) -> None:
        json_path = self.tmp / "report-pass.json"
        capture_path = self.tmp / "capture.jsonl"
        with mock.patch.object(cg.shutil, "which", side_effect=lambda name: f"/fake/{name}"), \
            mock.patch.object(cg, "run_complexity_gate", return_value=self.report()) as runner:
            code, out, err = self.run_main(["--json", str(json_path), "--capture", str(capture_path)])
        self.assertEqual(code, 0)
        self.assertEqual(err, "")
        self.assertIn("complexity gate: PASS", out)
        self.assertEqual(json.loads(json_path.read_text(encoding="utf-8")), self.report())
        self.assertFalse(runner.call_args.kwargs["update_baseline"])
        self.assertEqual(runner.call_args.kwargs["capture_path"], capture_path)
        self.assertEqual(runner.call_args.args[0], self.repo)
        self.assertEqual(runner.call_args.args[1], self.baseline)

        json_path.unlink()
        with mock.patch.object(cg.shutil, "which", side_effect=lambda name: f"/fake/{name}"), \
            mock.patch.object(cg, "run_complexity_gate", return_value=self.report(ok=False, exit_code=1)):
            code, out, err = self.run_main(["--json", str(json_path)])
        self.assertEqual(code, 1)
        self.assertIn("complexity gate: FAIL", out)
        self.assertEqual(json.loads(json_path.read_text(encoding="utf-8"))["exit_code"], 1)

        error_path = self.tmp / "report-error.json"
        with mock.patch.object(cg.shutil, "which", side_effect=lambda name: f"/fake/{name}"), \
            mock.patch.object(cg, "run_complexity_gate", side_effect=cg.GateError("boom")):
            code, out, err = self.run_main(["--json", str(error_path)])
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("complexity_gate: error: boom", err)
        error_doc = json.loads(error_path.read_text(encoding="utf-8"))
        self.assertEqual(error_doc, {
            "schema": cg.REPORT_SCHEMA,
            "gate": "complexity",
            "ok": False,
            "exit_code": 2,
            "error": "boom",
        })

    def test_main_missing_cargo_or_rustc_is_exit_two(self) -> None:
        for missing in ("cargo", "rustc"):
            with self.subTest(missing=missing):
                def which(name: str) -> str | None:
                    return None if name == missing else f"/fake/{name}"
                with mock.patch.object(cg.shutil, "which", side_effect=which):
                    code, out, err = self.run_main([])
                self.assertEqual(code, 2)
                self.assertEqual(out, "")
                self.assertIn(f"{missing} executable not found on PATH", err)


if __name__ == "__main__":
    unittest.main()
