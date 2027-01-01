#!/usr/bin/env python3
"""Reusable, diff-aware quality gates for the HyperReactor Rust tree.

Ratchet principle
-----------------
The repository may contain legacy formatting or Clippy debt while the rules
are being paid down. This gate never asks a change to fix unrelated debt:

* fmt only gates lines that the change adds or edits (plus every line of a
  new file, and every line under --all once the tree is clean). Older dirty
  lines in the same file are reported as informational pre-existing debt.
* clippy compares the number of warnings for each (repo-relative file, lint
  code) pair with an explicitly recorded baseline. A lower total cannot hide
  a new warning in one file, and a different toolchain never silently
  refreshes the baseline.

Limits of fmt line attribution
-------------------------------
rustfmt is line-oriented but not line-preserving: it can join, split, insert,
or delete lines. Attribution is therefore a heuristic built from difflib:
replaced/deleted original lines are charged to that original line range. A
pure insertion has no original counterpart, so it is conservatively charged
to both adjacent original lines (or line 1 for an empty original). A clean
line at an insertion boundary can consequently be blamed even though its own
text is already formatted. Untouched legacy lines are never required to be
reformatted, but rustfmt is always run on the whole file because formatting is
context-sensitive. rustfmt normalises line endings; CRLF is not counted as
debt. A missing final newline is debt because rustfmt would add it.

Exit codes: 0 = pass, 1 = new debt found, 2 = tool/precondition error.
Only the Python standard library is used.
"""
from __future__ import annotations

import argparse
import difflib
import json
import os
import posixpath
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Iterable, Sequence

EXIT_OK = 0
EXIT_NEW_DEBT = 1
EXIT_TOOL_ERROR = 2

REPORT_SCHEMA = "hyperreactor-quality-gate-v1"
CLIPPY_BASELINE_SCHEMA = "hyperreactor-clippy-baseline-v1"
DEFAULT_BASE = "origin/main"
DEFAULT_CLIPPY_BASELINE = "scripts/ci/clippy-baseline.json"
UNCODED_LINT = "rustc:uncoded"

# A single file is always passed to rustfmt. skip_children prevents rustfmt
# from following mod declarations and emitting sibling files as well.
RUSTFMT_ARGS = [
    "--edition", "2024",
    "--emit", "stdout",
    "--config", "skip_children=true",
    "--color", "never",
    "--quiet",
]

# This is the exact command required by the governance design. Cargo is run
# from the repository root. --locked keeps Cargo.lock untouched.
CLIPPY_ARGS = [
    "clippy",
    "--locked",
    "--all-features",
    "--all-targets",
    "--manifest-path", "kernel/Cargo.toml",
    "--message-format=json",
]

LineRange = tuple[int, int]  # 1-based, inclusive on both ends


class GateError(Exception):
    """A tool or precondition failure (exit code 2), not a debt finding."""


class _DuplicateJSONKeyError(ValueError):
    """Raised by the strict JSON loader when an object repeats a key."""

    def __init__(self, key: str):
        self.key = key
        super().__init__(f"duplicate JSON object key {key!r}")


