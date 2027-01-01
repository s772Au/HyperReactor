#!/usr/bin/env python3
"""Tests for scripts/ci/quality_gate.py. Standard-library unittest only.

fmt tests use real temporary git repositories and the real rustfmt binary
(skipped when either executable is unavailable). Clippy tests never compile
Rust: pure functions are fed synthetic cargo compiler-message JSON, and the
subprocess orchestration is exercised through tiny fake cargo/rustc Python
scripts passed as executable prefixes.
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TESTS_DIR = Path(__file__).resolve().parent
CI_DIR = TESTS_DIR.parent
SCRIPT = CI_DIR / "quality_gate.py"
if str(CI_DIR) not in sys.path:
    sys.path.insert(0, str(CI_DIR))
import quality_gate as qg  # noqa: E402  (path set up above)

GIT = shutil.which("git")
RUSTFMT = shutil.which("rustfmt")

# Legacy debt: line 2 lacks spaces around '=' while every other line is
# already in rustfmt shape. This isolates untouched debt from new lines.
DIRTY_LEGACY = (
    "fn old_debt() {\n"
    "    let x=1;\n"
    "}\n"
    "\n"
    "fn stays_clean() {\n"
    "    let y = 2;\n"
    "}\n"
)
CLEAN_APPEND = "\nfn new_clean() {\n    let z = 3;\n}\n"
DIRTY_APPEND = "\nfn fresh(){let y=2;}\n"
NEW_DIRTY = "fn new_dirty(){let a=1;}\n"
NEW_CLEAN = "fn new_clean() {\n    let a = 1;\n}\n"


class TempGitRepo:
    """Throwaway git repo written under the system temp directory only."""

    def __init__(self, initial_files: dict[str, str], *, origin: bool = True):
        self._tmp = tempfile.TemporaryDirectory(prefix="qg-fmt-")
        self.root = Path(self._tmp.name).resolve()
        self.git("init", "-q")
        self.git("symbolic-ref", "HEAD", "refs/heads/main")
        self.git("config", "user.name", "Quality Gate Tests")
        self.git("config", "user.email", "quality-gate@example.invalid")
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "core.autocrlf", "false")
        self.base_commit = self.commit(initial_files, "base")
        if origin:
            self.git("update-ref", "refs/remotes/origin/main", self.base_commit)

    def close(self) -> None:
        self._tmp.cleanup()

    def git(self, *args: str) -> str:
        assert GIT is not None
        env = os.environ.copy()
        env["GIT_OPTIONAL_LOCKS"] = "0"
        proc = subprocess.run(
            [GIT, *args], cwd=self.root, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            encoding="utf-8", errors="replace", check=False,
        )
        if proc.returncode != 0:
            raise AssertionError(
                f"git {' '.join(args)} failed ({proc.returncode}): {proc.stdout}\n{proc.stderr}"
            )
        return proc.stdout.strip()

    def path(self, relative: str) -> Path:
        return self.root / relative

    def write(self, relative: str, content: str) -> None:
        target = self.path(relative)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content.encode("utf-8"))

    def remove(self, relative: str) -> None:
        self.path(relative).unlink()

    def commit(self, files: dict[str, str] | None = None, message: str = "change") -> str:
        for relative, content in (files or {}).items():
            self.write(relative, content)
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def run_gate(self, *args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            cwd=self.root, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            encoding="utf-8", errors="replace", check=False, timeout=90,
        )


class FmtLogicTests(unittest.TestCase):
    """Pure line-range and attribution logic, no subprocesses."""

    def test_split_logical_lines_keeps_terminators_and_missing_eol(self) -> None:
        self.assertEqual(qg.split_logical_lines(""), [])
        self.assertEqual(qg.split_logical_lines("a\r\nb\rc\n"), ["a\n", "b\n", "c\n"])
        self.assertEqual(qg.split_logical_lines("a\n\n"), ["a\n", "\n"])
        self.assertEqual(qg.split_logical_lines("a"), ["a"])

    def test_parse_new_line_ranges_from_u0_hunks(self) -> None:
        diff = "\n".join([
            "diff --git a/x.rs b/x.rs",
            "@@ -7,0 +8,4 @@ fn context_is_ignored()",
            "+one",
            "@@ -20,2 +24 @@ fn omitted_count_means_one",
            "@@ -30,3 +31,0 @@",
            "@@ -40 +42,2 @@",
            "@@@ -1,2 -1,2 +1,3 @@@ combined diff is not a two-way hunk",
        ])
        self.assertEqual(qg.parse_new_line_ranges(diff), [(8, 11), (24, 24), (42, 43)])
        self.assertEqual(qg.parse_new_line_ranges(""), [])

    def test_rustfmt_debt_charges_replaced_lines_and_handles_edges(self) -> None:
        self.assertEqual(
            qg.rustfmt_line_debt("fn main(){let x=1;}\n", "fn main() {\n    let x = 1;\n}\n"),
            [(1, 1)],
        )
        # CRLF -> LF is normalisation, not debt.
        self.assertEqual(qg.rustfmt_line_debt("fn a() {}\r\n", "fn a() {}\n"), [])
        # rustfmt adds the final newline: original line 1 is debt.
        self.assertEqual(qg.rustfmt_line_debt("fn main() {}", "fn main() {}\n"), [(1, 1)])
        self.assertEqual(qg.rustfmt_line_debt("", ""), [])

    def test_rustfmt_pure_insertion_is_charged_to_both_neighbours(self) -> None:
        # Conservative heuristic: an inserted blank line has no original line
        # index, so both the line before and the line after are charged.
        self.assertEqual(
            qg.rustfmt_line_debt("fn a() {}\nfn b() {}\n", "fn a() {}\n\nfn b() {}\n"),
            [(1, 2)],
        )
        # Insertion before original line 1 charges line 1 only.
        self.assertEqual(qg.rustfmt_line_debt("a\n", "x\na\n"), [(1, 1)])

    def test_range_intersection_is_inclusive_and_coalesced(self) -> None:
        self.assertEqual(qg.intersect_line_ranges([(1, 5), (8, 9)], [(4, 8), (10, 12)]), [(4, 5), (8, 8)])
        self.assertEqual(qg.expand_line_ranges([(3, 4), (4, 5), (8, 8)]), [3, 4, 5, 8])
        self.assertEqual(qg.count_range_lines([(3, 4), (8, 8)]), 3)


@unittest.skipUnless(GIT and RUSTFMT, "fmt CLI tests require git and real rustfmt")
class FmtGateCLITests(unittest.TestCase):
    """End-to-end fmt ratchet scenarios in temporary git repositories."""

    def make_repo(self, files: dict[str, str], **kwargs: object) -> TempGitRepo:
        repo = TempGitRepo(files, **kwargs)
        self.addCleanup(repo.close)
        return repo

    def load_report(self, repo: TempGitRepo, relative: str = "report.json") -> dict:
        return json.loads(repo.path(relative).read_text(encoding="utf-8"))

    def test_dirty_legacy_file_with_clean_new_lines_passes(self) -> None:
        repo = self.make_repo({"kernel/src/debt.rs": DIRTY_LEGACY})
        repo.commit({"kernel/src/debt.rs": DIRTY_LEGACY + CLEAN_APPEND}, "append formatted function")
        before = repo.path("kernel/src/debt.rs").read_bytes()
        proc = repo.run_gate("fmt", "--json", "report.json")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(repo.path("kernel/src/debt.rs").read_bytes(), before, "fmt gate must never rewrite files")
        report = self.load_report(repo)
        self.assertTrue(report["ok"])
        self.assertEqual(report["gate"], "fmt")
        self.assertEqual(report["exit_code"], 0)
        self.assertEqual(report["mode"], "changes")
        self.assertEqual(report["base"], "origin/main")
        self.assertEqual(report["merge_base"], repo.base_commit)
        self.assertEqual(report["violations"], [])
        self.assertEqual(report["summary"], {
            "files_checked": 1,
            "files_with_new_debt": 0,
            "lines_in_scope": 4,
            "fmt_changed_lines": 1,
            "new_debt_lines": 0,
            "preexisting_debt_lines": 1,
        })
        entry = report["files"][0]
        self.assertEqual(entry["path"], "kernel/src/debt.rs")
        self.assertEqual(entry["change"], "modified")
        self.assertEqual(entry["scope_ranges"], [[8, 11]])
        self.assertEqual(entry["debt_lines"], [2])
        self.assertEqual(entry["violating_lines"], [])
        self.assertEqual(entry["preexisting_debt_lines"], [2])
        self.assertIn("fmt gate: PASS", proc.stdout)
        self.assertIn("kernel/src/debt.rs:2", proc.stdout)  # informational only
        self.assertNotIn("FAIL", proc.stdout)

    def test_dirty_legacy_file_with_unformatted_new_line_fails(self) -> None:
        repo = self.make_repo({"kernel/src/debt.rs": DIRTY_LEGACY})
        repo.commit({"kernel/src/debt.rs": DIRTY_LEGACY + DIRTY_APPEND}, "append unformatted function")
        proc = repo.run_gate("fmt", "--json", "report.json")
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        report = self.load_report(repo)
        self.assertFalse(report["ok"])
        self.assertEqual(report["exit_code"], 1)
        self.assertEqual(report["violations"], [{"file": "kernel/src/debt.rs", "line": 9}])
        self.assertEqual(report["summary"], {
            "files_checked": 1,
            "files_with_new_debt": 1,
            "lines_in_scope": 2,
            "fmt_changed_lines": 2,
            "new_debt_lines": 1,
            "preexisting_debt_lines": 1,
        })
        entry = report["files"][0]
        self.assertEqual(entry["scope_ranges"], [[8, 9]])
        self.assertEqual(entry["debt_lines"], [2, 9])
        self.assertEqual(entry["violating_lines"], [9])
        self.assertEqual(entry["preexisting_debt_lines"], [2])
        self.assertIn("fmt gate: FAIL", proc.stdout)
        self.assertIn("kernel/src/debt.rs:9", proc.stdout)
        self.assertIn("Pre-existing formatting debt outside the gate (1 untouched line(s)", proc.stdout)

    def test_new_unformatted_file_fails(self) -> None:
        repo = self.make_repo({"README.md": "base\n"})
        repo.commit({"kernel/src/new_dirty.rs": NEW_DIRTY}, "add new dirty Rust file")
        proc = repo.run_gate("fmt", "--json", "report.json")
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        report = self.load_report(repo)
        self.assertEqual(report["violations"], [{"file": "kernel/src/new_dirty.rs", "line": 1}])
        entry = report["files"][0]
        self.assertEqual(entry["change"], "new")
        self.assertEqual(entry["scope_ranges"], [[1, 1]])
        self.assertEqual(entry["debt_lines"], [1])
        self.assertEqual(entry["violating_lines"], [1])
        self.assertEqual(entry["preexisting_debt_lines"], [])
        self.assertIn("kernel/src/new_dirty.rs:1", proc.stdout)

    def test_new_clean_file_passes(self) -> None:
        repo = self.make_repo({"README.md": "base\n"})
        repo.commit({"kernel/src/new_clean.rs": NEW_CLEAN}, "add new clean Rust file")
        proc = repo.run_gate("fmt", "--json", "report.json")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        report = self.load_report(repo)
        self.assertEqual(report["violations"], [])
        self.assertEqual(report["summary"]["files_checked"], 1)
        self.assertEqual(report["summary"]["new_debt_lines"], 0)
        self.assertEqual(report["summary"]["lines_in_scope"], 3)
        entry = report["files"][0]
        self.assertEqual(entry["change"], "new")
        self.assertEqual(entry["scope_ranges"], [[1, 3]])
        self.assertEqual(entry["debt_lines"], [])
        self.assertEqual(entry["violating_lines"], [])
        self.assertIn("fmt gate: PASS", proc.stdout)

    def test_deleted_rust_and_dirty_non_rust_files_do_not_affect_gate(self) -> None:
        repo = self.make_repo({
            "kernel/src/deleted_dirty.rs": NEW_DIRTY,
            "notes.txt": "base\n",
            "docs/readme.md": "base\n",
        })
        repo.remove("kernel/src/deleted_dirty.rs")
        repo.write("notes.txt", "base\nunformatted text   ")
        repo.write("docs/readme.md", "dirty markdown   \n")
        repo.commit(None, "delete dirty rust, dirty non-rust only")
        proc = repo.run_gate("fmt", "--json", "report.json")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        report = self.load_report(repo)
        self.assertEqual(report["files"], [])
        self.assertEqual(report["violations"], [])
        self.assertEqual(report["summary"]["files_checked"], 0)
        self.assertIn("nothing to check", proc.stdout)

    def test_untracked_new_rust_file_is_in_scope(self) -> None:
        repo = self.make_repo({"README.md": "base\n"})
        repo.write("kernel/src/untracked_dirty.rs", NEW_DIRTY)  # deliberately not git add
        proc = repo.run_gate("fmt", "--json", "report.json")
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        report = self.load_report(repo)
        self.assertEqual(report["files"][0]["path"], "kernel/src/untracked_dirty.rs")
        self.assertEqual(report["files"][0]["change"], "new")
        self.assertEqual(report["violations"], [{"file": "kernel/src/untracked_dirty.rs", "line": 1}])

    def test_base_ref_uses_merge_base_not_the_base_tip(self) -> None:
        repo = self.make_repo({"kernel/src/lib.rs": DIRTY_LEGACY})
        repo.git("checkout", "-q", "-b", "upstream")
        upstream_clean = DIRTY_LEGACY.replace("    let x=1;\n", "    let x = 1;\n")
        self.assertNotEqual(upstream_clean, DIRTY_LEGACY)
        upstream_tip = repo.commit({"kernel/src/lib.rs": upstream_clean}, "upstream cleans the old line")
        repo.git("checkout", "-q", "-b", "feature", repo.base_commit)
        feature_content = DIRTY_LEGACY + "\nfn feature() {\n    let y = 2;\n}\n"
        repo.commit({"kernel/src/lib.rs": feature_content}, "feature only appends clean code")
        self.assertNotEqual(upstream_tip, repo.base_commit)

        proc = repo.run_gate("fmt", "--base", "upstream", "--json", "report.json")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        report = self.load_report(repo)
        self.assertEqual(report["base"], "upstream")
        self.assertEqual(report["merge_base"], repo.base_commit)
        entry = report["files"][0]
        # Compared with merge-base, the legacy dirty line 2 is unchanged debt.
        # A plain diff against the upstream tip would wrongly blame line 2.
        self.assertEqual(entry["scope_ranges"], [[8, 11]])
        self.assertEqual(entry["debt_lines"], [2])
        self.assertEqual(entry["violating_lines"], [])
        self.assertEqual(entry["preexisting_debt_lines"], [2])

    def test_invalid_base_ref_is_exit_2_tool_error(self) -> None:
        repo = self.make_repo({"README.md": "base\n"})
        proc = repo.run_gate("fmt", "--base", "refs/heads/does-not-exist")
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
        self.assertIn("error:", proc.stderr)
        self.assertIn("does-not-exist", proc.stderr)
        self.assertIn("merge-base", proc.stderr)
        self.assertEqual(proc.stdout, "")

    def test_all_mode_gates_legacy_debt_and_clean_tree_passes(self) -> None:
        dirty = self.make_repo({"kernel/src/legacy.rs": DIRTY_LEGACY})
        # --all is the future tightened mode: it ignores and does not resolve --base.
        proc = dirty.run_gate("fmt", "--all", "--base", "refs/heads/no-such-ref", "--json", "report.json")
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        report = self.load_report(dirty)
        self.assertEqual(report["mode"], "all")
        self.assertIsNone(report["base"])
        self.assertIsNone(report["merge_base"])
        self.assertEqual(report["violations"], [{"file": "kernel/src/legacy.rs", "line": 2}])
        self.assertEqual(report["summary"], {
            "files_checked": 1,
            "files_with_new_debt": 1,
            "lines_in_scope": 7,
            "fmt_changed_lines": 1,
            "new_debt_lines": 1,
            "preexisting_debt_lines": 0,
        })
        entry = report["files"][0]
        self.assertEqual(entry["change"], "all")
        self.assertEqual(entry["scope_ranges"], [[1, 7]])
        self.assertEqual(entry["violating_lines"], [2])
        self.assertIn("kernel/src/legacy.rs:2", proc.stdout)

        clean = self.make_repo({"kernel/src/clean.rs": NEW_CLEAN})
        proc = clean.run_gate("fmt", "--all", "--json", "report.json")
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        report = self.load_report(clean)
        self.assertTrue(report["ok"])
        self.assertEqual(report["summary"]["files_checked"], 1)
        self.assertEqual(report["summary"]["new_debt_lines"], 0)
        self.assertEqual(report["violations"], [])
        self.assertIn("fmt gate: PASS", proc.stdout)

    def test_rustfmt_parse_failure_is_exit_2_not_new_debt(self) -> None:
        repo = self.make_repo({"README.md": "base\n"})
        repo.commit({"kernel/src/broken.rs": "fn broken( {\n"}, "add invalid Rust source")
        proc = repo.run_gate("fmt")
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
        self.assertEqual(proc.stdout, "")
        self.assertIn("error:", proc.stderr)
        self.assertIn("rustfmt failed for kernel/src/broken.rs", proc.stderr)

    def test_missing_rustfmt_is_explicit_environment_error_exit_2(self) -> None:
        repo = self.make_repo({"README.md": "base\n"})
        with tempfile.TemporaryDirectory(prefix="qg-empty-path-") as empty_bin:
            env = os.environ.copy()
            env["PATH"] = empty_bin
            proc = repo.run_gate("fmt", env=env)
        self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
        self.assertEqual(proc.stdout, "")
        self.assertIn("error:", proc.stderr)
        self.assertIn("rustfmt", proc.stderr)
        self.assertIn("not found", proc.stderr.lower())


class ClippyLogicTests(unittest.TestCase):
    """Synthetic compiler-message JSON, path normalisation, baseline checks."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="qg-clippy-logic-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo = self.tmp / "repo"
        self.manifest = str(self.repo / "kernel" / "Cargo.toml")
        for relative in ("kernel/src/lib.rs", "kernel/src/other.rs"):
            target = self.repo / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(b"// placeholder for span path resolution\n")
        self.outside = self.tmp / "registry" / "src" / "dep" / "lib.rs"
        self.outside.parent.mkdir(parents=True, exist_ok=True)
        self.outside.write_bytes(b"// dependency source outside repo\n")

    def compiler_message(
        self,
        file_name: str,
        code: str | None,
        *,
        level: str = "warning",
        manifest: str | None = None,
        spans: list[dict] | None = None,
        reason: str = "compiler-message",
    ) -> dict:
        if spans is None:
            spans = [{"file_name": file_name, "is_primary": True, "line": 1, "column": 1}]
        return {
            "reason": reason,
            "manifest_path": self.manifest if manifest is None else manifest,
            "message": {
                "level": level,
                "message": "synthetic diagnostic",
                "code": None if code is None else {"code": code, "explanation": None},
                "spans": spans,
            },
        }

    def primary(self, file_name: str) -> dict:
        return {"file_name": file_name, "is_primary": True, "line": 3, "column": 1}

    def non_primary(self, file_name: str) -> dict:
        return {"file_name": file_name, "is_primary": False, "line": 1, "column": 1}

    def test_normalize_span_path_repo_package_and_external(self) -> None:
        repo = self.repo
        manifest = self.manifest
        lib = repo / "kernel" / "src" / "lib.rs"
        self.assertEqual(qg.normalize_span_path(str(lib), repo, manifest), "kernel/src/lib.rs")
        self.assertEqual(qg.normalize_span_path(lib.as_posix(), repo, manifest), "kernel/src/lib.rs")
        # Package-root-relative rustc name (workspace root is kernel/).
        self.assertEqual(qg.normalize_span_path("src/lib.rs", repo, manifest), "kernel/src/lib.rs")
        # Already repo-relative names stay repo-relative.
        self.assertEqual(qg.normalize_span_path("kernel/src/lib.rs", repo, manifest), "kernel/src/lib.rs")
        # Both slash directions work, including Windows-style relative names.
        self.assertEqual(qg.normalize_span_path("src\\lib.rs", repo, manifest), "kernel/src/lib.rs")
        self.assertEqual(qg.normalize_span_path("kernel\\src\\lib.rs", repo, manifest), "kernel/src/lib.rs")
        # A relative manifest path is resolved against the repo root as well.
        self.assertEqual(qg.normalize_span_path("src/lib.rs", repo, "kernel/Cargo.toml"), "kernel/src/lib.rs")
        self.assertEqual(qg.normalize_span_path("../kernel/src/lib.rs", repo, manifest), "kernel/src/lib.rs")

        # Absolute paths outside the repo are dependencies/toolchain: ignored.
        self.assertIsNone(qg.normalize_span_path(str(self.outside), repo, manifest))
        self.assertIsNone(qg.normalize_span_path(str(self.outside), repo, None))
        # Lexical escapes out of the repository are rejected.
        self.assertIsNone(qg.normalize_span_path("../../.cargo/registry/src/pkg/lib.rs", repo, manifest))
        self.assertIsNone(qg.normalize_span_path("../outside.rs", repo, None))
        # A diagnostic carrying an out-of-repo manifest is a dependency span,
        # so even a package-relative name must not be mapped into our repo.
        outside_manifest = str(self.outside.parent / "Cargo.toml")
        self.assertIsNone(qg.normalize_span_path("src/lib.rs", repo, outside_manifest))
        # Missing/non-string names are ignored rather than crashing.
        self.assertIsNone(qg.normalize_span_path("", repo, manifest))
        self.assertIsNone(qg.normalize_span_path(None, repo, manifest))
        self.assertIsNone(qg.normalize_span_path(repo, repo, manifest))  # directory, not a file

    def test_clippy_counts_primary_spans_codes_and_ignores_external(self) -> None:
        outside_str = str(self.outside)
        messages = [
            self.compiler_message("src/lib.rs", "clippy::needless_return"),
            self.compiler_message("src/lib.rs", "clippy::needless_return"),
            self.compiler_message("kernel/src/lib.rs", "clippy::needless_return"),
            self.compiler_message(str(self.repo / "kernel" / "src" / "other.rs"), "rustc::dead_code"),
            self.compiler_message("src/other.rs", None),
            self.compiler_message(
                "src/lib.rs", "clippy::unused_unit",
                spans=[self.non_primary(outside_str), self.primary("src/lib.rs")],
            ),
            self.compiler_message(outside_str, "clippy::needless_return"),  # external primary
            self.compiler_message("../../.cargo/registry/src/pkg/lib.rs", None),  # relative escape
            self.compiler_message("src/lib.rs", "rustc::dead_code", level="error"),
            self.compiler_message("src/lib.rs", "clippy::doc_markdown", level="note"),
            self.compiler_message("src/lib.rs", "clippy::bool_to_int_with_if", spans=[self.non_primary("src/lib.rs")]),
            self.compiler_message("src/lib.rs", "clippy::wrong_self_convention", spans=[]),
            self.compiler_message(outside_str, "clippy::redundant_clone"),  # external primary
            self.compiler_message(
                "src/lib.rs", "clippy::multiple_primary",
                spans=[self.primary("src/lib.rs"), self.primary("src/other.rs")],
            ),
            self.compiler_message("src/lib.rs", "clippy::needless_return", reason="compiler-artifact"),
            self.compiler_message("src/lib.rs", "clippy::needless_return", reason="build-script-executed"),
            self.compiler_message("kernel\\src\\other.rs", "clippy::collapsible_if"),
        ]
        raw = "\n".join(json.dumps(item) for item in messages)
        raw += "\n[1, 2]\n42\n{not json\n\n"
        counts, stats = qg.clippy_counts_from_json(raw, self.repo)
        self.assertEqual(counts, {
            "kernel/src/lib.rs|clippy::multiple_primary": 1,
            "kernel/src/lib.rs|clippy::needless_return": 3,
            "kernel/src/lib.rs|clippy::unused_unit": 1,
            "kernel/src/other.rs|clippy::collapsible_if": 1,
            "kernel/src/other.rs|rustc::dead_code": 1,
            "kernel/src/other.rs|rustc:uncoded": 1,
        })
        self.assertEqual(sum(counts.values()), 8)
        self.assertEqual(stats, {
            "warnings": 13,
            "counted": 8,
            "unattributed": 2,
            "ignored_non_repo": 3,
            "invalid_json_lines": 1,
        })

    def test_macro_expansion_falls_back_to_repo_call_site_once(self) -> None:
        rustc_macro = "/rustc/fake/library/core/src/macros/mod.rs"
        dependency = str(self.outside)

        def span(file_name: str, primary: bool = True, expansion: dict | None = None) -> dict:
            return {"file_name": file_name, "is_primary": primary, "expansion": expansion}

        def expansion(call_site: dict, macro_name: str = "assert_eq!") -> dict:
            return {
                "macro_decl_name": macro_name,
                "span": call_site,
                "def_site_span": span(rustc_macro, primary=False),
            }

        messages = [
            # The only primary span is inside a std macro definition, but its
            # expansion call site is repository test code: attribute to that code.
            self.compiler_message(
                rustc_macro, "clippy::cloned_ref_to_slice_refs",
                spans=[span(rustc_macro, expansion=expansion(span("tests\\host_program.rs", primary=False)))],
            ),
            # Primary spans can span two files: prefer the in-repo primary.
            self.compiler_message(
                rustc_macro, "clippy::manual_strip",
                spans=[span(rustc_macro), self.primary("src/other.rs")],
            ),
            # Nested macro: primary and first call site are external, the outer
            # invocation is in-repo, so the warning belongs to src/lib.rs.
            self.compiler_message(
                rustc_macro, "clippy::nested_macro_lint",
                spans=[span(rustc_macro, expansion=expansion(
                    span(dependency, primary=False, expansion=expansion(
                        span("src\\lib.rs", primary=False), macro_name="outer_macro!"
                    )),
                ))],
            ),
            # Wholly external primary + call site: dependency debt, ignored.
            self.compiler_message(
                rustc_macro, "clippy::needless_return",
                spans=[span(rustc_macro, expansion=expansion(span(dependency, primary=False)))],
            ),
        ]
        raw = "\n".join(json.dumps(item) for item in messages) + "\n"
        counts, stats = qg.clippy_counts_from_json(raw, self.repo)
        self.assertEqual(counts, {
            "kernel/src/lib.rs|clippy::nested_macro_lint": 1,
            "kernel/src/other.rs|clippy::manual_strip": 1,
            "kernel/tests/host_program.rs|clippy::cloned_ref_to_slice_refs": 1,
        })
        self.assertEqual(stats, {
            "warnings": 4,
            "counted": 3,
            "unattributed": 0,
            "ignored_non_repo": 1,
            "invalid_json_lines": 0,
        })

    def test_nonexistent_package_relative_std_macro_primary_follows_call_site(self) -> None:
        call_site_file = self.repo / "kernel" / "tests" / "host_program.rs"
        call_site_file.parent.mkdir(parents=True, exist_ok=True)
        call_site_file.write_bytes(b"// placeholder for macro invocation\n")
        std_macro = "library\\core\\src\\macros\\mod.rs"

        def span(file_name: str, primary: bool = True, expansion: dict | None = None) -> dict:
            return {
                "file_name": file_name, "is_primary": primary,
                "line": 1, "column": 1, "expansion": expansion,
            }

        def expansion(site: dict, macro_name: str = "assert_eq!") -> dict:
            return {
                "macro_decl_name": macro_name,
                "span": site,
                "def_site_span": span(std_macro, primary=False),
            }

        call_site = span("tests\\host_program.rs", primary=False)
        messages = [
            # Rust 1.99 reports the std macro definition package-relative. No
            # kernel/library/... file exists, so attribution must follow the
            # expansion call site instead of inventing a pseudo primary path.
            self.compiler_message(
                std_macro, "clippy::cloned_ref_to_slice_refs",
                spans=[span(std_macro, expansion=expansion(call_site))],
            ),
            self.compiler_message(
                std_macro, "clippy::cloned_ref_to_slice_refs",
                spans=[span(std_macro, expansion=expansion(call_site))],
            ),
            # A nested package-relative sysroot call site is not an existing
            # file either; keep following the expansion chain to repo code.
            self.compiler_message(
                std_macro, "clippy::manual_strip",
                spans=[span(std_macro, expansion=expansion(
                    span(std_macro, primary=False, expansion=expansion(call_site)),
                ))],
            ),
        ]
        raw = "\n".join(json.dumps(item) for item in messages) + "\n"
        counts, stats = qg.clippy_counts_from_json(raw, self.repo)
        self.assertEqual(counts, {
            "kernel/tests/host_program.rs|clippy::cloned_ref_to_slice_refs": 2,
            "kernel/tests/host_program.rs|clippy::manual_strip": 1,
        })
        self.assertNotIn("kernel/library/core/src/macros/mod.rs|clippy::cloned_ref_to_slice_refs", counts)
        self.assertEqual(stats, {
            "warnings": 3,
            "counted": 3,
            "unattributed": 0,
            "ignored_non_repo": 0,
            "invalid_json_lines": 0,
        })

    def test_existing_repo_primary_still_wins_over_expansion_call_site(self) -> None:
        call_site_file = self.repo / "kernel" / "tests" / "host_program.rs"
        call_site_file.parent.mkdir(parents=True, exist_ok=True)
        call_site_file.write_bytes(b"// placeholder for macro invocation\n")
        kernel2 = self.repo / "kernel2" / "src" / "lib.rs"
        kernel2.parent.mkdir(parents=True, exist_ok=True)
        kernel2.write_bytes(b"// a repository file whose name starts with kernel\n")

        def span(file_name: str, primary: bool = True, expansion: dict | None = None) -> dict:
            return {
                "file_name": file_name, "is_primary": primary,
                "line": 1, "column": 1, "expansion": expansion,
            }

        def expansion(site: dict) -> dict:
            return {
                "macro_decl_name": "assert_eq!",
                "span": site,
                "def_site_span": span("library\\core\\src\\macros\\mod.rs", primary=False),
            }

        existing_abs = str(self.repo / "kernel" / "src" / "lib.rs")
        messages = [
            # An existing package-relative primary file wins even when its
            # expansion call site points at another repository file.
            self.compiler_message(
                "tests\\host_program.rs", "clippy::needless_return",
                spans=[span("tests\\host_program.rs", expansion=expansion(span("src/other.rs", primary=False)))],
            ),
            self.compiler_message(
                "src/other.rs", "clippy::manual_strip",
                spans=[span("src/other.rs", expansion=expansion(span("src/lib.rs", primary=False)))],
            ),
            self.compiler_message(
                existing_abs, "clippy::collapsible_if",
                spans=[span(existing_abs, expansion=expansion(span("src/other.rs", primary=False)))],
            ),
            # kernel2/ must not be mistaken for the kernel/ package prefix; the
            # existing repo-root file is the primary attribution.
            self.compiler_message(
                "kernel2\\src\\lib.rs", "clippy::needless_late_init",
                spans=[span("kernel2\\src\\lib.rs")],
            ),
            # When several primary spans exist, a real repo file wins over a
            # package-relative sysroot candidate that does not exist.
            self.compiler_message(
                "library\\core\\src\\macros\\mod.rs", "clippy::redundant_clone",
                spans=[span("library\\core\\src\\macros\\mod.rs"), span("src/lib.rs")],
            ),
        ]
        raw = "\n".join(json.dumps(item) for item in messages) + "\n"
        counts, stats = qg.clippy_counts_from_json(raw, self.repo)
        self.assertEqual(counts, {
            "kernel/tests/host_program.rs|clippy::needless_return": 1,
            "kernel/src/other.rs|clippy::manual_strip": 1,
            "kernel/src/lib.rs|clippy::collapsible_if": 1,
            "kernel2/src/lib.rs|clippy::needless_late_init": 1,
            "kernel/src/lib.rs|clippy::redundant_clone": 1,
        })
        self.assertEqual(stats, {
            "warnings": 5,
            "counted": 5,
            "unattributed": 0,
            "ignored_non_repo": 0,
            "invalid_json_lines": 0,
        })

    def test_external_primary_without_repo_call_site_is_not_attributed(self) -> None:
        def span(file_name: str, primary: bool = True, expansion: dict | None = None) -> dict:
            return {
                "file_name": file_name, "is_primary": primary,
                "line": 1, "column": 1, "expansion": expansion,
            }

        dependency = str(self.outside)

        def external_expansion() -> dict:
            return {
                "macro_decl_name": "assert_eq!",
                "span": span(dependency, primary=False),
                "def_site_span": span("library\\core\\src\\macros\\mod.rs", primary=False),
            }

        messages = [
            # A package-relative sysroot primary with no expansion must not
            # create the invented kernel/library/... key.
            self.compiler_message("library\\core\\src\\macros\\mod.rs", "clippy::cloned_ref_to_slice_refs"),
            # Its expansion call site is outside the repository: dependency debt.
            self.compiler_message(
                "library\\core\\src\\macros\\mod.rs", "clippy::needless_return",
                spans=[span("library\\core\\src\\macros\\mod.rs", expansion=external_expansion())],
            ),
            # A relative sysroot call-site chain that leads only to an external
            # file must not be attributed to an invented package path.
            self.compiler_message(
                "library\\core\\src\\macros\\mod.rs", "clippy::manual_strip",
                spans=[span(
                    "library\\core\\src\\macros\\mod.rs",
                    expansion={
                        "macro_decl_name": "assert_eq!",
                        "span": {
                            "file_name": "library\\core\\src\\macros\\mod.rs",
                            "is_primary": False, "line": 1, "column": 1,
                            "expansion": {
                                "macro_decl_name": "outer_macro!",
                                "span": span(dependency, primary=False),
                            },
                        },
                        "def_site_span": span("library\\core\\src\\macros\\mod.rs", primary=False),
                    },
                )],
            ),
            # Absolute and relative paths outside the repo stay external.
            self.compiler_message(dependency, "clippy::redundant_clone"),
            self.compiler_message("../../.cargo/registry/src/pkg/lib.rs", "clippy::redundant_clone"),
            self.compiler_message("../outside.rs", "clippy::redundant_clone"),
            # A missing file that merely starts with the package prefix is not
            # silently mapped into kernel/kernel2/...
            self.compiler_message("kernel2/src/lib.rs", "clippy::redundant_clone"),
        ]
        raw = "\n".join(json.dumps(item) for item in messages) + "\n"
        counts, stats = qg.clippy_counts_from_json(raw, self.repo)
        self.assertEqual(counts, {})
        self.assertEqual(stats, {
            "warnings": 7,
            "counted": 0,
            "unattributed": 0,
            "ignored_non_repo": 7,
            "invalid_json_lines": 0,
        })

    def test_normalize_span_path_existing_file_and_prefix_boundary(self) -> None:
        repo = self.repo
        manifest = self.manifest
        std_macro = "library\\core\\src\\macros\\mod.rs"
        # A package-relative sysroot candidate that exists nowhere is not a
        # valid primary span.
        self.assertIsNone(
            qg.normalize_span_path(std_macro, repo, manifest, require_existing_file=True)
        )
        # Once the candidate really exists in the package, it is a valid primary.
        sysroot_in_repo = repo / "kernel" / "library" / "core" / "src" / "macros" / "mod.rs"
        sysroot_in_repo.parent.mkdir(parents=True, exist_ok=True)
        sysroot_in_repo.write_bytes(b"// real file in the package\n")
        self.assertEqual(
            qg.normalize_span_path(std_macro, repo, manifest, require_existing_file=True),
            "kernel/library/core/src/macros/mod.rs",
        )
        # Windows/POSIX relative and absolute existing paths still resolve.
        lib = repo / "kernel" / "src" / "lib.rs"
        self.assertEqual(
            qg.normalize_span_path("kernel/src/lib.rs", repo, manifest, require_existing_file=True),
            "kernel/src/lib.rs",
        )
        self.assertEqual(
            qg.normalize_span_path("src\\lib.rs", repo, manifest, require_existing_file=True),
            "kernel/src/lib.rs",
        )
        self.assertEqual(
            qg.normalize_span_path(str(lib), repo, manifest, require_existing_file=True),
            "kernel/src/lib.rs",
        )
        self.assertEqual(
            qg.normalize_span_path(lib.as_posix(), repo, manifest, require_existing_file=True),
            "kernel/src/lib.rs",
        )
        # kernel2/ is a different directory: the existing repo file wins over
        # the missing kernel/kernel2/... package candidate.
        kernel2 = repo / "kernel2" / "src" / "lib.rs"
        kernel2.parent.mkdir(parents=True, exist_ok=True)
        kernel2.write_bytes(b"// different directory\n")
        self.assertEqual(
            qg.normalize_span_path("kernel2\\src\\lib.rs", repo, manifest, require_existing_file=True),
            "kernel2/src/lib.rs",
        )
        # Out-of-repo paths remain rejected in strict primary mode.
        self.assertIsNone(
            qg.normalize_span_path(str(self.outside), repo, manifest, require_existing_file=True)
        )
        self.assertIsNone(
            qg.normalize_span_path(
                "../../.cargo/registry/src/pkg/lib.rs", repo, manifest, require_existing_file=True
            )
        )
        # Missing package-relative files are rejected in strict primary mode.
        self.assertIsNone(
            qg.normalize_span_path("tests\\host_program.rs", repo, manifest, require_existing_file=True)
        )

    def test_compare_is_per_key_even_when_total_drops(self) -> None:
        baseline = {
            "kernel/src/lib.rs|clippy::needless_return": 2,
            "kernel/src/lib.rs|rustc::dead_code": 3,
            "kernel/src/gone.rs|rustc::unused_variables": 4,
        }
        current = {
            "kernel/src/lib.rs|clippy::needless_return": 3,
            "kernel/src/new.rs|clippy::manual_strip": 1,
        }
        self.assertLess(sum(current.values()), sum(baseline.values()))
        increases, decreases = qg.compare_clippy_counts(baseline, current)
        self.assertEqual(increases, [
            {
                "key": "kernel/src/lib.rs|clippy::needless_return",
                "path": "kernel/src/lib.rs",
                "code": "clippy::needless_return",
                "baseline": 2, "current": 3, "delta": 1,
            },
            {
                "key": "kernel/src/new.rs|clippy::manual_strip",
                "path": "kernel/src/new.rs",
                "code": "clippy::manual_strip",
                "baseline": 0, "current": 1, "delta": 1,
            },
        ])
        self.assertEqual(decreases, [
            {
                "key": "kernel/src/gone.rs|rustc::unused_variables",
                "path": "kernel/src/gone.rs",
                "code": "rustc::unused_variables",
                "baseline": 4, "current": 0, "delta": -4,
            },
            {
                "key": "kernel/src/lib.rs|rustc::dead_code",
                "path": "kernel/src/lib.rs",
                "code": "rustc::dead_code",
                "baseline": 3, "current": 0, "delta": -3,
            },
        ])
        self.assertEqual(qg.compare_clippy_counts(current, current), ([], []))

    def test_build_load_baseline_schema_and_validation(self) -> None:
        document = qg.build_clippy_baseline(
            {"b|clippy::x": 2, "a|clippy::x": 1, "z|rustc::dead_code": 0},
            "rustc 1.99.0 (fake 2026-01-01)",
            "cargo 1.99.0 (fake 2026-01-01)",
        )
        self.assertEqual(list(document), ["schema", "recorded_with", "total", "counts"])
        self.assertEqual(document["schema"], "hyperreactor-clippy-baseline-v1")
        self.assertEqual(document["recorded_with"], {
            "rustc": "rustc 1.99.0 (fake 2026-01-01)",
            "cargo": "cargo 1.99.0 (fake 2026-01-01)",
        })
        self.assertEqual(document["total"], 3)
        self.assertEqual(list(document["counts"].items()), [("a|clippy::x", 1), ("b|clippy::x", 2)])
        self.assertNotIn("z|rustc::dead_code", document["counts"])

        path = self.tmp / "baseline.json"
        qg._write_json_atomic(path, document)
        self.assertEqual(qg.load_clippy_baseline(path), document)
        self.assertTrue(path.read_bytes().endswith(b"\n"))

        missing = self.tmp / "absent.json"
        with self.assertRaisesRegex(qg.GateError, "not found.*--update-baseline"):
            qg.load_clippy_baseline(missing)

        bad_variants = [
            ("wrong schema", dict(document, schema="something-else")),
            ("wrong total", dict(document, total=99)),
            ("bool count", dict(document, counts={"a|clippy::x": True}, total=1)),
            ("negative count", dict(document, counts={"a|clippy::x": -1}, total=-1)),
            ("missing recorded_with", {k: v for k, v in document.items() if k != "recorded_with"}),
            ("recorded_with lacks cargo", dict(document, recorded_with={"rustc": "r"})),
            ("counts key lacks separator", dict(document, counts={"a": 1}, total=1)),
        ]
        for label, payload in bad_variants:
            with self.subTest(label=label):
                qg._write_json_atomic(path, payload)
                with self.assertRaises(qg.GateError):
                    qg.load_clippy_baseline(path)
        raw = self.tmp / "bad.json"
        raw.write_bytes(b"{not json")
        with self.assertRaisesRegex(qg.GateError, "invalid JSON"):
            qg.load_clippy_baseline(raw)


    def test_load_clippy_baseline_rejects_duplicate_keys_and_nonfinite_numbers(self) -> None:
        path = self.tmp / "duplicate-baseline.json"
        # Last-wins would keep total=2 and the second count=2, so this is the
        # exact fail-open duplicate shape the strict hook must reject.
        path.write_text(
            '{"schema":"hyperreactor-clippy-baseline-v1",'
            '"recorded_with":{"rustc":"rustc 1","cargo":"cargo 1"},'
            '"total":2,"counts":{"a|clippy::x":1,"a|clippy::x":2}}',
            encoding="utf-8",
        )
        with self.assertRaises(qg.GateError) as caught:
            qg.load_clippy_baseline(path)
        message = str(caught.exception)
        self.assertIn("duplicate JSON object key", message)
        self.assertIn("'a|clippy::x'", message)

        prefix = (
            '{"schema":"hyperreactor-clippy-baseline-v1",'
            '"recorded_with":{"rustc":"rustc 1","cargo":"cargo 1"},'
            '"counts":{},"total":'
        )
        nonfinite = self.tmp / "nonfinite-baseline.json"
        for literal in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(literal=literal):
                nonfinite.write_text(prefix + literal + "}", encoding="utf-8")
                with self.assertRaises(qg.GateError):
                    qg.load_clippy_baseline(nonfinite)


