#!/usr/bin/env python3
"""Layered, local CI gate runner for HyperReactor.

The runner is deliberately dependency-free (Python standard library only) and
executes commands directly from an argv array.  It never invokes a shell for a
manifest step, and it always captures each step's raw stdout+stderr in its own
log file.  Terminal output is limited to short progress/failure diagnostics.

Command line
------------

    python scripts/ci/run_gate.py --layer <name>
        [--manifest scripts/ci/gates.json] [--output-dir artifacts/ci]
        [--keep-going] [--steps ID,ID] [--dry-run] [--list]
        [--step-timeout N]

The runner may be started in any directory inside a git work tree: the git
root is located by walking up to the nearest .git entry (with a git
rev-parse fallback).  Relative --manifest and --output-dir paths are resolved
from that root.  --layer is required for a real run and for --dry-run.  --list
works with or without --layer.  --steps selects a subset of the layer in
manifest order.  --step-timeout is a positive number of seconds and overrides
every step's timeout_seconds for that invocation.  --dry-run prints the steps
and resolved argv without starting any process or writing any files.  --list
prints the layers and their steps (it also executes nothing).

Manifest schema: hyperreactor-ci-manifest-v1
-------------------------------------------

The manifest is strict JSON; duplicate object keys and unknown keys are rejected
so typos cannot silently drop or overwrite a gate.  Shape:

    {
      "schema": "hyperreactor-ci-manifest-v1",
      "layers": {
        "unit": {
          "description": "Host unit and contract tests",
          "steps": [
            {
              "id": "host-unit",
              "run": ["cargo", "test", "--manifest-path", "kernel/Cargo.toml"],
              "cwd": ".",
              "features": ["rust", "unit"],
              "kind": "cargo-test",
              "expect_tests": true,
              "timeout_seconds": 900,
              "allow_failure": false
            }
          ]
        }
      }
    }

Rules and defaults:

* schema        required, exactly "hyperreactor-ci-manifest-v1".
* layers        required, non-empty object.  Layer names and step ids must
                match [A-Za-z0-9][A-Za-z0-9._-]* (they become log/filename
                components).  Step ids are unique within a layer.
* description   required string for each layer.
* steps         required non-empty array for each layer.
* id            required safe identifier (see above).
* run           required non-empty array of strings; argv[0] must be non-empty.
                It is passed directly to Popen (no shell, no globbing).
* cwd           optional repository-relative directory, default ".".  Absolute
                paths and paths escaping the repository are manifest errors.
* features      optional array of non-empty labels; default [].
* kind          required non-empty label, conventionally cargo-test, node-test,
                build, or tool.  "cargo-test" selects the libtest summary
                parser and "node-test" selects the Node test-reporter parser;
                any other kind auto-detects either format.
* expect_tests  required boolean.  true means this is a test step: counts must
                be parsed and at least one test must have passed.  false means
                non-test step: counts in the summary are null.
* timeout_seconds optional positive finite number of seconds.  Omitted means
                no timeout.  --step-timeout on the CLI overrides it.
* allow_failure optional boolean, default false.  When true, a non-passing
                step is still recorded truthfully (failed/timed_out/
                environment_error), but it is non-blocking: later steps run
                even without --keep-going and the overall outcome/exit code
                ignore that step.  All other failed steps are fatal.

If argv[0] is exactly "python", the runner replaces it with sys.executable so
the same manifest works on Windows (where python3 is normally absent) and on
POSIX.  No other argv entry is rewritten.  For bare command names, executable
lookup honours PATH/PATHEXT (so Windows npm.cmd works without a shell); the
summary keeps the logical argv, with only the documented python replacement.

Counting rules
--------------

Counts have the fixed shape {"passed", "failed", "ignored", "cancelled"}.

* Cargo/libtest: every summary line
  "test result: ok|FAILED. N passed; M failed; I ignored; ..." is summed, so
  cargo test --no-fail-fast with multiple binaries is handled.  "filtered out"
  is intentionally not treated as passed or ignored; ignored is the libtest
  ignored count, cancelled is 0.
* Node --test TAP: every complete block with # tests/# pass/# fail plus the
  optional # cancelled/# skipped/# todo counters is summed.  Spec reporter:
  the equivalent Unicode-info block (tests/pass/fail/cancelled/skipped/todo)
  is parsed the same way.  ignored = skipped + todo; cancelled stays separate.
  Multiple blocks (and both reporters in one log) are accumulated.
* A parser returns None when no recognized summary exists.  For a step with
  expect_tests=true the runner records zero counts in that case, and the step
  fails if passed == 0.  This also catches a test command that exits 0 after a
  filter selected no tests.  A test summary that reports failed>0 or
  cancelled>0 while the process exits 0 is also marked failed.
* For expect_tests=false counts are null even if the log happens to contain a
  test summary.

Execution and outcomes
----------------------

Steps run sequentially.  The process is started with stdin connected to the
null device, stdout+stderr redirected (raw bytes) to
<output-dir>/logs/<layer>/<step>.log, and a monotonic timer.  Missing commands
or other launch failures are "environment_error" (exit code null), not test
failures.  On Windows each step is created suspended inside a Job Object
with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, assigned to that job before its main
thread is resumed (so fast children cannot escape the job), and the job handle
is closed after both timeout and normal completion.  Closing it kills all
remaining descendants, including grandchildren whose intermediate parent has
already exited.  If creating or assigning the job fails, timeout falls back to
taskkill /T /F plus a direct kill (best effort; that fallback may miss an
already-orphaned grandchild).  On POSIX timeout keeps start_new_session plus
killpg(SIGKILL).  status is timed_out.  Non-zero exits are failed.  A failed
(non-allow_failure) step stops later steps unless --keep-going is set.  There
are no automatic retries.  Failure output identifies the step, exit code,
status, log path and a bounded last error clue; the full log stays in the file.

Summary schema: hyperreactor-ci-summary-v1
-----------------------------------------

Written as <output-dir>/<layer>-summary.json and a human-readable sibling
<output-dir>/<layer>-summary.md whenever a run reaches execution, including
test failures, timeouts and missing-command environment errors.  Invalid
arguments/manifests/layers are rejected before execution and have no summary.

Top-level fields:
  schema, layer, repo_commit_sha, branch, working_tree_dirty,
  platform{system,release,machine}, toolchain{rustc,cargo,node,npm},
  started_at, finished_at, duration_s, outcome, steps,
  totals{passed,failed,ignored,steps}, features, git{sha,branch,dirty}.

Git metadata is snapshotted before any step runs (or output is created), so
dirty means dirty at the start of the gate.  branch is the current symbolic
branch, or null on a detached HEAD (as well as when git metadata cannot be
read); sha and dirty are still recorded when readable.  Toolchain entries are first lines of "<tool>
--version" output, or null when absent/failing; missing tools never fail a run
unless a step actually uses one.

Each recorded (attempted) step has:
  id, argv, kind, features, exit_code, status, duration_s, counts, log,
  and error_hint for non-passing steps only.

status is one of passed, failed, timed_out, environment_error.  exit_code is
the process exit code when one exists (including the forced exit after a
timeout) and null on launch failure.  counts is null for non-test steps.
log is a repository-relative POSIX path when it lives under the root, otherwise
an absolute path.  argv is the logical argv after python replacement.

totals sums test counts from recorded steps (totals.steps is the number of
recorded steps); features is the sorted union over recorded steps.  outcome
uses severity environment_error > timed_out > failed > passed and considers
only non-allow_failure steps.  A layer with only allow_failure failures is
therefore passed.  Exit code: 0 passed, 1 failed/timed_out, 2 environment,
argument, manifest or summary-output error.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import json
import math
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path, PureWindowsPath
from typing import Any, Iterable, Sequence


MANIFEST_SCHEMA = "hyperreactor-ci-manifest-v1"
SUMMARY_SCHEMA = "hyperreactor-ci-summary-v1"
DEFAULT_MANIFEST = "scripts/ci/gates.json"
DEFAULT_OUTPUT_DIR = "artifacts/ci"
TOOLCHAIN_TOOLS = ("rustc", "cargo", "node", "npm")
STATUSES = ("passed", "failed", "timed_out", "environment_error")
_SEVERITY = {"passed": 0, "failed": 1, "timed_out": 2, "environment_error": 3}

# Windows process-containment constants (Win32 API values, not Python flags).
_WINDOWS_CREATE_SUSPENDED = 0x00000004
_WINDOWS_JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000
_WINDOWS_JOB_OBJECT_EXTENDED_LIMIT_INFORMATION = 9
_WINDOWS_PROCESS_SET_QUOTA = 0x0100
_WINDOWS_PROCESS_TERMINATE = 0x0001
_WINDOWS_THREAD_SUSPEND_RESUME = 0x0002
_WINDOWS_TH32CS_SNAPTHREAD = 0x00000004

_SAFE_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
_LIBTEST_RESULT_RE = re.compile(
    r"^[ \t]*test result:\s+(?:ok|failed)\.\s+"
    r"(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;\s+"
    r"(?:(\d+)\s+measured;\s+)?(\d+)\s+filtered out\b",
    re.IGNORECASE | re.MULTILINE,
)
_NODE_SUMMARY_KEYS = r"(tests|suites|pass|fail|cancelled|skipped|todo|duration_ms)"
_TAP_METRIC_RE = re.compile(
    r"^[ \t]*#[ \t]+" + _NODE_SUMMARY_KEYS + r"[ \t]+(\d+(?:\.\d+)?)[ \t]*$"
)
_SPEC_METRIC_RE = re.compile(
    r"^[ \t]*\u2139\ufe0f?[ \t]+" + _NODE_SUMMARY_KEYS + r"[ \t]+(\d+(?:\.\d+)?)[ \t]*$"
)
_ERROR_LINE_RE = re.compile(
    r"(?:\b(?:error|errors|err|exception|traceback|fail(?:ed|ure|ures|s)?|"
    r"panic(?:ked)?|fatal|abort(?:ed)?|assertionerror|unhandled|denied)\b|"
    r"\b\w*Error\b|\b(?:timed?[ \t]*out|timeout)\b|"
    r"\b(?:cannot|could not|not found|no such file)\b|\bERR_[A-Z_]+\b)",
    re.IGNORECASE,
)


class ManifestError(ValueError):
    """The manifest is missing, unreadable, or violates the schema."""


class CliError(ValueError):
    """A command-line selection (layer/steps) is invalid."""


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


@dataclass(frozen=True)
class Step:
    id: str
    run: tuple[str, ...]
    cwd: Path
    cwd_text: str
    features: tuple[str, ...]
    kind: str
    expect_tests: bool
    timeout_seconds: float | None = None
    allow_failure: bool = False


@dataclass(frozen=True)
class Layer:
    name: str
    description: str
    steps: tuple[Step, ...]


@dataclass(frozen=True)
class Manifest:
    schema: str
    layers: dict[str, Layer]
    path: Path


# ---------------------------------------------------------------------------
# Small utilities
# ---------------------------------------------------------------------------


def _now_utc() -> str:
    return _dt.datetime.now(_dt.timezone.utc).isoformat(timespec="microseconds").replace("+00:00", "Z")


def _decode(data: bytes) -> str:
    return data.decode("utf-8", errors="replace")


def _safe_print(text: str = "", *, file: Any = None, flush: bool = False) -> None:
    stream = sys.stdout if file is None else file
    try:
        print(text, file=stream, flush=flush)
    except UnicodeEncodeError:
        encoding = getattr(stream, "encoding", None) or "utf-8"
        safe = text.encode(encoding, errors="replace").decode(encoding, errors="replace")
        print(safe, file=stream, flush=flush)


def _configure_streams() -> None:
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            try:
                reconfigure(errors="replace")
            except (OSError, ValueError):
                pass


def _strip_ansi(text: str) -> str:
    return _ANSI_ESCAPE_RE.sub("", text)


def _render_text_for_matching(text: str) -> str:
    return _strip_ansi(text).replace("\r\n", "\n").replace("\r", "\n")


def _empty_counts() -> dict[str, int]:
    return {"passed": 0, "failed": 0, "ignored": 0, "cancelled": 0}


def _zeros_for_test_step() -> dict[str, int]:
    return _empty_counts()


def _sum_counts(parts: Iterable[dict[str, int]]) -> dict[str, int]:
    total = _empty_counts()
    for part in parts:
        for key in total:
            total[key] += int(part.get(key, 0))
    return total


# ---------------------------------------------------------------------------
# Test-summary parsers (pure functions: text in, counts/None out)
# ---------------------------------------------------------------------------


def parse_libtest_counts(output: str) -> dict[str, int] | None:
    """Sum all cargo/libtest result lines in *output*.

    Returns None when no result line was recognized.  A recognized zero-test
    result returns a counts dict whose passed is zero.  Filtered-out tests are
    deliberately not included; ignored tests are taken from the official
    ignored counter.
    """

    text = _render_text_for_matching(output)
    matches = list(_LIBTEST_RESULT_RE.finditer(text))
    if not matches:
        return None
    total = _empty_counts()
    for match in matches:
        total["passed"] += int(match.group(1))
        total["failed"] += int(match.group(2))
        total["ignored"] += int(match.group(3))
    return total


def _finish_node_block(block: dict[str, str] | None) -> dict[str, int] | None:
    if not block or not all(key in block for key in ("tests", "pass", "fail")):
        return None
    return {
        "passed": int(block["pass"]),
        "failed": int(block["fail"]),
        "ignored": int(block.get("skipped", 0)) + int(block.get("todo", 0)),
        "cancelled": int(block.get("cancelled", 0)),
    }


def parse_node_test_counts(output: str) -> dict[str, int] | None:
    """Sum Node --test TAP and spec summary blocks.

    A block is a contiguous run of recognized reporter summary lines.  It must
    include tests, pass and fail; cancelled/skipped/todo default to zero when
    omitted.  skipped + todo map to ignored; cancelled is separate.  Several
    complete blocks (either reporter, or both) are accumulated.  Returns None
    if no complete block exists.
    """

    text = _render_text_for_matching(output)
    blocks: list[dict[str, int]] = []
    current: dict[str, str] | None = None
    current_style: str | None = None

    def flush() -> None:
        nonlocal current, current_style
        parsed = _finish_node_block(current)
        if parsed is not None:
            blocks.append(parsed)
        current = None
        current_style = None

    for line in text.split("\n"):
        tap = _TAP_METRIC_RE.match(line)
        spec = None if tap else _SPEC_METRIC_RE.match(line)
        match = tap or spec
        if match is None:
            flush()
            continue
        style = "tap" if tap is not None else "spec"
        key = match.group(1)
        value = match.group(2)
        if current is not None and (style != current_style or (key == "tests" and "tests" in current)):
            flush()
        if current is None:
            current = {}
            current_style = style
        current[key] = value
    flush()

    if not blocks:
        return None
    return _sum_counts(blocks)


def parse_test_counts(output: str, kind: str = "") -> dict[str, int] | None:
    """Parse the applicable test-reporter summaries for a step kind.

    Exact cargo-test and node-test kinds use only their own parser, so
    incidental text in test logs cannot be misattributed to another reporter.
    Other kinds auto-detect either format and sum both if both are present.
    """

    normalized = (kind or "").strip().lower()
    if normalized == "cargo-test":
        return parse_libtest_counts(output)
    if normalized == "node-test":
        return parse_node_test_counts(output)

    libtest = parse_libtest_counts(output)
    node = parse_node_test_counts(output)
    if libtest is not None and node is not None:
        return _sum_counts([libtest, node])
    return libtest if libtest is not None else node


# ---------------------------------------------------------------------------
# Error clues
# ---------------------------------------------------------------------------


def extract_error_hint(output: str, max_chars: int = 500) -> str | None:
    """Return a short, single-line last error clue from captured output.

    Prefer the bottom-most line that looks like an error/failure diagnostic;
    otherwise use the last substantive non-empty line.  Returns None for empty
    output.  Never returns a multi-line blob or more than *max_chars* characters.
    """

    text = _render_text_for_matching(output)
    lines = [" ".join(line.split()) for line in text.split("\n") if line.strip()]
    if not lines:
        return None
    ignored_braces = {"}", "]", ")", "};", "});", "...", "..."}
    candidate: str | None = None
    for line in reversed(lines):
        if _ERROR_LINE_RE.search(line):
            candidate = line
            break
    if candidate is None:
        for line in reversed(lines):
            if line not in ignored_braces:
                candidate = line
                break
    if candidate is None:
        candidate = lines[-1]
    if len(candidate) > max_chars:
        if max_chars <= 3:
            candidate = candidate[:max_chars]
        else:
            candidate = candidate[: max_chars - 3].rstrip() + "..."
    return candidate


# ---------------------------------------------------------------------------
# Manifest loading and validation
# ---------------------------------------------------------------------------


def _manifest_error(path: Path, message: str) -> ManifestError:
    return ManifestError(f"{path}: {message}")


def _validate_cwd(raw: Any, where: str, repo_root: Path, manifest_path: Path) -> tuple[Path, str]:
    if not isinstance(raw, str) or not raw.strip() or "\x00" in raw:
        raise _manifest_error(manifest_path, f"{where}.cwd must be a non-empty repository-relative path string")
    win = PureWindowsPath(raw)
    posix = Path(raw)
    if posix.is_absolute() or win.is_absolute() or win.drive:
        raise _manifest_error(manifest_path, f"{where}.cwd must be repository-relative, got absolute path {raw!r}")
    try:
        resolved = (repo_root / posix).resolve()
    except (OSError, RuntimeError, ValueError) as exc:
        raise _manifest_error(manifest_path, f"{where}.cwd {raw!r} cannot be resolved: {exc}") from exc
    try:
        resolved.relative_to(repo_root)
    except ValueError as exc:
        raise _manifest_error(manifest_path, f"{where}.cwd {raw!r} escapes the repository root") from exc
    return resolved, raw


def _validate_step(raw: Any, where: str, repo_root: Path, manifest_path: Path) -> Step:
    if not isinstance(raw, dict):
        raise _manifest_error(manifest_path, f"{where} must be an object")
    allowed = {"id", "run", "cwd", "features", "kind", "expect_tests", "timeout_seconds", "allow_failure"}
    unknown = sorted(set(raw) - allowed)
    if unknown:
        raise _manifest_error(manifest_path, f"{where} has unknown key(s): {', '.join(unknown)}")
    for required in ("id", "run", "kind", "expect_tests"):
        if required not in raw:
            raise _manifest_error(manifest_path, f"{where} is missing required key {required!r}")

    step_id = raw["id"]
    if not isinstance(step_id, str) or not _SAFE_NAME_RE.fullmatch(step_id):
        raise _manifest_error(
            manifest_path,
            f"{where}.id must match [A-Za-z0-9][A-Za-z0-9._-]* (it is used in log filenames)",
        )

    run = raw["run"]
    if not isinstance(run, list) or not run:
        raise _manifest_error(manifest_path, f"{where}.run must be a non-empty array of strings")
    argv: list[str] = []
    for idx, part in enumerate(run):
        if not isinstance(part, str):
            raise _manifest_error(manifest_path, f"{where}.run[{idx}] must be a string")
        if "\x00" in part:
            raise _manifest_error(manifest_path, f"{where}.run[{idx}] must not contain a NUL character")
        argv.append(part)
    if not argv[0].strip():
        raise _manifest_error(manifest_path, f"{where}.run[0] must be a non-empty executable name")

    kind = raw["kind"]
    if not isinstance(kind, str) or not kind.strip():
        raise _manifest_error(manifest_path, f"{where}.kind must be a non-empty string")
    kind = kind.strip()

    expect_tests = raw["expect_tests"]
    if not isinstance(expect_tests, bool):
        raise _manifest_error(manifest_path, f"{where}.expect_tests must be a boolean")

    features_raw = raw.get("features", [])
    if not isinstance(features_raw, list):
        raise _manifest_error(manifest_path, f"{where}.features must be an array of non-empty strings")
    features: list[str] = []
    seen_features: set[str] = set()
    for idx, label in enumerate(features_raw):
        if not isinstance(label, str) or not label.strip():
            raise _manifest_error(manifest_path, f"{where}.features[{idx}] must be a non-empty string")
        label = label.strip()
        if label not in seen_features:
            features.append(label)
            seen_features.add(label)

    cwd_resolved, cwd_text = _validate_cwd(raw.get("cwd", "."), where, repo_root, manifest_path)

    timeout_raw = raw.get("timeout_seconds")
    timeout_seconds: float | None
    if timeout_raw is None:
        timeout_seconds = None
    elif isinstance(timeout_raw, bool) or not isinstance(timeout_raw, (int, float)):
        raise _manifest_error(manifest_path, f"{where}.timeout_seconds must be a positive number")
    else:
        timeout_seconds = float(timeout_raw)
        if not math.isfinite(timeout_seconds) or timeout_seconds <= 0:
            raise _manifest_error(manifest_path, f"{where}.timeout_seconds must be a positive finite number")

    allow_raw = raw.get("allow_failure", False)
    if not isinstance(allow_raw, bool):
        raise _manifest_error(manifest_path, f"{where}.allow_failure must be a boolean")

    return Step(
        id=step_id,
        run=tuple(argv),
        cwd=cwd_resolved,
        cwd_text=cwd_text,
        features=tuple(features),
        kind=kind,
        expect_tests=expect_tests,
        timeout_seconds=timeout_seconds,
        allow_failure=allow_raw,
    )


def load_manifest(path: Path, repo_root: Path) -> Manifest:
    """Read and strictly validate a hyperreactor-ci-manifest-v1 JSON file."""

    path = Path(path)
    repo_root = Path(repo_root).resolve()
    try:
        raw_text = path.read_text(encoding="utf-8-sig")
    except OSError as exc:
        raise ManifestError(f"cannot read manifest {path}: {exc}") from exc
    try:
        data = json.loads(raw_text, object_pairs_hook=_object_pairs_without_duplicates)
    except _DuplicateJSONKeyError as exc:
        raise ManifestError(f"{path}: duplicate JSON object key {exc.key!r}") from exc
    except json.JSONDecodeError as exc:
        raise ManifestError(f"invalid JSON in manifest {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise _manifest_error(path, "top level must be a JSON object")
    allowed_top = {"schema", "layers"}
    unknown_top = sorted(set(data) - allowed_top)
    if unknown_top:
        raise _manifest_error(path, f"unknown top-level key(s): {', '.join(unknown_top)}")
    if "schema" not in data or data.get("schema") != MANIFEST_SCHEMA:
        raise _manifest_error(path, f"schema must be exactly {MANIFEST_SCHEMA!r}")
    layers_raw = data.get("layers")
    if not isinstance(layers_raw, dict) or not layers_raw:
        raise _manifest_error(path, "layers must be a non-empty JSON object")

    layers: dict[str, Layer] = {}
    for layer_name, layer_raw in layers_raw.items():
        where = f"layers[{layer_name!r}]"
        if not isinstance(layer_name, str) or not _SAFE_NAME_RE.fullmatch(layer_name):
            raise _manifest_error(path, f"layer name {layer_name!r} must match [A-Za-z0-9][A-Za-z0-9._-]*")
        if not isinstance(layer_raw, dict):
            raise _manifest_error(path, f"{where} must be an object")
        unknown_layer = sorted(set(layer_raw) - {"description", "steps"})
        if unknown_layer:
            raise _manifest_error(path, f"{where} has unknown key(s): {', '.join(unknown_layer)}")
        if "description" not in layer_raw or not isinstance(layer_raw.get("description"), str):
            raise _manifest_error(path, f"{where}.description must be a string")
        steps_raw = layer_raw.get("steps")
        if not isinstance(steps_raw, list) or not steps_raw:
            raise _manifest_error(path, f"{where}.steps must be a non-empty array")
        steps: list[Step] = []
        seen_ids: set[str] = set()
        for idx, step_raw in enumerate(steps_raw):
            step = _validate_step(step_raw, f"{where}.steps[{idx}]", repo_root, path)
            if step.id in seen_ids:
                raise _manifest_error(path, f"{where}.steps has duplicate id {step.id!r}")
            seen_ids.add(step.id)
            steps.append(step)
        layers[layer_name] = Layer(name=layer_name, description=layer_raw["description"], steps=tuple(steps))

    return Manifest(schema=MANIFEST_SCHEMA, layers=layers, path=path)


def resolve_cli_path(repo_root: Path, value: str) -> Path:
    candidate = Path(value)
    if not candidate.is_absolute():
        candidate = repo_root / candidate
    return candidate.resolve()


def _find_repo_root_from_git(start: Path) -> Path | None:
    cp = _run_git(start, ["rev-parse", "--show-toplevel"])
    if cp is None or cp.returncode != 0:
        return None
    raw = _decode(cp.stdout).strip()
    if not raw:
        return None
    try:
        return Path(raw).resolve()
    except OSError:
        return None


def find_repo_root(start: Path | str | None = None) -> Path | None:
    """Locate the git work-tree root containing *start* (default: cwd)."""

    try:
        origin = Path(start) if start is not None else Path.cwd()
        p = origin.resolve()
    except OSError:
        return None
    if p.is_file():
        p = p.parent
    for candidate in (p, *p.parents):
        if (candidate / ".git").exists():
            return candidate
    return _find_repo_root_from_git(p)


# ---------------------------------------------------------------------------
# Git metadata and toolchain versions
# ---------------------------------------------------------------------------


def _run_git(cwd: Path, args: Sequence[str], timeout: float = 15.0) -> subprocess.CompletedProcess[bytes] | None:
    try:
        return subprocess.run(
            ["git", "-C", str(cwd), *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None


def collect_git_info(repo_root: Path) -> dict[str, Any]:
    """Snapshot sha/branch/dirty at the start of a run; null when unavailable."""

    sha: str | None = None
    branch: str | None = None
    dirty: bool | None = None

    cp = _run_git(repo_root, ["rev-parse", "HEAD"])
    if cp is not None and cp.returncode == 0:
        text = _decode(cp.stdout).strip()
        sha = text or None

    cp = _run_git(repo_root, ["symbolic-ref", "--quiet", "--short", "HEAD"])
    if cp is not None and cp.returncode == 0:
        text = _decode(cp.stdout).strip()
        branch = text or None
    else:
        cp = _run_git(repo_root, ["rev-parse", "--abbrev-ref", "HEAD"])
        if cp is not None and cp.returncode == 0:
            text = _decode(cp.stdout).strip()
            # Older fallback path: rev-parse says literally "HEAD" for a
            # detached HEAD; that is not a branch name, so record null.
            branch = None if text in ("", "HEAD") else text

    cp = _run_git(repo_root, ["status", "--porcelain=v1", "--untracked-files=normal"])
    if cp is not None and cp.returncode == 0:
        dirty = bool(cp.stdout.strip())

    return {"sha": sha, "branch": branch, "dirty": dirty}


def _query_version(tool: str, timeout: float = 10.0) -> str | None:
    executable = shutil.which(tool)
    if not executable:
        return None
    try:
        cp = subprocess.run(
            [executable, "--version"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if cp.returncode != 0:
        return None
    for raw in (cp.stdout, cp.stderr):
        for line in _decode(raw).splitlines():
            if line.strip():
                return line.strip()
    return None


def detect_toolchain(tools: Iterable[str] = TOOLCHAIN_TOOLS) -> dict[str, str | None]:
    """Query <tool> --version for each name; absent tools become None."""

    return {name: _query_version(name) for name in tools}


# ---------------------------------------------------------------------------
# Step execution
# ---------------------------------------------------------------------------


def resolve_argv(run: Sequence[str]) -> list[str]:
    """Apply the documented argv[0] == 'python' -> sys.executable replacement."""

    argv = list(run)
    if argv and argv[0] == "python":
        argv[0] = sys.executable
    return argv


def _launch_executable(argv0: str) -> str | None:
    if os.path.dirname(argv0):
        return None
    return shutil.which(argv0)


if os.name == "nt":
    import ctypes as _ctypes

    class _WindowsJobBasicLimitInformation(_ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", _ctypes.c_int64),
            ("PerJobUserTimeLimit", _ctypes.c_int64),
            ("LimitFlags", _ctypes.c_uint32),
            ("MinimumWorkingSetSize", _ctypes.c_size_t),
            ("MaximumWorkingSetSize", _ctypes.c_size_t),
            ("ActiveProcessLimit", _ctypes.c_uint32),
            ("Affinity", _ctypes.c_size_t),
            ("PriorityClass", _ctypes.c_uint32),
            ("SchedulingClass", _ctypes.c_uint32),
        ]

    class _WindowsJobIOCounters(_ctypes.Structure):
        _fields_ = [
            ("ReadOperationCount", _ctypes.c_uint64),
            ("WriteOperationCount", _ctypes.c_uint64),
            ("OtherOperationCount", _ctypes.c_uint64),
            ("ReadTransferCount", _ctypes.c_uint64),
            ("WriteTransferCount", _ctypes.c_uint64),
            ("OtherTransferCount", _ctypes.c_uint64),
        ]

    class _WindowsJobExtendedLimitInformation(_ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _WindowsJobBasicLimitInformation),
            ("IoInfo", _WindowsJobIOCounters),
            ("ProcessMemoryLimit", _ctypes.c_size_t),
            ("JobMemoryLimit", _ctypes.c_size_t),
            ("PeakProcessMemoryUsed", _ctypes.c_size_t),
            ("PeakJobMemoryUsed", _ctypes.c_size_t),
        ]

    class _WindowsThreadEntry32(_ctypes.Structure):
        _fields_ = [
            ("dwSize", _ctypes.c_uint32),
            ("cntUsage", _ctypes.c_uint32),
            ("th32ThreadID", _ctypes.c_uint32),
            ("th32OwnerProcessID", _ctypes.c_uint32),
            ("tpBasePri", _ctypes.c_int32),
            ("tpDeltaPri", _ctypes.c_int32),
            ("dwFlags", _ctypes.c_uint32),
        ]

    _WINDOWS_KERNEL32: Any = None

    def _windows_kernel32() -> Any:
        """Load and prototype the kernel32 entry points used by the job runner."""

        global _WINDOWS_KERNEL32
        if _WINDOWS_KERNEL32 is not None:
            return _WINDOWS_KERNEL32
        k = _ctypes.WinDLL("kernel32", use_last_error=True)
        k.CreateJobObjectW.argtypes = [_ctypes.c_void_p, _ctypes.c_wchar_p]
        k.CreateJobObjectW.restype = _ctypes.c_void_p
        k.SetInformationJobObject.argtypes = [
            _ctypes.c_void_p,
            _ctypes.c_int,
            _ctypes.c_void_p,
            _ctypes.c_uint32,
        ]
        k.SetInformationJobObject.restype = _ctypes.c_int
        k.AssignProcessToJobObject.argtypes = [_ctypes.c_void_p, _ctypes.c_void_p]
        k.AssignProcessToJobObject.restype = _ctypes.c_int
        k.TerminateJobObject.argtypes = [_ctypes.c_void_p, _ctypes.c_uint32]
        k.TerminateJobObject.restype = _ctypes.c_int
        k.OpenProcess.argtypes = [_ctypes.c_uint32, _ctypes.c_int, _ctypes.c_uint32]
        k.OpenProcess.restype = _ctypes.c_void_p
        k.CloseHandle.argtypes = [_ctypes.c_void_p]
        k.CloseHandle.restype = _ctypes.c_int
        k.CreateToolhelp32Snapshot.argtypes = [_ctypes.c_uint32, _ctypes.c_uint32]
        k.CreateToolhelp32Snapshot.restype = _ctypes.c_void_p
        k.Thread32First.argtypes = [_ctypes.c_void_p, _ctypes.POINTER(_WindowsThreadEntry32)]
        k.Thread32First.restype = _ctypes.c_int
        k.Thread32Next.argtypes = [_ctypes.c_void_p, _ctypes.POINTER(_WindowsThreadEntry32)]
        k.Thread32Next.restype = _ctypes.c_int
        k.OpenThread.argtypes = [_ctypes.c_uint32, _ctypes.c_int, _ctypes.c_uint32]
        k.OpenThread.restype = _ctypes.c_void_p
        k.ResumeThread.argtypes = [_ctypes.c_void_p]
        k.ResumeThread.restype = _ctypes.c_uint32
        _WINDOWS_KERNEL32 = k
        return k

    class _WindowsJob:
        """One anonymous Job Object with KILL_ON_JOB_CLOSE for one step."""

        def __init__(self, handle: Any):
            self._handle = handle
            self.attached = False

        def assign(self, pid: int) -> bool:
            if not self._handle:
                return False
            k = _windows_kernel32()
            # AssignProcessToJobObject requires SET_QUOTA and TERMINATE access.
            hproc = k.OpenProcess(
                _WINDOWS_PROCESS_SET_QUOTA | _WINDOWS_PROCESS_TERMINATE, False, pid
            )
            if not hproc:
                return False
            try:
                ok = bool(k.AssignProcessToJobObject(self._handle, hproc))
            finally:
                k.CloseHandle(hproc)
            self.attached = ok
            return ok

        def terminate(self, exit_code: int = 1) -> bool:
            if not self._handle or not self.attached:
                return False
            return bool(_windows_kernel32().TerminateJobObject(self._handle, exit_code))

        def close(self) -> None:
            handle = self._handle
            if handle is None:
                return
            self._handle = None
            try:
                _windows_kernel32().CloseHandle(handle)
            except Exception:
                pass

    def _create_windows_job() -> _WindowsJob | None:
        """Create an anonymous kill-on-close job; None disables containment."""

        handle: Any = None
        try:
            k = _windows_kernel32()
            handle = k.CreateJobObjectW(None, None)
            if not handle:
                return None
            info = _WindowsJobExtendedLimitInformation()
            info.BasicLimitInformation.LimitFlags = _WINDOWS_JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            ok = k.SetInformationJobObject(
                handle,
                _WINDOWS_JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                _ctypes.cast(_ctypes.byref(info), _ctypes.c_void_p),
                _ctypes.sizeof(info),
            )
            if not ok:
                return None
            job = _WindowsJob(handle)
            handle = None  # ownership moves to the job wrapper
            return job
        except Exception:
            return None
        finally:
            if handle:
                try:
                    _windows_kernel32().CloseHandle(handle)
                except Exception:
                    pass

    def _resume_suspended_process(pid: int) -> bool:
        """Resume the initial thread of a process started with CREATE_SUSPENDED.

        The thread handle created by CPython Popen is not exposed, so enumerate
        the process's threads via the documented Toolhelp API and call
        ResumeThread on each.  A freshly created suspended process has only its
        initial thread.
        """

        snapshot: Any = None
        try:
            k = _windows_kernel32()
            snapshot = k.CreateToolhelp32Snapshot(_WINDOWS_TH32CS_SNAPTHREAD, 0)
            invalid_handle = _ctypes.c_void_p(-1).value
            if not snapshot or snapshot == invalid_handle:
                return False
            try:
                entry = _WindowsThreadEntry32()
                entry.dwSize = _ctypes.sizeof(entry)
                ok = k.Thread32First(snapshot, _ctypes.byref(entry))
                resumed = 0
                while ok:
                    if entry.th32OwnerProcessID == pid:
                        thread = k.OpenThread(
                            _WINDOWS_THREAD_SUSPEND_RESUME, False, entry.th32ThreadID
                        )
                        if thread:
                            try:
                                result = k.ResumeThread(thread)
                            finally:
                                k.CloseHandle(thread)
                            if result == 0xFFFFFFFF:
                                return False
                            resumed += 1
                    entry.dwSize = _ctypes.sizeof(entry)
                    ok = k.Thread32Next(snapshot, _ctypes.byref(entry))
                return resumed > 0
            finally:
                k.CloseHandle(snapshot)
        except Exception:
            return False


def _terminate_process_tree(proc: subprocess.Popen[Any]) -> None:
    """Best-effort fallback termination when the Windows job is unavailable."""

    if os.name == "nt":
        taskkill = shutil.which("taskkill")
        if taskkill is None:
            system_root = os.environ.get("SystemRoot") or os.environ.get("WINDIR")
            if system_root:
                candidate = Path(system_root) / "System32" / "taskkill.exe"
                if candidate.exists():
                    taskkill = str(candidate)
        if taskkill is not None:
            try:
                subprocess.run(
                    [taskkill, "/PID", str(proc.pid), "/T", "/F"],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=10.0,
                    check=False,
                )
            except (OSError, subprocess.TimeoutExpired):
                pass
        if proc.poll() is None:
            try:
                proc.kill()
            except OSError:
                pass
        return

    try:
        os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
    except (ProcessLookupError, PermissionError, OSError):
        if proc.poll() is None:
            try:
                proc.kill()
            except OSError:
                pass


def _format_timeout(seconds: float) -> str:
    return f"{seconds:g}s"


def execute_step(
    step: Step,
    *,
    log_path: Path,
    log_display: str,
    timeout_override: float | None = None,
) -> dict[str, Any]:
    """Execute one validated step and return its summary record."""

    argv = resolve_argv(step.run)
    timeout = timeout_override if timeout_override is not None else step.timeout_seconds
    started = time.monotonic()

    timed_out = False
    launch_hint: str | None = None
    proc: subprocess.Popen[Any] | None = None
    job: Any = None

    popen_kwargs: dict[str, Any] = {}
    if os.name == "nt":
        popen_kwargs["creationflags"] = (
            getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) | _WINDOWS_CREATE_SUSPENDED
        )
    else:
        popen_kwargs["start_new_session"] = True

    try:
        log_path.parent.mkdir(parents=True, exist_ok=True)
        if os.name == "nt":
            try:
                job = _create_windows_job()
            except Exception:
                job = None
        try:
            with open(log_path, "wb") as log_handle:
                try:
                    executable = _launch_executable(argv[0])
                    if executable is not None:
                        popen_kwargs["executable"] = executable
                    proc = subprocess.Popen(
                        argv,
                        cwd=str(step.cwd),
                        stdin=subprocess.DEVNULL,
                        stdout=log_handle,
                        stderr=subprocess.STDOUT,
                        **popen_kwargs,
                    )
                except FileNotFoundError:
                    if not step.cwd.is_dir():
                        launch_hint = f"working directory not found: {step.cwd_text}"
                    else:
                        launch_hint = f"command not found: {argv[0]}"
                except OSError as exc:
                    launch_hint = f"could not launch {argv[0]}: {type(exc).__name__}: {exc}"

                if proc is not None and os.name == "nt":
                    # Popen was asked for CREATE_SUSPENDED.  Assign to the job
                    # before the initial thread can resume, so every child it
                    # might create is already inside the job.
                    if job is not None:
                        try:
                            job.assign(proc.pid)
                        except Exception:
                            pass
                    resumed = False
                    try:
                        resumed = _resume_suspended_process(proc.pid)
                    except Exception:
                        resumed = False
                    if not resumed:
                        launch_hint = f"could not resume newly created process for {argv[0]}"
                        try:
                            proc.kill()
                        except OSError:
                            pass
                        try:
                            proc.wait(timeout=10.0)
                        except subprocess.TimeoutExpired:
                            pass

                if proc is not None and launch_hint is None:
                    try:
                        proc.wait(timeout=timeout)
                    except subprocess.TimeoutExpired:
                        timed_out = True
                        terminated_via_job = False
                        if job is not None and job.attached:
                            try:
                                terminated_via_job = job.terminate(1)
                            except Exception:
                                terminated_via_job = False
                        if not terminated_via_job:
                            _terminate_process_tree(proc)
                        try:
                            proc.wait(timeout=10.0)
                        except subprocess.TimeoutExpired:
                            try:
                                proc.kill()
                            except OSError:
                                pass
                            try:
                                proc.wait(timeout=10.0)
                            except subprocess.TimeoutExpired:
                                pass
        finally:
            # Closing the last Job handle triggers KILL_ON_JOB_CLOSE.  This
            # also cleans up descendants left behind after a normal exit.
            if job is not None:
                try:
                    job.close()
                except Exception:
                    pass
            if proc is not None and proc.poll() is None:
                try:
                    proc.kill()
                except OSError:
                    pass
    except OSError as exc:
        launch_hint = f"could not create or access log for {step.id}: {type(exc).__name__}: {exc}"

    elapsed = round(time.monotonic() - started, 6)

    try:
        log_text = _decode(log_path.read_bytes()) if log_path.exists() else ""
    except OSError:
        log_text = ""

    parsed_counts: dict[str, int] | None = None
    if step.expect_tests and launch_hint is None:
        parsed_counts = parse_test_counts(log_text, step.kind)
    counts: dict[str, int] | None
    if step.expect_tests:
        counts = dict(parsed_counts) if parsed_counts is not None else _zeros_for_test_step()
    else:
        counts = None

    error_hint: str | None = None

    if launch_hint is not None:
        status = "environment_error"
        exit_code: int | None = None
        error_hint = launch_hint
    elif timed_out:
        status = "timed_out"
        exit_code = proc.returncode if proc is not None else None
        clue = extract_error_hint(log_text)
        error_hint = f"timed out after {_format_timeout(float(timeout))}"
        if clue:
            error_hint += f"; last log clue: {clue}"
    elif proc is None:
        status = "environment_error"
        exit_code = None
        error_hint = launch_hint or "process was not started"
    elif proc.returncode != 0:
        status = "failed"
        exit_code = proc.returncode
        clue = extract_error_hint(log_text)
        error_hint = clue or f"exit code {exit_code} with no diagnostic output captured"
    elif step.expect_tests and counts is not None and counts["passed"] == 0:
        status = "failed"
        exit_code = proc.returncode
        if parsed_counts is None:
            error_hint = (
                "expect_tests is true, but no cargo/libtest or Node test summary was parsed "
                "(passed=0); refusing to treat a zero-test run as success"
            )
        else:
            error_hint = (
                "expect_tests is true, but parsed passed=0 "
                f"(failed={counts['failed']}, ignored={counts['ignored']}, cancelled={counts['cancelled']}); "
                "refusing to treat a zero-test run as success"
            )
    elif step.expect_tests and counts is not None and (counts["failed"] > 0 or counts["cancelled"] > 0):
        status = "failed"
        exit_code = proc.returncode
        error_hint = (
            f"test summary reports failed={counts['failed']}, cancelled={counts['cancelled']} "
            f"despite exit code {exit_code}"
        )
    else:
        status = "passed"
        exit_code = proc.returncode

    record: dict[str, Any] = {
        "id": step.id,
        "argv": argv,
        "kind": step.kind,
        "features": list(step.features),
        "exit_code": exit_code,
        "status": status,
        "duration_s": elapsed,
        "counts": counts,
        "log": log_display,
    }
    if status != "passed" and error_hint:
        record["error_hint"] = error_hint
    return record


# ---------------------------------------------------------------------------
# Human-readable summary
# ---------------------------------------------------------------------------


def _md_escape(value: Any) -> str:
    text = str(value).replace("\r\n", "\n").replace("\r", "\n")
    text = text.replace("|", "\\|").replace("\n", "<br>")
    return text


def _md_code(value: Any) -> str:
    text = str(value).replace("\r\n", " ").replace("\n", " ").replace("\r", " ")
    if "`" not in text:
        return f"`{text}`"
    return "`` " + text + " ``"


def build_summary_markdown(
    summary: dict[str, Any],
    allowed_failure_ids: Iterable[str] | None = None,
) -> str:
    """Render the human-readable sibling of the JSON summary."""

    allowed = set(allowed_failure_ids or ())
    lines: list[str] = []
    lines.append(f"# CI gate summary: {_md_code(summary.get('layer', ''))}")
    lines.append("")
    lines.append(f"- **Outcome:** {_md_code(summary.get('outcome', ''))}")
    lines.append(f"- **Layer:** {_md_code(summary.get('layer', ''))}")
    lines.append(f"- **Started (UTC):** {_md_code(summary.get('started_at', ''))}")
    lines.append(f"- **Finished (UTC):** {_md_code(summary.get('finished_at', ''))}")
    lines.append(f"- **Duration (s):** {float(summary.get('duration_s', 0.0)):.3f}")
    commit_text = summary.get('repo_commit_sha') if summary.get('repo_commit_sha') is not None else 'unavailable'
    branch_text = summary.get('branch') if summary.get('branch') is not None else 'detached HEAD or unavailable'
    lines.append(f"- **Commit:** {_md_code(commit_text)}")
    lines.append(f"- **Branch:** {_md_code(branch_text)}")
    dirty = summary.get("working_tree_dirty")
    lines.append(f"- **Working tree dirty:** {_md_code('unknown' if dirty is None else str(bool(dirty)).lower())}")

    platform_info = summary.get("platform") or {}
    platform_text = f"{platform_info.get('system', '?')} {platform_info.get('release', '?')} ({platform_info.get('machine', '?')})"
    lines.append(f"- **Platform:** {_md_code(platform_text)}")

    features = summary.get("features") or []
    if features:
        lines.append("- **Features:** " + ", ".join(_md_code(item) for item in features))
    else:
        lines.append("- **Features:** _none_")
    lines.append("")

    lines.append("## Toolchain")
    lines.append("")
    toolchain = summary.get("toolchain") or {}
    for name in TOOLCHAIN_TOOLS:
        version = toolchain.get(name)
        if version is None:
            lines.append(f"- **{name}:** _not available_")
        else:
            lines.append(f"- **{name}:** {_md_code(version)}")
    lines.append("")

    lines.append("## Steps")
    lines.append("")
    if summary.get("steps"):
        lines.append("| # | Step | Kind | Result | Exit | Duration (s) | Passed | Failed | Ignored | Cancelled | Log |")
        lines.append("| ---: | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
        for index, step in enumerate(summary.get("steps", []), start=1):
            counts = step.get("counts")
            if counts is None:
                count_cells = ["-", "-", "-", "-"]
            else:
                count_cells = [
                    str(counts.get("passed", 0)),
                    str(counts.get("failed", 0)),
                    str(counts.get("ignored", 0)),
                    str(counts.get("cancelled", 0)),
                ]
            status = str(step.get("status", ""))
            result_text = status + (" (allow_failure)" if step.get("id") in allowed and status != "passed" else "")
            exit_value = "-" if step.get("exit_code") is None else str(step.get("exit_code"))
            cells = [
                str(index),
                _md_escape(step.get("id", "")),
                _md_escape(step.get("kind", "")),
                _md_escape(result_text),
                _md_escape(exit_value),
                f"{float(step.get('duration_s', 0.0)):.3f}",
                *count_cells,
                _md_escape(step.get("log", "")),
            ]
            lines.append("| " + " | ".join(cells) + " |")
    else:
        lines.append("_No steps were executed._")
    lines.append("")

    totals = summary.get("totals") or {}
    lines.append(
        f"**Totals:** passed={totals.get('passed', 0)}, failed={totals.get('failed', 0)}, "
        f"ignored={totals.get('ignored', 0)}, steps={totals.get('steps', 0)}"
    )
    lines.append("")

    diagnostics = [step for step in summary.get("steps", []) if step.get("error_hint")]
    if diagnostics:
        lines.append("## Diagnostics")
        lines.append("")
        for step in diagnostics:
            exit_text = "null" if step.get("exit_code") is None else str(step.get("exit_code"))
            lines.append(
                f"- **{_md_escape(step.get('id', ''))}** — {_md_code(step.get('status', ''))}, "
                f"exit_code={exit_text}: {_md_escape(step.get('error_hint', ''))} "
                f"(log: {_md_escape(step.get('log', ''))})"
            )
        lines.append("")

    return "\n".join(lines).rstrip() + "\n"


# ---------------------------------------------------------------------------
# Selection, printing, orchestration
# ---------------------------------------------------------------------------


def select_steps(layer: Layer, steps_arg: str | None) -> list[Step]:
    """Return steps in manifest order after applying --steps."""

    if steps_arg is None:
        return list(layer.steps)
    tokens = [part.strip() for part in steps_arg.split(",") if part.strip()]
    if not tokens:
        raise CliError("--steps requires one or more comma-separated step ids")
    known = {step.id for step in layer.steps}
    unknown = [token for token in tokens if token not in known]
    if unknown:
        available = ", ".join(step.id for step in layer.steps)
        raise CliError(
            f"unknown step id(s) for layer {layer.name!r}: {', '.join(unknown)} (available: {available})"
        )
    wanted = set(tokens)
    return [step for step in layer.steps if step.id in wanted]


def _format_features(features: Sequence[str]) -> str:
    return ",".join(features) if features else "-"


def print_listing(manifest: Manifest, layer_name: str | None = None, steps_arg: str | None = None) -> None:
    if layer_name is not None and layer_name not in manifest.layers:
        available = ", ".join(manifest.layers)
        raise CliError(f"unknown layer {layer_name!r} (available: {available})")
    if steps_arg is not None and layer_name is None:
        raise CliError("--steps with --list requires --layer")
    names = [layer_name] if layer_name is not None else list(manifest.layers)
    for name in names:
        layer = manifest.layers[name]
        _safe_print(f"LAYER {layer.name}: {' '.join(layer.description.splitlines())}")
        steps = select_steps(layer, steps_arg) if steps_arg is not None else list(layer.steps)
        for step in steps:
            timeout_text = "-" if step.timeout_seconds is None else f"{step.timeout_seconds:g}s"
            _safe_print(
                f"  STEP {step.id}  kind={step.kind}  features={_format_features(step.features)}  "
                f"expect_tests={str(step.expect_tests).lower()}  timeout={timeout_text}  "
                f"allow_failure={str(step.allow_failure).lower()}  cwd={step.cwd_text}"
            )
            _safe_print("    argv=" + json.dumps(resolve_argv(step.run), ensure_ascii=False))


def print_dry_run(layer: Layer, steps: Sequence[Step], timeout_override: float | None) -> None:
    _safe_print(
        f"DRY RUN layer={layer.name} steps={len(steps)} "
        f"timeout_override={'-' if timeout_override is None else _format_timeout(timeout_override)} (nothing executed)"
    )
    for step in steps:
        effective_timeout = timeout_override if timeout_override is not None else step.timeout_seconds
        timeout_text = "-" if effective_timeout is None else _format_timeout(effective_timeout)
        _safe_print(
            f"  STEP {step.id}  kind={step.kind}  features={_format_features(step.features)}  "
            f"expect_tests={str(step.expect_tests).lower()}  timeout={timeout_text}  cwd={step.cwd_text}"
        )
        _safe_print("    argv=" + json.dumps(resolve_argv(step.run), ensure_ascii=False))


def _print_step_result(step: Step, record: dict[str, Any]) -> None:
    status = record["status"]
    log_display = record["log"]
    duration = record["duration_s"]
    if status == "passed":
        counts = record.get("counts")
        suffix = ""
        if counts is not None:
            suffix = (
                f" passed={counts['passed']} failed={counts['failed']} "
                f"ignored={counts['ignored']} cancelled={counts['cancelled']}"
            )
        _safe_print(f"PASS  {step.id}  duration_s={duration}{suffix}  log={log_display}", flush=True)
        return

    label = {"failed": "FAILED", "timed_out": "TIMEOUT", "environment_error": "ENVIRONMENT_ERROR"}.get(status, status.upper())
    if step.allow_failure:
        label += " (allow_failure)"
    exit_text = "null" if record["exit_code"] is None else str(record["exit_code"])
    _safe_print(
        f"{label}  step={step.id}  status={status}  exit_code={exit_text}  "
        f"duration_s={duration}  log={log_display}",
        flush=True,
    )
    _safe_print(f"  clue: {record.get('error_hint', 'no diagnostic captured')}", flush=True)


def _overall_outcome(records: Sequence[dict[str, Any]], allowed_ids: set[str]) -> str:
    outcome = "passed"
    for record in records:
        if record["id"] in allowed_ids:
            continue
        status = record["status"]
        if _SEVERITY[status] > _SEVERITY[outcome]:
            outcome = status
    return outcome


def _exit_code_for_outcome(outcome: str) -> int:
    if outcome == "passed":
        return 0
    if outcome == "environment_error":
        return 2
    return 1


def _display_path(path: Path, repo_root: Path) -> str:
    resolved = path.resolve()
    try:
        return resolved.relative_to(repo_root).as_posix()
    except ValueError:
        return str(resolved)


def _write_text(path: Path, text: str) -> None:
    with open(path, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(text)


def execute_gate(
    *,
    layer: Layer,
    selected_steps: Sequence[Step],
    repo_root: Path,
    output_dir: Path,
    keep_going: bool,
    timeout_override: float | None,
) -> int:
    """Run selected steps, write both summaries, and return the process exit code."""

    started_at = _now_utc()
    run_started = time.monotonic()

    git_info = collect_git_info(repo_root)
    toolchain = detect_toolchain()
    platform_info = {
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
    }

    log_dir = output_dir / "logs" / layer.name
    try:
        log_dir.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        _safe_print(f"run_gate: error: cannot create log directory {log_dir}: {exc}", file=sys.stderr)
        return 2

    records: list[dict[str, Any]] = []
    allowed_ids: set[str] = set()
    for step in selected_steps:
        log_path = log_dir / f"{step.id}.log"
        log_display = _display_path(log_path, repo_root)
        _safe_print(f"RUN   {layer.name}/{step.id}  kind={step.kind}", flush=True)
        try:
            record = execute_step(
                step,
                log_path=log_path,
                log_display=log_display,
                timeout_override=timeout_override,
            )
        except Exception as exc:
            record = {
                "id": step.id,
                "argv": resolve_argv(step.run),
                "kind": step.kind,
                "features": list(step.features),
                "exit_code": None,
                "status": "environment_error",
                "duration_s": 0.0,
                "counts": _zeros_for_test_step() if step.expect_tests else None,
                "log": log_display,
                "error_hint": f"runner could not execute step: {type(exc).__name__}: {exc}",
            }
        records.append(record)
        if record["status"] != "passed" and step.allow_failure:
            allowed_ids.add(step.id)
        _print_step_result(step, record)
        if record["status"] != "passed" and not step.allow_failure and not keep_going:
            break

    outcome = _overall_outcome(records, allowed_ids)
    finished_at = _now_utc()
    duration_s = round(time.monotonic() - run_started, 6)

    totals = {
        "passed": sum(record["counts"]["passed"] for record in records if record["counts"] is not None),
        "failed": sum(record["counts"]["failed"] for record in records if record["counts"] is not None),
        "ignored": sum(record["counts"]["ignored"] for record in records if record["counts"] is not None),
        "steps": len(records),
    }
    features = sorted({feature for record in records for feature in record["features"]})

    summary: dict[str, Any] = {
        "schema": SUMMARY_SCHEMA,
        "layer": layer.name,
        "repo_commit_sha": git_info["sha"],
        "branch": git_info["branch"],
        "working_tree_dirty": git_info["dirty"],
        "platform": platform_info,
        "toolchain": toolchain,
        "started_at": started_at,
        "finished_at": finished_at,
        "duration_s": duration_s,
        "outcome": outcome,
        "steps": records,
        "totals": totals,
        "features": features,
        "git": {"sha": git_info["sha"], "branch": git_info["branch"], "dirty": git_info["dirty"]},
    }

    json_path = output_dir / f"{layer.name}-summary.json"
    md_path = output_dir / f"{layer.name}-summary.md"
    try:
        output_dir.mkdir(parents=True, exist_ok=True)
        json_text = json.dumps(summary, ensure_ascii=False, indent=2) + "\n"
        _write_text(json_path, json_text)
        markdown = build_summary_markdown(summary, allowed_failure_ids=sorted(allowed_ids))
        _write_text(md_path, markdown)
    except OSError as exc:
        _safe_print(f"run_gate: error: cannot write summary under {output_dir}: {exc}", file=sys.stderr)
        return 2

    exit_code = _exit_code_for_outcome(outcome)
    _safe_print(
        f"SUMMARY layer={layer.name} outcome={outcome} exit_code={exit_code} steps={len(records)} "
        f"passed={totals['passed']} failed={totals['failed']} ignored={totals['ignored']} "
        f"duration_s={duration_s}"
    )
    _safe_print(f"  json={_display_path(json_path, repo_root)}")
    _safe_print(f"  md={_display_path(md_path, repo_root)}")
    return exit_code


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def positive_timeout(value: str) -> float:
    try:
        number = float(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"must be a positive number of seconds, got {value!r}") from exc
    if not math.isfinite(number) or number <= 0:
        raise argparse.ArgumentTypeError(f"must be a positive finite number of seconds, got {value!r}")
    return number


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="run_gate.py",
        allow_abbrev=False,
        description="Run one HyperReactor layered CI gate and emit JSON + Markdown summaries.",
    )
    parser.add_argument("--layer", metavar="NAME", help="layer to run (required unless --list is used)")
    parser.add_argument(
        "--manifest",
        metavar="PATH",
        default=DEFAULT_MANIFEST,
        help=f"manifest path, relative to the git root (default: {DEFAULT_MANIFEST})",
    )
    parser.add_argument(
        "--output-dir",
        metavar="DIR",
        default=DEFAULT_OUTPUT_DIR,
        help=f"summary/log directory, relative to the git root (default: {DEFAULT_OUTPUT_DIR})",
    )
    parser.add_argument("--keep-going", action="store_true", help="continue after failed steps")
    parser.add_argument("--steps", metavar="ID,ID", help="comma-separated subset of step ids, in manifest order")
    parser.add_argument("--dry-run", action="store_true", help="print planned steps/argv without executing or writing")
    parser.add_argument("--list", action="store_true", help="list layers and steps without executing")
    parser.add_argument(
        "--step-timeout",
        metavar="N",
        type=positive_timeout,
        help="override timeout_seconds for every selected step (positive seconds)",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    _configure_streams()
    parser = build_parser()
    args = parser.parse_args(argv)

    try:
        repo_root = find_repo_root()
    except OSError as exc:
        _safe_print(f"run_gate: error: cannot determine working directory: {exc}", file=sys.stderr)
        return 2
    if repo_root is None:
        _safe_print(
            "run_gate: error: not inside a git work tree (could not locate a repository root)",
            file=sys.stderr,
        )
        return 2

    manifest_path = resolve_cli_path(repo_root, args.manifest)
    try:
        manifest = load_manifest(manifest_path, repo_root)
    except ManifestError as exc:
        _safe_print(f"run_gate: manifest error: {exc}", file=sys.stderr)
        return 2

    if args.list:
        try:
            print_listing(manifest, layer_name=args.layer, steps_arg=args.steps)
        except CliError as exc:
            _safe_print(f"run_gate: error: {exc}", file=sys.stderr)
            return 2
        return 0

    if args.layer is None:
        _safe_print("run_gate: error: --layer NAME is required (or use --list)", file=sys.stderr)
        return 2
    if args.layer not in manifest.layers:
        available = ", ".join(manifest.layers)
        _safe_print(
            f"run_gate: error: unknown layer {args.layer!r} (available: {available})",
            file=sys.stderr,
        )
        return 2

    layer = manifest.layers[args.layer]
    try:
        selected = select_steps(layer, args.steps)
    except CliError as exc:
        _safe_print(f"run_gate: error: {exc}", file=sys.stderr)
        return 2

    if args.dry_run:
        print_dry_run(layer, selected, args.step_timeout)
        return 0

    if not str(args.output_dir).strip():
        _safe_print("run_gate: error: --output-dir must not be empty", file=sys.stderr)
        return 2
    output_dir = resolve_cli_path(repo_root, args.output_dir)
    try:
        return execute_gate(
            layer=layer,
            selected_steps=selected,
            repo_root=repo_root,
            output_dir=output_dir,
            keep_going=args.keep_going,
            timeout_override=args.step_timeout,
        )
    except Exception as exc:
        _safe_print(f"run_gate: internal error: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