def _object_pairs_without_duplicates(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    """json object_pairs_hook: reject duplicate keys instead of last-wins."""

    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise _DuplicateJSONKeyError(key)
        result[key] = value
    return result


# ---------------------------------------------------------------------------
# Small shared helpers
# ---------------------------------------------------------------------------

def _normalize_newlines(text: str) -> str:
    return text.replace("\r\n", "\n").replace("\r", "\n")


def split_logical_lines(text: str) -> list[str]:
    """Split text into lines, keeping each terminator for exact comparison.

    CRLF is normalised to LF before splitting. A missing final newline is kept
    as a line without "\n", so rustfmt adding it shows up as a change.
    """
    normalized = _normalize_newlines(text)
    if not normalized:
        return []
    parts = normalized.split("\n")
    lines = [part + "\n" for part in parts[:-1]]
    if parts[-1] != "":
        lines.append(parts[-1])
    return lines


def merge_line_ranges(ranges: Iterable[LineRange]) -> list[LineRange]:
    """Sort and coalesce inclusive line ranges, merging adjacent ranges too."""
    merged: list[LineRange] = []
    for start, end in sorted(r for r in ranges if r[0] <= r[1]):
        if merged and start <= merged[-1][1] + 1:
            if end > merged[-1][1]:
                merged[-1] = (merged[-1][0], end)
        else:
            merged.append((start, end))
    return merged


def expand_line_ranges(ranges: Iterable[LineRange]) -> list[int]:
    return [line for start, end in merge_line_ranges(ranges) for line in range(start, end + 1)]


def count_range_lines(ranges: Iterable[LineRange]) -> int:
    return sum(end - start + 1 for start, end in ranges if start <= end)


def intersect_line_ranges(left: Iterable[LineRange], right: Iterable[LineRange]) -> list[LineRange]:
    """Intersect two sets of inclusive ranges without expanding them to sets."""
    a = merge_line_ranges(left)
    b = merge_line_ranges(right)
    result: list[LineRange] = []
    i = 0
    j = 0
    while i < len(a) and j < len(b):
        start = max(a[i][0], b[j][0])
        end = min(a[i][1], b[j][1])
        if start <= end:
            result.append((start, end))
        if a[i][1] < b[j][1]:
            i += 1
        elif b[j][1] < a[i][1]:
            j += 1
        else:
            i += 1
            j += 1
    return merge_line_ranges(result)


def _decode(data: bytes) -> str:
    return data.decode("utf-8", errors="replace")


def _tail_text(text: str, max_lines: int = 24, max_chars: int = 5000) -> str:
    lines = text.strip().splitlines()
    if len(lines) > max_lines:
        lines = lines[-max_lines:]
    return "\n".join(lines).strip()[-max_chars:]


def _run_process(cmd: Sequence[str], cwd: Path, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[bytes]:
    try:
        return subprocess.run(
            list(cmd),
            cwd=str(cwd),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
    except FileNotFoundError as exc:
        raise GateError(f"executable not found: {cmd[0]}") from exc
    except OSError as exc:
        raise GateError(f"failed to start {cmd[0]}: {exc}") from exc


def _display_path(path: Path, repo_root: Path) -> str:
    resolved = Path(path).resolve()
    try:
        return resolved.relative_to(repo_root).as_posix()
    except ValueError:
        return resolved.as_posix()


def _write_bytes_atomic(path: Path, data: bytes) -> None:
    """Write via a sibling temporary file, then replace, to avoid torn files."""
    path = Path(path).expanduser()
    tmp_name: str | None = None
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        os.replace(tmp_name, path)
        tmp_name = None
    except OSError as exc:
        raise GateError(f"cannot write {path}: {exc}") from exc
    finally:
        if tmp_name is not None:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass


def _write_json_atomic(path: Path, payload: Any) -> None:
    text = json.dumps(payload, ensure_ascii=False, indent=2) + "\n"
    _write_bytes_atomic(path, text.encode("utf-8"))


# ---------------------------------------------------------------------------
# fmt gate: pure diff attribution
# ---------------------------------------------------------------------------

_HUNK_HEADER = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")


def parse_new_line_ranges(diff_text: str) -> list[LineRange]:
    """Return new-file line ranges touched by a git diff produced with -U0.

    Only hunk headers matter. Context lines are absent with -U0, so each new
    range is exactly the added/modified lines of that hunk. A range with zero
    new lines is a pure deletion and contributes nothing to the scope.
    """
    ranges: list[LineRange] = []
    for line in _normalize_newlines(diff_text).split("\n"):
        match = _HUNK_HEADER.match(line)
        if match is None:
            continue
        start = int(match.group(1))
        count = 1 if match.group(2) is None else int(match.group(2))
        if start > 0 and count > 0:
            ranges.append((start, start + count - 1))
    return merge_line_ranges(ranges)


def rustfmt_line_debt(original_text: str, formatted_text: str) -> list[LineRange]:
    """Original 1-based line ranges that rustfmt would change.

    replace/delete opcodes map directly to original lines. For a pure insert
    (formatted output gains lines with no original counterpart), difflib gives
    no original index range; we charge both neighbouring original lines. That
    conservative choice keeps --all and new-file checks complete, at the cost of
    occasionally blaming a clean line at an insertion boundary.
    """
    original = split_logical_lines(original_text)
    formatted = split_logical_lines(formatted_text)
    matcher = difflib.SequenceMatcher(None, original, formatted, autojunk=False)
    touched: list[LineRange] = []
    for tag, i1, i2, _j1, _j2 in matcher.get_opcodes():
        if tag == "equal":
            continue
        if tag in ("replace", "delete"):
            if i1 < i2:
                touched.append((i1 + 1, i2))
        elif tag == "insert":
            if not original:
                # Defensive: formatted output appeared from an empty original.
                touched.append((1, 1))
            else:
                if i1 >= 1:
                    touched.append((i1, i1))  # original line before the insertion
                if i1 < len(original):
                    touched.append((i1 + 1, i1 + 1))  # original line after it
    return merge_line_ranges(touched)


# ---------------------------------------------------------------------------
# fmt gate: git and rustfmt process integration
# ---------------------------------------------------------------------------

def _git_invoke(repo_root: Path, args: Sequence[str], *, literal_pathspecs: bool = False) -> subprocess.CompletedProcess[bytes]:
    env = os.environ.copy()
    env["GIT_OPTIONAL_LOCKS"] = "0"  # read-only gate must not refresh/write the index
    if literal_pathspecs:
        env["GIT_LITERAL_PATHSPECS"] = "1"  # a filename such as ':(top)x.rs' is literal
    cmd = ["git", "--no-optional-locks", "-c", "core.quotePath=false", *args]
    return _run_process(cmd, repo_root, env=env)


def _git_checked(repo_root: Path, args: Sequence[str], *, literal_pathspecs: bool = False) -> subprocess.CompletedProcess[bytes]:
    result = _git_invoke(repo_root, args, literal_pathspecs=literal_pathspecs)
    if result.returncode != 0:
        detail = _tail_text(_decode(result.stderr))
        suffix = f": {detail}" if detail else ""
        raise GateError(f"git {' '.join(args)} failed (exit {result.returncode}){suffix}")
    return result


def discover_repo_root(cwd: Path | None = None) -> Path:
    """Return the work-tree root (not the Git common dir) for the current repo."""
    start = Path.cwd() if cwd is None else Path(cwd)
    result = _run_process(["git", "--no-optional-locks", "rev-parse", "--show-toplevel"], start)
    if result.returncode != 0:
        detail = _tail_text(_decode(result.stderr))
        suffix = f": {detail}" if detail else ""
        raise GateError(f"not inside a git work tree (git rev-parse --show-toplevel failed){suffix}")
    text = os.fsdecode(result.stdout).strip()
    if not text:
        raise GateError("git rev-parse --show-toplevel returned an empty path")
    return Path(text).resolve()


def find_merge_base(repo_root: Path, base: str) -> str:
    """Resolve the fork point of base and HEAD; the gate compares from there.

    This is what keeps a stale local branch from blaming (or hiding) changes
    that only exist on the base side since the branch was cut.
    """
    if not isinstance(base, str) or not base.strip() or base.lstrip().startswith("-"):
        raise GateError(f"invalid --base ref: {base!r}")
    result = _git_invoke(repo_root, ["merge-base", base, "HEAD"])
    if result.returncode != 0:
        detail = _tail_text(_decode(result.stderr))
        suffix = f": {detail}" if detail else ""
        raise GateError(f"cannot determine merge-base for --base {base!r} and HEAD; ensure the ref exists and shares history{suffix}")
    lines = os.fsdecode(result.stdout).strip().splitlines()
    if not lines:
        raise GateError(f"git merge-base returned no commit for --base {base!r} and HEAD")
    return lines[0].strip()


def _parse_name_status_z(raw: bytes) -> dict[str, str]:
    """Parse git diff --name-status -z into {path: status-letter}."""
    if not raw:
        return {}
    parts = raw.split(b"\0")
    if parts and parts[-1] == b"":
        parts.pop()
    statuses: dict[str, str] = {}
    index = 0
    while index < len(parts):
        status = parts[index].decode("ascii", errors="replace")
        code = status[:1]
        if code in ("R", "C"):
            # Not expected with --no-renames, but -z gives two paths for R/C.
            if index + 2 >= len(parts):
                raise GateError("unexpected git diff --name-status -z output")
            statuses[os.fsdecode(parts[index + 2])] = code
            index += 3
        else:
            if index + 1 >= len(parts):
                raise GateError("unexpected git diff --name-status -z output")
            statuses[os.fsdecode(parts[index + 1])] = code
            index += 2
    return statuses


def collect_fmt_targets(
    repo_root: Path, base: str, all_mode: bool
) -> tuple[list[tuple[str, str, list[LineRange] | None]], str | None]:
    """Collect .rs files in scope with their in-scope line ranges.

    Returns (targets, merge_base). Each target is (relative_path, change,
    ranges), where change is 'new' | 'modified' | 'all' and ranges is None
    for new/all files (all their lines are in scope).

    Changes are measured from merge-base(base, HEAD) to the working tree, so
    both committed branch changes and local edits are covered. Deletions are
    excluded. --no-renames deliberately treats a renamed path as a new file:
    moving legacy debt to a new path must not launder it. Non-ignored untracked
    .rs files are new files too, even before git add.
    """
    if all_mode:
        raw = _git_checked(
            repo_root,
            ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--"],
        ).stdout
        paths = sorted({os.fsdecode(item) for item in raw.split(b"\0") if item})
        targets: list[tuple[str, str, list[LineRange] | None]] = []
        for relative in paths:
            if not relative.endswith(".rs"):
                continue
            if not (repo_root / relative).is_file():
                continue
            targets.append((relative, "all", None))
        return targets, None

    merge_base = find_merge_base(repo_root, base)
    raw_status = _git_checked(
        repo_root,
        ["diff", "--name-status", "-z", "--no-renames", "--diff-filter=ACMR", merge_base, "--"],
    ).stdout
    statuses = _parse_name_status_z(raw_status)
    raw_untracked = _git_checked(
        repo_root, ["ls-files", "-z", "--others", "--exclude-standard", "--"]
    ).stdout
    untracked = {os.fsdecode(item) for item in raw_untracked.split(b"\0") if item}
    targets = []
    for relative in sorted(set(statuses) | untracked):
        if not relative.endswith(".rs"):
            continue
        full_path = repo_root / relative
        if not full_path.is_file():
            continue  # deleted in the working tree, or not a regular file
        status = statuses.get(relative)
        if status is None or status in ("A", "C", "R"):
            # status None: untracked file, which git diff does not mention.
            targets.append((relative, "new", None))
        elif status == "M":
            diff_raw = _git_checked(
                repo_root,
                [
                    "diff", "--unified=0", "--no-renames", "--no-color",
                    "--no-ext-diff", "--no-textconv", merge_base, "--", relative,
                ],
                literal_pathspecs=True,
            ).stdout
            targets.append((relative, "modified", parse_new_line_ranges(_decode(diff_raw))))
        else:
            # Unknown status should not occur with --no-renames/ACMR; be strict.
            raise GateError(f"unexpected git status {status!r} for {relative}")
    return targets, merge_base


def _read_source(path: Path, relative: str) -> str:
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise GateError(f"cannot read {relative}: {exc}") from exc
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise GateError(f"{relative} is not valid UTF-8: {exc}") from exc


def _rustfmt_stdout(path: Path, relative: str, repo_root: Path, executable: str) -> str:
    """Run rustfmt read-only (--emit stdout); the source file is never rewritten."""
    cmd = [executable, *RUSTFMT_ARGS, str(path)]
    result = _run_process(cmd, repo_root)
    if result.returncode != 0:
        detail = _tail_text(_decode(result.stderr)) or _tail_text(_decode(result.stdout))
        suffix = f": {detail}" if detail else ""
        raise GateError(f"rustfmt failed for {relative} (exit {result.returncode}){suffix}")
    try:
        return result.stdout.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise GateError(f"rustfmt produced non-UTF-8 output for {relative}: {exc}") from exc


def run_fmt_gate(
    repo_root: Path,
    *,
    base: str = DEFAULT_BASE,
    all_mode: bool = False,
    rustfmt_executable: str | None = None,
) -> dict[str, Any]:
    """Run the formatting ratchet and return a JSON-serialisable report."""
    repo_root = Path(repo_root).resolve()
    executable = rustfmt_executable or shutil.which("rustfmt")
    if not executable:
        raise GateError(
            "rustfmt executable not found on PATH; install rustfmt with Rust edition 2024 support"
        )
    targets, merge_base = collect_fmt_targets(repo_root, base, all_mode)
    entries: list[dict[str, Any]] = []
    total_scope = 0
    total_debt = 0
    total_new = 0
    total_preexisting = 0
    for relative, change, tracked_ranges in targets:
        full_path = repo_root / relative
        original = _read_source(full_path, relative)
        formatted = _rustfmt_stdout(full_path, relative, repo_root, executable)
        if change in ("new", "all"):
            line_count = len(split_logical_lines(original))
            in_scope: list[LineRange] = [(1, line_count)] if line_count else []
        else:
            in_scope = tracked_ranges or []
        debt_ranges = rustfmt_line_debt(original, formatted)
        violating_ranges = intersect_line_ranges(debt_ranges, in_scope)
        debt_lines = expand_line_ranges(debt_ranges)
        violating_lines = expand_line_ranges(violating_ranges)
        violating_set = set(violating_lines)
        preexisting_lines = [line for line in debt_lines if line not in violating_set]
        scope_count = count_range_lines(in_scope)
        entries.append({
            "path": relative,
            "change": change,
            "lines_in_scope": scope_count,
            "scope_ranges": [[start, end] for start, end in in_scope],
            "debt_lines": debt_lines,
            "violating_lines": violating_lines,
            "preexisting_debt_lines": preexisting_lines,
        })
        total_scope += scope_count
        total_debt += len(debt_lines)
        total_new += len(violating_lines)
        total_preexisting += len(preexisting_lines)
    violations = [
        {"file": entry["path"], "line": line}
        for entry in entries
        for line in entry["violating_lines"]
    ]
    exit_code = EXIT_NEW_DEBT if violations else EXIT_OK
    return {
        "schema": REPORT_SCHEMA,
        "gate": "fmt",
        "ok": exit_code == EXIT_OK,
        "exit_code": exit_code,
        "mode": "all" if all_mode else "changes",
        "base": None if all_mode else base,
        "merge_base": merge_base,
        "summary": {
            "files_checked": len(entries),
            "files_with_new_debt": sum(1 for entry in entries if entry["violating_lines"]),
            "lines_in_scope": total_scope,
            "fmt_changed_lines": total_debt,
            "new_debt_lines": total_new,
            "preexisting_debt_lines": total_preexisting,
        },
        "files": entries,
        "violations": violations,
    }


# ---------------------------------------------------------------------------
# clippy gate: pure diagnostic parsing, path normalisation, comparison
# ---------------------------------------------------------------------------

def _inside_repo(candidate: Path, root: Path, *, require_file: bool = False) -> str | None:
    try:
        resolved = candidate.resolve(strict=False)
    except (OSError, RuntimeError):
        return None
    if resolved == root:
        return None
    try:
        relative = resolved.relative_to(root).as_posix()
    except ValueError:
        return None
    if require_file and not resolved.is_file():
        return None
    return relative


def normalize_span_path(
    file_name: object,
    repo_root: Path,
    manifest_path: object = None,
    *,
    require_existing_file: bool = False,
) -> str | None:
    """Map a rustc span path to a repo-relative POSIX path, or None if external.

    Cargo JSON file names are not always repository-relative. Depending on the
    workspace layout rustc emits either workspace-root-relative paths such as
    'kernel/src/lib.rs', or package-root-relative paths such as 'src/lib.rs'.
    The compiler-message's manifest_path identifies the package directory. For
    a nested package (kernel/Cargo.toml):
      * a relative path that already starts with kernel/ is repo-relative;
      * otherwise it is package-relative, unless only the repo-root candidate
          exists on disk;
      * a manifest outside the repository means a dependency/toolchain span, so
        relative names are ignored.
    With require_existing_file (used for primary spans), a candidate is accepted
    only when it is an existing file. Cargo can report a package-relative
    sysroot path such as 'library/core/src/macros/mod.rs'; that must not become
    an invented 'kernel/library/...' primary span before expansion call sites
    have been considered. Call-site lookup keeps the default lenient mode.
    Absolute names are accepted exactly when they resolve inside the repository.
    Symlinks are resolved, and '..' cannot escape the repository.
    """
    if not isinstance(file_name, str):
        return None
    raw = file_name.strip()
    if not raw:
        return None
    root = Path(repo_root).resolve()
    candidate = Path(raw)
    if candidate.is_absolute():
        return _inside_repo(candidate, root, require_file=require_existing_file)

    relative_text = raw.replace("\\", "/")
    relative_path = Path(relative_text)
    repo_candidate = root / relative_path

    pkg_candidate: Path | None = None
    pkg_prefix = ""
    if isinstance(manifest_path, str) and manifest_path.strip():
        manifest = Path(manifest_path.strip())
        if not manifest.is_absolute():
            manifest = root / manifest
        try:
            pkg_dir = manifest.parent.resolve(strict=False)
        except (OSError, RuntimeError):
            pkg_dir = None
        if pkg_dir is not None:
            try:
                pkg_prefix = pkg_dir.relative_to(root).as_posix()
            except ValueError:
                # This diagnostic belongs to a package outside the repository.
                return None
            pkg_candidate = pkg_dir / relative_path

    if pkg_candidate is not None and pkg_prefix not in ("", "."):
        normalized = posixpath.normpath(relative_text)
        if normalized == pkg_prefix or normalized.startswith(pkg_prefix + "/"):
            return _inside_repo(repo_candidate, root, require_file=require_existing_file)
        pkg_result = _inside_repo(pkg_candidate, root, require_file=require_existing_file)
        if pkg_result is not None:
            if pkg_candidate.is_file():
                return pkg_result
            repo_result = _inside_repo(repo_candidate, root, require_file=require_existing_file)
            if repo_result is not None and repo_candidate.is_file():
                return repo_result
            return pkg_result
    return _inside_repo(repo_candidate, root, require_file=require_existing_file)


def _primary_spans(message: dict[str, Any]) -> list[dict[str, Any]]:
    spans = message.get("spans")
    if not isinstance(spans, list):
        return []
    return [span for span in spans if isinstance(span, dict) and span.get("is_primary") is True]


def _macro_call_site_in_repo(span: dict[str, Any], root: Path, manifest_path: object, depth: int = 0) -> str | None:
    """Follow expansion call sites outward until a macro invocation is in the repo.

    A lint raised inside a std/core macro (for example an assert_eq! argument)
    can have its only primary span in /rustc/.../library/core/... while the
    rendered diagnostic points at repository code. The expansion chain carries
    the invocation site, so use it only as a fallback attribution. def_site_span
    is deliberately not followed: that is macro definition code, not our debt.
    A normalized call site that is not an existing file is kept only as a last
    resort when the chain ends there. The chain is followed further first, and
    a continued chain that stays external does not fall back to the invented
    package-relative path.
    """
    if depth >= 32:  # defensive bound against malformed/cyclic JSON
        return None
    expansion = span.get("expansion")
    if not isinstance(expansion, dict):
        return None
    site = expansion.get("span")
    if not isinstance(site, dict):
        return None
    relative = normalize_span_path(site.get("file_name"), root, manifest_path)
    if relative is not None:
        if (root / relative).is_file():
            return relative
        nested = _macro_call_site_in_repo(site, root, manifest_path, depth + 1)
        if nested is not None:
            return nested
        site_expansion = site.get("expansion")
        if isinstance(site_expansion, dict) and isinstance(site_expansion.get("span"), dict):
            return None
        return relative
    return _macro_call_site_in_repo(site, root, manifest_path, depth + 1)


def resolve_primary_span_path(
    message: dict[str, Any], repo_root: Path, manifest_path: object = None
) -> tuple[bool, str | None]:
    """Return (has_primary_span, repo-relative path or None) for one warning.

    A diagnostic is counted once. Primary spans are tried in order for one that
    resolves to an existing repository file; only if none does, follow the
    primary spans' macro-expansion call sites. This keeps warnings caused by
    repo code inside standard macros while still ignoring warnings wholly in
    dependencies.
    """
    root = Path(repo_root).resolve()
    primaries = _primary_spans(message)
    if not primaries:
        return False, None
    for span in primaries:
        relative = normalize_span_path(
            span.get("file_name"), root, manifest_path, require_existing_file=True
        )
        if relative is not None:
            return True, relative
    for span in primaries:
        relative = _macro_call_site_in_repo(span, root, manifest_path)
        if relative is not None:
            return True, relative
    return True, None


def normalize_lint_code(code_field: object) -> str:
    if isinstance(code_field, dict):
        value = code_field.get("code")
    elif isinstance(code_field, str):
        value = code_field
    else:
        value = None
    if isinstance(value, str) and value.strip():
        return value.strip()
    return UNCODED_LINT


def clippy_counts_from_json(raw_stdout: str, repo_root: Path) -> tuple[dict[str, int], dict[str, int]]:
    """Count compiler-message warnings by repo-relative primary span and lint.

    The baseline unit is (file, lint code), never line number, so moving code
    inside the same file does not change the ratchet. Each warning contributes
    once: the first primary span naming an existing repository file wins; if
    none does, expansion call sites are followed to the in-repo macro invocation.
    Without any primary span the warning is unattributed and skipped; paths
    wholly outside the repository (cargo registry, rustup toolchain, dependency
    packages) are skipped too.
    """
    root = Path(repo_root).resolve()
    counts: dict[str, int] = {}
    stats = {
        "warnings": 0,
        "counted": 0,
        "unattributed": 0,
        "ignored_non_repo": 0,
        "invalid_json_lines": 0,
    }
    for line in raw_stdout.splitlines():
        if not line.strip():
            continue
        try:
            obj = json.loads(line)
        except (json.JSONDecodeError, ValueError):
            stats["invalid_json_lines"] += 1
            continue
        if not isinstance(obj, dict) or obj.get("reason") != "compiler-message":
            continue
        message = obj.get("message")
        if not isinstance(message, dict) or message.get("level") != "warning":
            continue
        stats["warnings"] += 1
        has_primary, relative = resolve_primary_span_path(message, root, obj.get("manifest_path"))
        if not has_primary:
            stats["unattributed"] += 1
            continue
        if relative is None:
            stats["ignored_non_repo"] += 1
            continue
        code = normalize_lint_code(message.get("code"))
        key = f"{relative}|{code}"
        counts[key] = counts.get(key, 0) + 1
        stats["counted"] += 1
    return dict(sorted(counts.items())), stats


def _delta_entry(key: str, baseline: int, current: int) -> dict[str, Any]:
    if "|" in key:
        path, code = key.rsplit("|", 1)
    else:
        path, code = key, ""
    return {
        "key": key,
        "path": path,
        "code": code,
        "baseline": baseline,
        "current": current,
        "delta": current - baseline,
    }


def compare_clippy_counts(
    baseline_counts: dict[str, int], current_counts: dict[str, int]
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Per-key ratchet: any key above baseline is an increase regardless of total."""
    increases: list[dict[str, Any]] = []
    decreases: list[dict[str, Any]] = []
    for key in sorted(set(baseline_counts) | set(current_counts)):
        before = baseline_counts.get(key, 0)
        after = current_counts.get(key, 0)
        if after > before:
            increases.append(_delta_entry(key, before, after))
        elif after < before:
            decreases.append(_delta_entry(key, before, after))
    return increases, decreases


def build_clippy_baseline(counts: dict[str, int], rustc_version: str, cargo_version: str) -> dict[str, Any]:
    clean = {key: int(value) for key, value in sorted(counts.items()) if int(value) > 0}
    return {
        "schema": CLIPPY_BASELINE_SCHEMA,
        "recorded_with": {"rustc": rustc_version, "cargo": cargo_version},
        "total": sum(clean.values()),
        "counts": clean,
    }


def load_clippy_baseline(path: Path) -> dict[str, Any]:
    path = Path(path)
    try:
        raw = path.read_bytes()
    except FileNotFoundError as exc:
        raise GateError(
            f"clippy baseline not found: {path}. Record one explicitly with --update-baseline after reviewing current warnings"
        ) from exc
    except OSError as exc:
        raise GateError(f"cannot read clippy baseline {path}: {exc}") from exc
    try:
        data = json.loads(
            raw.decode("utf-8-sig"),
            object_pairs_hook=_object_pairs_without_duplicates,
        )
    except _DuplicateJSONKeyError as exc:
        raise GateError(f"invalid clippy baseline {path}: duplicate JSON object key {exc.key!r}") from exc
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise GateError(f"invalid JSON in clippy baseline {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise GateError(f"invalid clippy baseline {path}: expected a JSON object")
    if data.get("schema") != CLIPPY_BASELINE_SCHEMA:
        raise GateError(
            f"unsupported clippy baseline schema in {path}: expected {CLIPPY_BASELINE_SCHEMA!r}, got {data.get('schema')!r}"
        )
    counts = data.get("counts")
    if not isinstance(counts, dict):
        raise GateError(f"invalid clippy baseline {path}: counts must be an object")
    for key, value in counts.items():
        if not isinstance(key, str) or not key or "|" not in key:
            raise GateError(f"invalid clippy baseline {path}: bad counts key {key!r}")
        if type(value) is not int or value < 0:
            raise GateError(f"invalid clippy baseline {path}: count for {key!r} must be a non-negative integer")
    recorded = data.get("recorded_with")
    if (
        not isinstance(recorded, dict)
        or not isinstance(recorded.get("rustc"), str)
        or not isinstance(recorded.get("cargo"), str)
    ):
        raise GateError(
            f"invalid clippy baseline {path}: recorded_with must contain string rustc and cargo versions"
        )
    total = data.get("total")
    if type(total) is not int or total != sum(counts.values()):
        raise GateError(
            f"invalid clippy baseline {path}: total ({total!r}) must equal the sum of counts ({sum(counts.values())})"
        )
    return data


# ---------------------------------------------------------------------------
# clippy gate: subprocess orchestration
# ---------------------------------------------------------------------------

def _tool_version(prefix: Sequence[str], label: str, cwd: Path) -> str:
    result = _run_process([*prefix, "--version"], cwd)
    if result.returncode != 0:
        detail = _tail_text(_decode(result.stderr)) or _tail_text(_decode(result.stdout))
        suffix = f": {detail}" if detail else ""
        raise GateError(f"failed to read {label} version (exit {result.returncode}){suffix}")
    version = _decode(result.stdout).strip()
    if not version:
        raise GateError(f"{label} --version produced no output")
    return version.splitlines()[0].strip()


def _tool_release(version: str, label: str) -> str | None:
    """Return the stable release identity, excluding host build metadata."""
    match = re.match(rf"^{re.escape(label)}\s+(\d+\.\d+\.\d+)\b", version)
    return f"{label} {match.group(1)}" if match else None


def run_clippy_gate(
    repo_root: Path,
    baseline_path: Path,
    *,
    update_baseline: bool = False,
    capture_path: Path | None = None,
    cargo_prefix: Sequence[str] = ("cargo",),
    rustc_prefix: Sequence[str] = ("rustc",),
) -> dict[str, Any]:
    """Run cargo clippy once from repo root and apply the baseline ratchet.

    The prefixes are injectable so tests can exercise the real subprocess,
    capture and baseline I/O paths with a synthetic cargo, without compiling
    Rust. The CLI always passes the resolved cargo/rustc executables.
    """
    repo_root = Path(repo_root).resolve()
    baseline_path = Path(baseline_path).expanduser().resolve()
    rustc_version = _tool_version(rustc_prefix, "rustc", repo_root)
    cargo_version = _tool_version(cargo_prefix, "cargo", repo_root)
    command = [*cargo_prefix, *CLIPPY_ARGS]
    result = _run_process(command, repo_root)
    if capture_path is not None:
        # Save raw stdout even on failure; this is review evidence, not a
        # tracked artifact. Keep it out of commits / add it to local ignores.
        _write_bytes_atomic(Path(capture_path), result.stdout)
    if result.returncode != 0:
        detail = _tail_text(_decode(result.stderr)) or _tail_text(_decode(result.stdout))
        message = f"cargo clippy failed with exit code {result.returncode}; no baseline comparison was made"
        if detail:
            message += f"\nstderr tail:\n{detail}"
        raise GateError(message)
    raw_stdout = _decode(result.stdout)
    counts, stats = clippy_counts_from_json(raw_stdout, repo_root)
    current_versions = {"rustc": rustc_version, "cargo": cargo_version}
    total = sum(counts.values())
    report: dict[str, Any] = {
        "schema": REPORT_SCHEMA,
        "gate": "clippy",
        "command": command,
        "cargo_exit_code": result.returncode,
        "recorded_with": current_versions,
        "diagnostic_stats": stats,
        "baseline_path": _display_path(baseline_path, repo_root),
        "capture_path": _display_path(Path(capture_path), repo_root) if capture_path is not None else None,
        "total": total,
        "counts": counts,
    }

    if update_baseline:
        # The ONLY way to accept new warnings or a new toolchain: explicit flag.
        document = build_clippy_baseline(counts, rustc_version, cargo_version)
        _write_json_atomic(baseline_path, document)
        report.update({
            "ok": True,
            "exit_code": EXIT_OK,
            "baseline_updated": True,
            "baseline_recorded_with": current_versions,
            "rustc_matches": True,
            "cargo_matches": True,
            "increases": [],
            "decreases": [],
        })
        return report

    baseline = load_clippy_baseline(baseline_path)
    recorded = baseline["recorded_with"]
    increases, decreases = compare_clippy_counts(baseline["counts"], counts)
    recorded_rustc_release = _tool_release(str(recorded.get("rustc", "")), "rustc")
    current_rustc_release = _tool_release(rustc_version, "rustc")
    recorded_cargo_release = _tool_release(str(recorded.get("cargo", "")), "cargo")
    current_cargo_release = _tool_release(cargo_version, "cargo")
    rustc_matches = (
        recorded_rustc_release is not None
        and recorded_rustc_release == current_rustc_release
    )
    cargo_matches = (
        recorded_cargo_release is not None
        and recorded_cargo_release == current_cargo_release
    )
    # A warning baseline is only meaningful under the exact compiler and
    # Cargo pair that produced it. Treat drift as a blocked tool error rather
    # than comparing incomparable diagnostics and reporting a false PASS.
    exit_code = (
        EXIT_TOOL_ERROR
        if not rustc_matches or not cargo_matches
        else EXIT_NEW_DEBT
        if increases
        else EXIT_OK
    )
    report.update({
        "ok": exit_code == EXIT_OK,
        "exit_code": exit_code,
        "baseline_updated": False,
        "baseline_recorded_with": recorded,
        "rustc_matches": rustc_matches,
        "cargo_matches": cargo_matches,
        "toolchain_mismatch": not rustc_matches or not cargo_matches,
        "increases": increases,
        "decreases": decreases,
        "baseline_total": baseline["total"],
    })
    return report


# ---------------------------------------------------------------------------
# Human-readable reports
# ---------------------------------------------------------------------------

def render_fmt_report(report: dict[str, Any]) -> str:
    lines: list[str] = []
    summary = report["summary"]
    if report["mode"] == "all":
        heading = "all tracked/non-ignored Rust files"
    else:
        short_base = str(report["merge_base"])[:12]
        heading = f"base {report['base']}, merge-base {short_base}"
    lines.append(f"fmt gate: {'PASS' if report['ok'] else 'FAIL'} ({heading})")
    if report["violations"]:
        label = (
            "Formatting debt on in-scope lines (rustfmt edition 2024):"
            if report["mode"] == "all"
            else "New formatting debt on changed/new lines (rustfmt edition 2024):"
        )
        lines.append(label)
        for violation in report["violations"]:
            lines.append(f"  {violation['file']}:{violation['line']}")
    if report["mode"] == "all":
        lines.append(
            f"Checked {summary['files_checked']} Rust file(s); "
            f"{summary['new_debt_lines']} line(s) would be reformatted by rustfmt."
        )
    elif summary["files_checked"] == 0:
        lines.append("No changed, new, or non-ignored untracked .rs files are in scope; nothing to check.")
    else:
        verdict = (
            "no formatting debt on in-scope lines"
            if report["ok"]
            else f"{summary['new_debt_lines']} in-scope line(s) would be reformatted"
        )
        lines.append(
            f"Checked {summary['files_checked']} Rust file(s), {summary['lines_in_scope']} in-scope changed/new line(s): {verdict}."
        )
    preexisting: list[tuple[str, int]] = [
        (entry["path"], line)
        for entry in report["files"]
        for line in entry["preexisting_debt_lines"]
    ]
    if preexisting:
        lines.append(
            f"Pre-existing formatting debt outside the gate ({len(preexisting)} untouched line(s); informational only):"
        )
        shown = 20
        for path, line in preexisting[:shown]:
            lines.append(f"  {path}:{line}")
        if len(preexisting) > shown:
            lines.append(
                f"  ... and {len(preexisting) - shown} more (use --json PATH for the complete list)"
            )
    if report["violations"] and report["mode"] != "all":
        lines.append("Run rustfmt on the listed lines; untouched legacy formatting debt is not gated.")
    return "\n".join(lines) + "\n"


def render_clippy_report(report: dict[str, Any]) -> str:
    lines: list[str] = []
    recorded = report["recorded_with"]
    if report["baseline_updated"]:
        lines.append(f"clippy gate: baseline updated: {report['baseline_path']}")
        lines.append(
            f"Recorded {report['total']} warning(s) across {len(report['counts'])} file+lint key(s)."
        )
        lines.append(f"Toolchain: {recorded['rustc']} | {recorded['cargo']}")
        return "\n".join(lines) + "\n"

    old = report["baseline_recorded_with"]
    if not report["rustc_matches"]:
        lines.append("BLOCKED: rustc differs from the version recorded in the clippy baseline.")
        lines.append(f"  recorded: {old.get('rustc')}")
        lines.append(f"  current:  {recorded['rustc']}")
        lines.append(
            "  Diagnostics are not comparable under a different compiler. "
            "Use the repository toolchain or refresh explicitly with --update-baseline after review."
        )
    elif not report["cargo_matches"]:
        lines.append("BLOCKED: cargo differs from the version recorded in the clippy baseline.")
        lines.append(f"  recorded: {old.get('cargo')}")
        lines.append(f"  current:  {recorded['cargo']}")
        lines.append(
            "  Diagnostics are not comparable under a different Cargo version. "
            "Use the repository toolchain or refresh explicitly with --update-baseline after review."
        )

    verdict = "PASS" if report["ok"] else "BLOCKED" if report.get("toolchain_mismatch") else "FAIL"
    lines.append(
        f"clippy gate: {verdict} (baseline {report['baseline_path']}; "
        f"{report['total']} warning(s) across {len(report['counts'])} file+lint key(s))"
    )
    increases = report["increases"]
    decreases = report["decreases"]
    if increases:
        lines.append("Counts above the baseline (new debt):")
        for item in increases:
            new_tag = " (new key)" if item["baseline"] == 0 else ""
            lines.append(
                f"  {item['key']}: {item['baseline']} -> {item['current']} (+{item['delta']}){new_tag}"
            )
        lines.append(
            "Fix or review these warnings. If they are accepted debt, refresh explicitly with --update-baseline."
        )
    else:
        lines.append("No file+lint count exceeds the baseline.")
    if decreases:
        lines.append("Counts below the baseline (debt reduced):")
        for item in decreases:
            lines.append(
                f"  {item['key']}: {item['baseline']} -> {item['current']} ({item['delta']})"
            )
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="quality_gate.py",
        description=(
            "Debt-only-decreases quality gates: diff-aware rustfmt ratchet and per-file/lint Clippy ratchet. "
            "Exit 0 = pass, 1 = new debt, 2 = tool/precondition error."
        ),
        epilog=(
            "fmt compares merge-base(--base, HEAD) to the working tree (HEAD included), ignoring deleted and non-Rust files. "
            "New/renamed/untracked non-ignored .rs files are checked in full. --all puts every Rust line in scope. "
            "clippy runs from the repo root and compares per file+lint counts; use --update-baseline only to accept current warnings. "
            "Relative PATH arguments are resolved from the current directory."
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    sub = parser.add_subparsers(dest="command", required=True)

    fmt = sub.add_parser("fmt", help="diff-aware rustfmt ratchet")
    fmt.add_argument(
        "--base", default=DEFAULT_BASE, metavar="REF",
        help="baseline ref; merge-base(REF, HEAD) is the comparison point (default: origin/main)",
    )
    fmt.add_argument(
        "--all", action="store_true",
        help="check all tracked and non-ignored untracked .rs files, all lines in scope (ignores --base)",
    )
    fmt.add_argument("--json", metavar="PATH", help="write the structured report to PATH")

    clippy = sub.add_parser("clippy", help="per-file/lint Clippy warning ratchet")
    clippy.add_argument(
        "--baseline", default=None, metavar="PATH",
        help=f"baseline JSON (default: {DEFAULT_CLIPPY_BASELINE} in the repo root)",
    )
    clippy.add_argument(
        "--update-baseline", action="store_true",
        help="explicitly accept current clippy warnings and toolchain by rewriting the baseline",
    )
    clippy.add_argument(
        "--capture", metavar="PATH",
        help="save raw cargo clippy JSON stdout to PATH for review (do not commit large captures)",
    )
    clippy.add_argument("--json", metavar="PATH", help="write the structured report to PATH")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    json_path = getattr(args, "json", None)
    try:
        if args.command == "fmt":
            rustfmt_executable = shutil.which("rustfmt")
            if rustfmt_executable is None:
                raise GateError(
                    "rustfmt executable not found on PATH; install rustfmt with Rust edition 2024 support and retry"
                )
            repo_root = discover_repo_root()
            report = run_fmt_gate(
                repo_root, base=args.base, all_mode=args.all, rustfmt_executable=rustfmt_executable
            )
        else:
            repo_root = discover_repo_root()
            cargo_executable = shutil.which("cargo")
            rustc_executable = shutil.which("rustc")
            if cargo_executable is None:
                raise GateError("cargo executable not found on PATH; a Rust toolchain is required for clippy")
            if rustc_executable is None:
                raise GateError("rustc executable not found on PATH; a Rust toolchain is required for clippy")
            if args.baseline is not None:
                baseline_path = Path(args.baseline).expanduser().resolve()
            else:
                baseline_path = repo_root / DEFAULT_CLIPPY_BASELINE
            capture_path = Path(args.capture).expanduser().resolve() if args.capture else None
            report = run_clippy_gate(
                repo_root,
                baseline_path,
                update_baseline=args.update_baseline,
                capture_path=capture_path,
                cargo_prefix=(cargo_executable,),
                rustc_prefix=(rustc_executable,),
            )
        if json_path:
            _write_json_atomic(Path(json_path).expanduser(), report)
        text = render_fmt_report(report) if report["gate"] == "fmt" else render_clippy_report(report)
        sys.stdout.write(text)
        return int(report["exit_code"])
    except GateError as exc:
        sys.stderr.write(f"quality_gate: error: {exc}\n")
        if json_path:
            try:
                _write_json_atomic(
                    Path(json_path).expanduser(),
                    {
                        "schema": REPORT_SCHEMA,
                        "gate": args.command,
                        "ok": False,
                        "exit_code": EXIT_TOOL_ERROR,
                        "error": str(exc),
                    },
                )
            except GateError:
                pass  # the original error remains primary; best-effort error report
        return EXIT_TOOL_ERROR


if __name__ == "__main__":
    sys.exit(main())