FAKE_RUSTC_SOURCE = "\n".join([
    "from pathlib import Path",
    "import sys",
    "state = Path(__file__).resolve().parent",
    "if sys.argv[1:] == [\"--version\"]:",
    "    sys.stdout.write((state / \"rustc_version.txt\").read_text(encoding=\"utf-8\"))",
    "else:",
    "    print(\"unexpected rustc arguments: \" + repr(sys.argv[1:]), file=sys.stderr)",
    "    raise SystemExit(3)",
]) + "\n"

FAKE_CARGO_SOURCE = "\n".join([
    "from pathlib import Path",
    "import json",
    "import os",
    "import sys",
    "state = Path(__file__).resolve().parent",
    "args = sys.argv[1:]",
    "if args == [\"--version\"]:",
    "    sys.stdout.write((state / \"cargo_version.txt\").read_text(encoding=\"utf-8\"))",
    "else:",
    "    (state / \"cargo_args.json\").write_text(json.dumps(args), encoding=\"utf-8\")",
    "    (state / \"cargo_cwd.txt\").write_text(os.getcwd(), encoding=\"utf-8\")",
    "    raw = (state / \"clippy_stdout.txt\").read_bytes()",
    "    sys.stdout.buffer.write(raw)",
    "    sys.stdout.buffer.flush()",
    "    sys.stderr.write((state / \"cargo_stderr.txt\").read_text(encoding=\"utf-8\"))",
    "    sys.stderr.flush()",
    "    code = int((state / \"cargo_exit.txt\").read_text(encoding=\"utf-8\").strip())",
    "    raise SystemExit(code)",
]) + "\n"

RUSTC_V1 = "rustc 1.99.0 (fake-aaaa 2026-01-01)"
CARGO_V1 = "cargo 1.99.0 (fake-aaaa 2026-01-01)"
RUSTC_V2 = "rustc 1.99.1 (fake-bbbb 2026-02-02)"
EXPECTED_CLIPPY_ARGS = [
    "clippy", "--locked", "--all-features", "--all-targets",
    "--manifest-path", "kernel/Cargo.toml", "--message-format=json",
]


class ClippyGateSubprocessTests(unittest.TestCase):
    """Real subprocess/capture/baseline I/O using fake cargo and rustc leaf scripts."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="qg-clippy-e2e-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo = self.tmp / "repo"
        (self.repo / "kernel" / "src").mkdir(parents=True)
        (self.repo / "kernel" / "src" / "lib.rs").write_bytes(b"fn lib_fn() {}\n")
        self.manifest = str(self.repo / "kernel" / "Cargo.toml")
        self.state = self.tmp / "state"
        self.state.mkdir()
        self.fake_cargo = self.state / "fake_cargo.py"
        self.fake_rustc = self.state / "fake_rustc.py"
        self.fake_cargo.write_bytes(FAKE_CARGO_SOURCE.encode("utf-8"))
        self.fake_rustc.write_bytes(FAKE_RUSTC_SOURCE.encode("utf-8"))
        self.cargo_prefix = [sys.executable, str(self.fake_cargo)]
        self.rustc_prefix = [sys.executable, str(self.fake_rustc)]
        self.baseline = self.state / "clippy-baseline.json"
        self.capture = self.state / "clippy-capture.jsonl"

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

    def warning_json(self, file_name: str, code: str | None) -> str:
        obj = {
            "reason": "compiler-message",
            "manifest_path": self.manifest,
            "message": {
                "level": "warning",
                "message": "synthetic warning",
                "code": None if code is None else {"code": code},
                "spans": [{"file_name": file_name, "is_primary": True, "line": 1}],
            },
        }
        return json.dumps(obj) + "\n"

    def run_gate(self, **kwargs: object) -> dict:
        return qg.run_clippy_gate(
            self.repo, self.baseline,
            cargo_prefix=self.cargo_prefix, rustc_prefix=self.rustc_prefix,
            **kwargs,
        )

    def test_clippy_gate_update_refresh_mismatch_and_decrease(self) -> None:
        needless = ("src/lib.rs", "clippy::needless_return")
        dead = ("src/lib.rs", "rustc::dead_code")
        key_needless = "kernel/src/lib.rs|clippy::needless_return"
        key_dead = "kernel/src/lib.rs|rustc::dead_code"
        raw1 = self.warning_json(*needless) + self.warning_json(*needless) + self.warning_json(*dead)
        counts1 = {key_needless: 2, key_dead: 1}
        self.write_state(raw1, rustc_version=RUSTC_V1, cargo_version=CARGO_V1)

        # 1) Explicit update runs clippy, records the exact schema, saves raw capture.
        r1 = self.run_gate(update_baseline=True, capture_path=self.capture)
        self.assertEqual(r1["exit_code"], 0)
        self.assertTrue(r1["ok"])
        self.assertTrue(r1["baseline_updated"])
        self.assertEqual(r1["total"], 3)
        self.assertEqual(r1["counts"], counts1)
        self.assertEqual(r1["diagnostic_stats"]["warnings"], 3)
        self.assertEqual(r1["diagnostic_stats"]["counted"], 3)
        expected_document = {
            "schema": "hyperreactor-clippy-baseline-v1",
            "recorded_with": {"rustc": RUSTC_V1, "cargo": CARGO_V1},
            "total": 3,
            "counts": counts1,
        }
        baseline_bytes = self.baseline.read_bytes()
        self.assertEqual(json.loads(baseline_bytes.decode("utf-8")), expected_document)
        self.assertEqual(self.capture.read_bytes(), raw1.encode("utf-8"))
        recorded_args = json.loads((self.state / "cargo_args.json").read_text(encoding="utf-8"))
        self.assertEqual(recorded_args, EXPECTED_CLIPPY_ARGS)
        recorded_cwd = Path((self.state / "cargo_cwd.txt").read_text(encoding="utf-8"))
        self.assertEqual(recorded_cwd.resolve(), self.repo.resolve())
        render1 = qg.render_clippy_report(r1)
        self.assertIn("baseline updated", render1)
        self.assertIn(RUSTC_V1, render1)

        # 2) Same warnings and toolchain pass without changing the baseline.
        r2 = self.run_gate(update_baseline=False)
        self.assertEqual(r2["exit_code"], 0)
        self.assertTrue(r2["ok"])
        self.assertFalse(r2["baseline_updated"])
        self.assertTrue(r2["rustc_matches"])
        self.assertTrue(r2["cargo_matches"])
        self.assertEqual(r2["increases"], [])
        self.assertEqual(r2["decreases"], [])
        self.assertEqual(r2["total"], 3)
        self.assertEqual(r2["baseline_total"], 3)
        self.assertEqual(self.baseline.read_bytes(), baseline_bytes)
        self.assertNotIn("WARNING: rustc differs", qg.render_clippy_report(r2))

        # 3) A different rustc blocks the gate. The recorded diagnostics remain
        #    untouched until an explicit, reviewed refresh.
        self.write_state(raw1, rustc_version=RUSTC_V2, cargo_version=CARGO_V1)
        r3 = self.run_gate(update_baseline=False)
        self.assertEqual(r3["exit_code"], qg.EXIT_TOOL_ERROR)
        self.assertFalse(r3["ok"])
        self.assertFalse(r3["rustc_matches"])
        self.assertTrue(r3["cargo_matches"])
        self.assertTrue(r3["toolchain_mismatch"])
        self.assertEqual(r3["recorded_with"]["rustc"], RUSTC_V2)
        self.assertEqual(r3["baseline_recorded_with"]["rustc"], RUSTC_V1)
        self.assertEqual(self.baseline.read_bytes(), baseline_bytes)
        render3 = qg.render_clippy_report(r3)
        self.assertIn("BLOCKED: rustc differs", render3)
        self.assertIn(RUSTC_V1, render3)
        self.assertIn(RUSTC_V2, render3)
        self.assertIn("--update-baseline", render3)
        self.assertIn("clippy gate: BLOCKED", render3)

        # Build metadata may differ between MSVC and MSYS2 for the same
        # release. Those strings remain visible in diagnostics, but the
        # release identity is comparable and must not block the gate.
        self.write_state(
            raw1,
            rustc_version="rustc 1.99.0 (b940084d7 2026-09-28)",
            cargo_version="cargo 1.99.0 (5f94df478 2026-08-27)",
        )
        r3_hosted = self.run_gate(update_baseline=False)
        self.assertEqual(r3_hosted["exit_code"], qg.EXIT_OK)
        self.assertTrue(r3_hosted["rustc_matches"])
        self.assertTrue(r3_hosted["cargo_matches"])
        self.assertFalse(r3_hosted["toolchain_mismatch"])

        # 4) A new warning under the mismatched toolchain remains blocked and
        #    leaves the baseline untouched until an explicit refresh.
        raw2 = raw1 + self.warning_json(*needless)  # same key: 2 -> 3
        self.write_state(raw2, rustc_version=RUSTC_V2, cargo_version=CARGO_V1)
        r4 = self.run_gate(update_baseline=False)
        self.assertEqual(r4["exit_code"], qg.EXIT_TOOL_ERROR)
        self.assertFalse(r4["ok"])
        self.assertFalse(r4["rustc_matches"])
        self.assertEqual(r4["total"], 4)
        self.assertEqual(r4["increases"], [
            {
                "key": key_needless, "path": "kernel/src/lib.rs",
                "code": "clippy::needless_return",
                "baseline": 2, "current": 3, "delta": 1,
            },
        ])
        self.assertEqual(r4["decreases"], [])
        self.assertEqual(self.baseline.read_bytes(), baseline_bytes)
        render4 = qg.render_clippy_report(r4)
        self.assertIn("BLOCKED: rustc differs", render4)
        self.assertIn("clippy gate: BLOCKED", render4)
        self.assertIn(f"{key_needless}: 2 -> 3 (+1)", render4)
        self.assertIn("Counts above the baseline", render4)

        # 5) Explicit refresh accepts current warnings and records current rustc.
        r5 = self.run_gate(update_baseline=True)
        self.assertEqual(r5["exit_code"], 0)
        self.assertTrue(r5["baseline_updated"])
        refreshed = json.loads(self.baseline.read_bytes().decode("utf-8"))
        self.assertEqual(refreshed["recorded_with"], {"rustc": RUSTC_V2, "cargo": CARGO_V1})
        self.assertEqual(refreshed["total"], 4)
        self.assertEqual(refreshed["counts"], {key_needless: 3, key_dead: 1})

        # 6) Fewer warnings pass and are explicitly reported as reduced debt.
        raw3 = self.warning_json(*needless)
        self.write_state(raw3, rustc_version=RUSTC_V2, cargo_version=CARGO_V1)
        r6 = self.run_gate(update_baseline=False)
        self.assertEqual(r6["exit_code"], 0)
        self.assertTrue(r6["ok"])
        self.assertTrue(r6["rustc_matches"])
        self.assertEqual(r6["total"], 1)
        self.assertEqual(r6["baseline_total"], 4)
        self.assertEqual(r6["increases"], [])
        self.assertEqual(r6["decreases"], [
            {
                "key": key_needless, "path": "kernel/src/lib.rs",
                "code": "clippy::needless_return",
                "baseline": 3, "current": 1, "delta": -2,
            },
            {
                "key": key_dead, "path": "kernel/src/lib.rs",
                "code": "rustc::dead_code",
                "baseline": 1, "current": 0, "delta": -1,
            },
        ])
        render6 = qg.render_clippy_report(r6)
        self.assertIn("clippy gate: PASS", render6)
        self.assertIn("Counts below the baseline (debt reduced)", render6)
        self.assertIn(f"{key_needless}: 3 -> 1 (-2)", render6)
        self.assertIn(f"{key_dead}: 1 -> 0 (-1)", render6)

    def test_clippy_tool_failure_is_gate_error_and_preserves_baseline(self) -> None:
        document = qg.build_clippy_baseline(
            {"kernel/src/lib.rs|clippy::needless_return": 1}, RUSTC_V1, CARGO_V1
        )
        qg._write_json_atomic(self.baseline, document)
        before = self.baseline.read_bytes()
        self.write_state(
            "partial compiler output\n", exit_code=101,
            stderr="error: could not compile hyperreactor-kernel (lib) due to previous error\n",
        )
        with self.assertRaises(qg.GateError) as caught:
            self.run_gate(capture_path=self.capture)
        message = str(caught.exception)
        self.assertIn("cargo clippy failed with exit code 101", message)
        self.assertIn("no baseline comparison was made", message)
        self.assertIn("could not compile", message)
        self.assertEqual(self.baseline.read_bytes(), before)
        self.assertEqual(self.capture.read_bytes(), b"partial compiler output\n")

    def test_clippy_missing_baseline_is_precondition_error_not_auto_refresh(self) -> None:
        raw = self.warning_json("src/lib.rs", "clippy::needless_return")
        self.write_state(raw)
        missing = self.state / "absent-baseline.json"
        with self.assertRaises(qg.GateError) as caught:
            qg.run_clippy_gate(
                self.repo, missing,
                cargo_prefix=self.cargo_prefix, rustc_prefix=self.rustc_prefix,
            )
        self.assertIn("baseline not found", str(caught.exception))
        self.assertIn("--update-baseline", str(caught.exception))
        self.assertFalse(missing.exists(), "a check must never create or refresh the baseline")


if __name__ == "__main__":
    unittest.main()
