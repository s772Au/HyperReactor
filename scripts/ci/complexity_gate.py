#!/usr/bin/env python3
"""Complexity anti-growth ratchet for non-test production Rust code.

The gate runs one locked, all-features Clippy pass for the normal kernel
library and binary targets (--lib --bins) from the repository root with two
allow-by-default complexity lints explicitly enabled, and counts warnings.
Building only the normal lib/bin targets leaves cfg(test) unset, so inline
#[cfg(test)] tests, test module files, test harnesses, integration tests,
benches and examples do not emit diagnostics for this measurement. Only
diagnostics whose primary span (or, through std macros, whose expansion call
site) resolves inside kernel/src/** are in scope. Counts are keyed by
repository-relative file and lint code, never by line number, and compared with
scripts/ci/complexity-baseline.json.

Ratchet rules
-------------
* The baseline records existing legacy complexity debt; it is not a target to
  raise. Any (file, lint) count above the baseline fails with exit 1, even when
  the overall total decreased.
* Decreases pass but never refresh the baseline on their own.
* A different rustc/cargo version is reported as a warning and still compared
  against the recorded counts; only an explicit --update-baseline rewrites the
  baseline.
* Cargo failure, invalid or duplicate-key JSON, unknown lint diagnostics and
  zero in-scope complexity diagnostics all fail closed with exit 2. A silently
  ineffective lint invocation must never look like "no debt".
* Per-lint zero guard: when the baseline records a positive count for a lint,
  that lint must emit at least one in-scope diagnostic. A run where only the
  other measured lint is non-zero fails with exit 2; accepting zero requires a
  reviewed --update-baseline that records zero for that lint.
* Thresholds are pinned by a generated temporary clippy.toml passed through
  CLIPPY_CONF_DIR on every run, so a repository or inherited clippy.toml file
  cannot silently change too-many-lines-threshold or
  cognitive-complexity-threshold. The controlled config keys, thresholds and
  content digest are recorded in the report.
* --update-baseline only rewrites the canonical default baseline path, is
  rejected together with --baseline, validates an existing baseline before
  measuring, and never overwrites the old file when the atomic write fails.

Limits
------
The scope filter is path-based on top of production target selection:
kernel/tests/** and kernel/examples/** are excluded. The invocation builds only
the normal lib and bin targets without test cfg, so #[cfg(test)] items, test
modules and test harnesses under kernel/src/** are not compiled and cannot
contribute; this guarantee comes from Cargo target selection, not from
span-to-item analysis. Code compiled into the normal lib/bin build is
production for this ratchet even when tests are its main callers. Test targets
remain covered by the ordinary all-targets Clippy gate, not by this baseline.
Clippy lint attributes such as #[allow(clippy::too_many_lines)] can suppress a diagnostic
and therefore show up as a decrease; reviewers must reject new allows for the
measured lints. The thresholds (too-many-lines-threshold 100,
cognitive-complexity-threshold 25) are the Clippy defaults and are not tuned
per module.

This module imports quality_gate for strict JSON helpers, span attribution and
atomic file writes; it does not modify it or change the Clippy baseline.
Exit codes: 0 = pass, 1 = count above baseline, 2 = tool/precondition error.
Only the Python standard library is used.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any, Sequence

import quality_gate as qg

EXIT_OK = 0
EXIT_OVER_BASELINE = 1
EXIT_TOOL_ERROR = 2

REPORT_SCHEMA = "hyperreactor-complexity-gate-v1"
BASELINE_SCHEMA = "hyperreactor-complexity-baseline-v1"
DEFAULT_BASELINE = "scripts/ci/complexity-baseline.json"
SCOPE_PREFIX = "kernel/src/"
SCOPE_DESCRIPTION = "kernel/src/**"

# (lint code, Clippy threshold, unit). Both lints are allow-by-default and are
# enabled with -W on the command line; the thresholds are Clippy defaults. They
# were verified against Rust/Cargo 1.99.0 (clippy 0.1.99).
MEASURED_LINTS: tuple[tuple[str, int, str], ...] = (
    ("clippy::too_many_lines", 100, "lines"),
    ("clippy::cognitive_complexity", 25, "cognitive score"),
)
LINT_CODES = tuple(code for code, _threshold, _unit in MEASURED_LINTS)
LINT_THRESHOLDS = {code: threshold for code, threshold, _unit in MEASURED_LINTS}

# Clippy config keys for the measured thresholds. They are written to a
# generated clippy.toml in a temporary directory and selected with
# CLIPPY_CONF_DIR, which Clippy consults before CARGO_MANIFEST_DIR and the
# current directory. This keeps repository or inherited clippy.toml files from
# changing the ratchet thresholds. Verified on clippy 0.1.99 (Rust 1.99.0).
CLIPPY_CONFIG_ENV = "CLIPPY_CONF_DIR"
CLIPPY_CONFIG_FILENAME = "clippy.toml"
CLIPPY_CONFIG_KEYS = {
    "clippy::too_many_lines": "too-many-lines-threshold",
    "clippy::cognitive_complexity": "cognitive-complexity-threshold",
}

# Production-only target selection for the ratchet. --all-targets also builds
# the library and binary test harnesses (enabling cfg(test) and reporting every
# production lib/bin diagnostic a second time), plus integration tests, benches
# and examples. --lib --bins builds the normal non-test library and binary
# targets once each, which is the non-test production measurement.
COMPLEXITY_TARGET_ARGS = ["--lib", "--bins"]

# The exact invocation used for the ratchet. Lint names after "--" are passed
# to Clippy/rustc; unknown names would otherwise only produce a warning.
COMPLEXITY_CLIPPY_ARGS = [
    "clippy",
    "--locked",
    "--all-features",
    *COMPLEXITY_TARGET_ARGS,
    "--manifest-path", "kernel/Cargo.toml",
    "--message-format=json",
    "--",
    *[flag for code in LINT_CODES for flag in ("-W", code)],
]

UNKNOWN_LINT_CODES = {"E0602", "unknown_lints", "rustc::unknown_lints", "clippy::unknown_lints"}
_HEX_SHA = re.compile(r"^[0-9a-f]{40}$")

GateError = qg.GateError


# ---------------------------------------------------------------------------
# Strict JSON scanning and diagnostic counting
# ---------------------------------------------------------------------------

def _is_unknown_lint_message(message: dict[str, Any]) -> bool:
    code = qg.normalize_lint_code(message.get("code"))
    if code in UNKNOWN_LINT_CODES:
        return True
    for field in ("message", "rendered"):
        text = message.get(field)
        if isinstance(text, str) and "unknown lint" in text.lower():
            return True
    return False


def scan_compiler_messages(raw_stdout: str) -> dict[str, Any]:
    """Validate cargo JSON strictly and record unknown-lint diagnostics.

    Every non-blank stdout line must be one JSON object. Malformed JSON,
    duplicate object keys and non-object lines raise GateError (exit 2).
    Unknown lint diagnostics are collected because rustc reports them as
    warnings with code E0602 and no span, while cargo still exits 0; the gate
    turns them into a hard failure.
    """
    unknown: list[dict[str, Any]] = []
    compiler_messages = 0
    for number, line in enumerate(raw_stdout.splitlines(), 1):
        if not line.strip():
            continue
        try:
            obj = json.loads(line, object_pairs_hook=qg._object_pairs_without_duplicates)
        except qg._DuplicateJSONKeyError as exc:
            raise GateError(
                f"cargo clippy output line {number} repeats JSON key {exc.key!r}"
            ) from exc
        except (json.JSONDecodeError, ValueError) as exc:
            raise GateError(f"cargo clippy emitted invalid JSON on line {number}: {exc}") from exc
        if not isinstance(obj, dict):
            raise GateError(f"cargo clippy emitted non-object JSON on line {number}")
        if obj.get("reason") != "compiler-message":
            continue
        message = obj.get("message")
        if not isinstance(message, dict):
            raise GateError(f"compiler-message on line {number} has no message object")
        compiler_messages += 1
        if _is_unknown_lint_message(message):
            unknown.append({
                "line": number,
                "level": message.get("level"),
                "code": qg.normalize_lint_code(message.get("code")),
                "message": message.get("message"),
            })
    return {"compiler_messages": compiler_messages, "unknown_lints": unknown}


def _per_lint_totals(counts: dict[str, int]) -> dict[str, int]:
    totals = {code: 0 for code in LINT_CODES}
    for key, value in counts.items():
        _path, code = key.rsplit("|", 1)
        if code in totals:
            totals[code] += int(value)
    return totals


def complexity_counts_from_json(
    raw_stdout: str, repo_root: Path
) -> tuple[dict[str, int], dict[str, Any]]:
    """Count measured complexity warnings inside kernel/src/**, keyed by file+lint.

    Span attribution is delegated to quality_gate.clippy_counts_from_json:
    primary in-repo spans win, std-macro expansion call sites are followed,
    and external dependency/toolchain spans are ignored. This function then
    keeps only the two measured lints and production paths under kernel/src/.
    All other lints and out-of-scope paths are counted in stats for evidence,
    never in the baseline.
    """
    scan = scan_compiler_messages(raw_stdout)
    all_counts, raw_stats = qg.clippy_counts_from_json(raw_stdout, Path(repo_root))
    if raw_stats.get("invalid_json_lines", 0):
        raise GateError(
            "internal error: quality_gate counted invalid JSON lines after strict validation"
        )
    counts: dict[str, int] = {}
    out_of_scope_complexity = 0
    other_lints = 0
    for key, value in all_counts.items():
        relative, code = key.rsplit("|", 1)
        if code not in LINT_THRESHOLDS:
            other_lints += value
            continue
        if not relative.startswith(SCOPE_PREFIX):
            out_of_scope_complexity += value
            continue
        counts[key] = int(value)
    stats: dict[str, Any] = {
        "compiler_messages": scan["compiler_messages"],
        "warnings": raw_stats["warnings"],
        "counted_in_scope": sum(counts.values()),
        "keys_in_scope": len(counts),
        "out_of_scope_complexity": out_of_scope_complexity,
        "other_lints": other_lints,
        "unattributed": raw_stats["unattributed"],
        "ignored_non_repo": raw_stats["ignored_non_repo"],
        "invalid_json_lines": 0,
        "unknown_lints": scan["unknown_lints"],
    }
    return dict(sorted(counts.items())), stats


# ---------------------------------------------------------------------------
# Baseline document, loading and validation
# ---------------------------------------------------------------------------

def build_complexity_baseline(
    counts: dict[str, int],
    rustc_version: str,
    cargo_version: str,
    *,
    measured_sha: str | None = None,
) -> dict[str, Any]:
    clean = {key: int(value) for key, value in sorted(counts.items()) if int(value) > 0}
    return {
        "schema": BASELINE_SCHEMA,
        "recorded_with": {"rustc": rustc_version, "cargo": cargo_version},
        "measured_sha": measured_sha,
        "scope": SCOPE_DESCRIPTION,
        "lints": list(LINT_CODES),
        "thresholds": dict(LINT_THRESHOLDS),
        "total": sum(clean.values()),
        "counts": clean,
    }


def load_complexity_baseline(path: Path) -> dict[str, Any]:
    path = Path(path)
    try:
        raw = path.read_bytes()
    except FileNotFoundError as exc:
        raise GateError(
            f"complexity baseline not found: {path}. Record one explicitly with --update-baseline after reviewing current diagnostics"
        ) from exc
    except OSError as exc:
        raise GateError(f"cannot read complexity baseline {path}: {exc}") from exc
    try:
        data = json.loads(
            raw.decode("utf-8-sig"),
            object_pairs_hook=qg._object_pairs_without_duplicates,
        )
    except qg._DuplicateJSONKeyError as exc:
        raise GateError(f"invalid complexity baseline {path}: duplicate JSON object key {exc.key!r}") from exc
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise GateError(f"invalid JSON in complexity baseline {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise GateError(f"invalid complexity baseline {path}: expected a JSON object")
    if data.get("schema") != BASELINE_SCHEMA:
        raise GateError(
            f"unsupported complexity baseline schema in {path}: expected {BASELINE_SCHEMA!r}, got {data.get('schema')!r}"
        )
    counts = data.get("counts")
    if not isinstance(counts, dict):
        raise GateError(f"invalid complexity baseline {path}: counts must be an object")
    for key, value in counts.items():
        if not isinstance(key, str) or "|" not in key:
            raise GateError(f"invalid complexity baseline {path}: bad counts key {key!r}")
        relative, code = key.rsplit("|", 1)
        if not relative or not code:
            raise GateError(f"invalid complexity baseline {path}: bad counts key {key!r}")
        if code not in LINT_THRESHOLDS:
            raise GateError(
                f"invalid complexity baseline {path}: count key {key!r} names an unmeasured lint"
            )
        if not relative.startswith(SCOPE_PREFIX):
            raise GateError(
                f"invalid complexity baseline {path}: count key {key!r} is outside {SCOPE_DESCRIPTION}"
            )
        if "\\" in relative or ".." in relative.split("/"):
            raise GateError(
                f"invalid complexity baseline {path}: count key {key!r} is not a normalized repository path"
            )
        if type(value) is not int or value < 0:
            raise GateError(
                f"invalid complexity baseline {path}: count for {key!r} must be a non-negative integer"
            )
    recorded = data.get("recorded_with")
    if (
        not isinstance(recorded, dict)
        or not isinstance(recorded.get("rustc"), str)
        or not isinstance(recorded.get("cargo"), str)
    ):
        raise GateError(
            f"invalid complexity baseline {path}: recorded_with must contain string rustc and cargo versions"
        )
    total = data.get("total")
    expected_total = sum(counts.values())
    if type(total) is not int or total != expected_total:
        raise GateError(
            f"invalid complexity baseline {path}: total ({total!r}) must equal the sum of counts ({expected_total})"
        )
    if total <= 0:
        raise GateError(
            f"invalid complexity baseline {path}: total must be positive; zero-diagnostic baselines are refused"
        )
    scope = data.get("scope")
    if scope is not None and scope != SCOPE_DESCRIPTION:
        raise GateError(
            f"invalid complexity baseline {path}: scope must be {SCOPE_DESCRIPTION!r}, got {scope!r}"
        )
    lints = data.get("lints")
    if lints is not None and lints != list(LINT_CODES):
        raise GateError(
            f"invalid complexity baseline {path}: lints must be {list(LINT_CODES)!r}, got {lints!r}"
        )
    thresholds = data.get("thresholds")
    if thresholds is not None and thresholds != LINT_THRESHOLDS:
        raise GateError(
            f"invalid complexity baseline {path}: thresholds must be {LINT_THRESHOLDS!r}, got {thresholds!r}"
        )
    measured_sha = data.get("measured_sha")
    if measured_sha is not None and (
        not isinstance(measured_sha, str) or not _HEX_SHA.fullmatch(measured_sha)
    ):
        raise GateError(
            f"invalid complexity baseline {path}: measured_sha must be null or a 40-character lowercase hex SHA"
        )
    return data


# ---------------------------------------------------------------------------
# Cargo orchestration
# ---------------------------------------------------------------------------

def _head_sha(repo_root: Path) -> str | None:
    try:
        result = qg._run_process(
            ["git", "--no-optional-locks", "rev-parse", "--verify", "HEAD"], repo_root
        )
    except GateError:
        return None
    if result.returncode != 0:
        return None
    value = qg._decode(result.stdout).strip()
    return value if _HEX_SHA.fullmatch(value) else None


def controlled_clippy_config_text() -> str:
    """Return the exact generated clippy.toml used for every measurement."""
    lines = ["# Generated by scripts/ci/complexity_gate.py; thresholds are pinned."]
    for code in LINT_CODES:
        lines.append(f"{CLIPPY_CONFIG_KEYS[code]} = {LINT_THRESHOLDS[code]}")
    return "\n".join(lines) + "\n"


def controlled_clippy_config_info() -> dict[str, Any]:
    """Describe the controlled Clippy configuration for reports and --list."""
    text = controlled_clippy_config_text()
    return {
        "source": "controlled temporary directory",
        "env_var": CLIPPY_CONFIG_ENV,
        "filename": CLIPPY_CONFIG_FILENAME,
        "keys": {code: CLIPPY_CONFIG_KEYS[code] for code in LINT_CODES},
        "thresholds": dict(LINT_THRESHOLDS),
        "sha256": hashlib.sha256(text.encode("utf-8")).hexdigest(),
    }


def _run_clippy_with_controlled_config(
    repo_root: Path, command: Sequence[str]
) -> tuple[Any, dict[str, Any]]:
    """Run cargo clippy with CLIPPY_CONF_DIR pointing at a generated clippy.toml.

    Clippy searches CLIPPY_CONF_DIR before CARGO_MANIFEST_DIR and the current
    directory, so repository or inherited clippy.toml settings cannot change
    the measured thresholds. The temporary directory is removed after cargo
    exits, including on failure.
    """
    config_info = controlled_clippy_config_info()
    config_bytes = controlled_clippy_config_text().encode("utf-8")
    try:
        temporary = tempfile.TemporaryDirectory(prefix="hyperreactor-clippy-conf-")
    except OSError as exc:
        raise GateError(f"cannot create controlled Clippy configuration directory: {exc}") from exc
    try:
        conf_dir = Path(temporary.name)
        try:
            (conf_dir / CLIPPY_CONFIG_FILENAME).write_bytes(config_bytes)
        except OSError as exc:
            raise GateError(f"cannot write controlled Clippy configuration: {exc}") from exc
        env = dict(os.environ)
        inherited = env.get(CLIPPY_CONFIG_ENV)
        env[CLIPPY_CONFIG_ENV] = str(conf_dir)
        config_info["inherited_env_overridden"] = inherited is not None
        result = qg._run_process(command, repo_root, env=env)
        return result, config_info
    finally:
        temporary.cleanup()


def run_complexity_gate(
    repo_root: Path,
    baseline_path: Path,
    *,
    update_baseline: bool = False,
    capture_path: Path | None = None,
    cargo_prefix: Sequence[str] = ("cargo",),
    rustc_prefix: Sequence[str] = ("rustc",),
    measured_sha: str | None = None,
) -> dict[str, Any]:
    """Run Clippy once and apply the per-file/lint complexity ratchet.

    The prefixes are injectable so tests exercise the real subprocess,
    capture and baseline I/O paths with a synthetic cargo, without compiling
    Rust. The CLI passes resolved cargo/rustc executables.
    """
    repo_root = Path(repo_root).resolve()
    baseline_path = Path(baseline_path).expanduser().resolve()
    capture_path = Path(capture_path).expanduser().resolve() if capture_path is not None else None
    if update_baseline:
        canonical_baseline = (repo_root / DEFAULT_BASELINE).resolve()
        if baseline_path != canonical_baseline:
            raise GateError(
                f"--update-baseline only rewrites the canonical baseline {DEFAULT_BASELINE}; "
                f"refusing to write {qg._display_path(baseline_path, repo_root)}. "
                "Omit --baseline when refreshing; use --baseline only for read-only checks."
            )
        if baseline_path.exists():
            load_complexity_baseline(baseline_path)
    rustc_version = qg._tool_version(rustc_prefix, "rustc", repo_root)
    cargo_version = qg._tool_version(cargo_prefix, "cargo", repo_root)
    command = [*cargo_prefix, *COMPLEXITY_CLIPPY_ARGS]
    result, clippy_config = _run_clippy_with_controlled_config(repo_root, command)
    if capture_path is not None:
        qg._write_bytes_atomic(capture_path, result.stdout)
    if result.returncode != 0:
        detail = qg._tail_text(qg._decode(result.stderr)) or qg._tail_text(qg._decode(result.stdout))
        message = f"cargo clippy failed with exit code {result.returncode}; no complexity baseline comparison was made"
        if detail:
            message += f"\nstderr tail:\n{detail}"
        raise GateError(message)
    raw_stdout = qg._decode(result.stdout)
    counts, stats = complexity_counts_from_json(raw_stdout, repo_root)
    current_versions = {"rustc": rustc_version, "cargo": cargo_version}
    current_sha = measured_sha if measured_sha is not None else _head_sha(repo_root)
    unknown = stats["unknown_lints"]
    if unknown:
        details = sorted({f"{item['code']}: {item['message']}" for item in unknown})
        shown = "; ".join(details[:5])
        if len(details) > 5:
            shown += f"; and {len(details) - 5} more"
        raise GateError(
            f"cargo clippy reported unknown lint diagnostic(s): {shown}; refusing to compare a partial measurement"
        )
    total = sum(counts.values())
    if total == 0:
        raise GateError(
            f"cargo clippy produced zero in-scope complexity diagnostics for {SCOPE_DESCRIPTION} "
            f"({len(stats['unknown_lints'])} unknown-lint diagnostics, {stats['warnings']} warnings total); "
            "refusing to treat a silent or ineffective lint run as a pass"
        )
    lint_totals = _per_lint_totals(counts)
    report: dict[str, Any] = {
        "schema": REPORT_SCHEMA,
        "gate": "complexity",
        "command": command,
        "cargo_exit_code": result.returncode,
        "recorded_with": current_versions,
        "measured_sha": current_sha,
        "scope": SCOPE_DESCRIPTION,
        "lints": list(LINT_CODES),
        "thresholds": dict(LINT_THRESHOLDS),
        "clippy_config": clippy_config,
        "diagnostic_stats": stats,
        "baseline_path": qg._display_path(baseline_path, repo_root),
        "capture_path": qg._display_path(capture_path, repo_root) if capture_path is not None else None,
        "total": total,
        "lint_totals": lint_totals,
        "counts": counts,
    }

    if update_baseline:
        document = build_complexity_baseline(
            counts, rustc_version, cargo_version, measured_sha=current_sha
        )
        qg._write_json_atomic(baseline_path, document)
        report.update({
            "ok": True,
            "exit_code": EXIT_OK,
            "baseline_updated": True,
            "baseline_recorded_with": current_versions,
            "baseline_measured_sha": current_sha,
            "baseline_total": total,
            "baseline_keys": len(counts),
            "baseline_lint_totals": lint_totals,
            "rustc_matches": True,
            "cargo_matches": True,
            "increases": [],
            "decreases": [],
        })
        return report

    baseline = load_complexity_baseline(baseline_path)
    recorded = baseline["recorded_with"]
    baseline_lint_totals = _per_lint_totals(baseline["counts"])
    silent_lints = [
        code for code in LINT_CODES
        if baseline_lint_totals.get(code, 0) > 0 and lint_totals.get(code, 0) == 0
    ]
    if silent_lints:
        details = ", ".join(
            f"{code} (baseline {baseline_lint_totals[code]}, current 0)" for code in silent_lints
        )
        raise GateError(
            "complexity lint guard: baseline records positive counts but this run produced "
            f"zero in-scope diagnostics for {', '.join(silent_lints)} [{details}]; refusing to "
            "compare a possibly disabled, renamed, or suppressed lint. Review the toolchain "
            "and controlled clippy.toml, then use --update-baseline explicitly if zero is accepted"
        )
    increases, decreases = qg.compare_clippy_counts(baseline["counts"], counts)
    exit_code = EXIT_OVER_BASELINE if increases else EXIT_OK
    report.update({
        "ok": exit_code == EXIT_OK,
        "exit_code": exit_code,
        "baseline_updated": False,
        "baseline_recorded_with": recorded,
        "baseline_measured_sha": baseline.get("measured_sha"),
        "baseline_total": baseline["total"],
        "baseline_keys": len(baseline["counts"]),
        "baseline_lint_totals": baseline_lint_totals,
        "rustc_matches": recorded.get("rustc") == rustc_version,
        "cargo_matches": recorded.get("cargo") == cargo_version,
        "increases": increases,
        "decreases": decreases,
    })
    return report


# ---------------------------------------------------------------------------
# Human-readable output
# ---------------------------------------------------------------------------

def render_complexity_report(report: dict[str, Any]) -> str:
    counts = report["counts"]
    lint_totals = report["lint_totals"]
    lines: list[str] = []
    if report.get("baseline_updated"):
        lines.append(
            f"complexity gate: BASELINE UPDATED - {report['total']} warnings across {len(counts)} keys"
        )
    elif report["ok"]:
        lines.append(
            f"complexity gate: PASS - {report['total']} warnings across {len(counts)} keys "
            f"(baseline {report['baseline_total']} across {report['baseline_keys']})"
        )
    else:
        added = sum(entry["delta"] for entry in report["increases"])
        lines.append(
            f"complexity gate: FAIL - {len(report['increases'])} key(s) above baseline "
            f"(+{added} warnings; current {report['total']} vs baseline {report['baseline_total']})"
        )
    lines.append(
       "lints: "
        + ", ".join(
            f"{code} (threshold {threshold} {unit})"
            for code, threshold, unit in MEASURED_LINTS
        )
    )
    clippy_config = report.get("clippy_config")
    if isinstance(clippy_config, dict):
        pinned = ", ".join(
            f"{CLIPPY_CONFIG_KEYS[code]}={clippy_config.get('thresholds', {}).get(code)}"
            for code in LINT_CODES
        )
        digest = str(clippy_config.get("sha256", "unknown"))[:12]
        lines.append(
            f"clippy config: controlled clippy.toml via {CLIPPY_CONFIG_ENV} ({pinned}; "
            f"sha256 {digest}...)"
        )
    lines.append(
        f"in-scope ({SCOPE_DESCRIPTION}) by lint: "
        + ", ".join(f"{code}={lint_totals.get(code, 0)}" for code in LINT_CODES)
    )
    if not report.get("baseline_updated"):
        decreased = sum(-entry["delta"] for entry in report["decreases"])
        lines.append(
            f"decreases: {len(report['decreases'])} key(s), {decreased} warning(s) below baseline "
            "(allowed; baseline is not auto-refreshed)"
        )
    if not report["rustc_matches"] or not report["cargo_matches"]:
        recorded = report["baseline_recorded_with"]
        current = report["recorded_with"]
        lines.append(
            "WARNING: toolchain differs from the baseline "
            f"(baseline rustc {recorded.get('rustc')!r}, cargo {recorded.get('cargo')!r}; "
            f"current rustc {current['rustc']!r}, cargo {current['cargo']!r}). "
            "Counts are still compared; --update-baseline is required to record a new toolchain."
        )
    if report["increases"]:
        lines.append("Counts above the baseline:")
        for entry in report["increases"]:
            lines.append(
                f"  {entry['key']}: {entry['baseline']} -> {entry['current']} (+{entry['delta']})"
            )
        lines.append(
            "Simplify the function (extract helpers) instead of adding allow attributes; "
            "refresh the baseline only through an explicit, reviewed decision."
        )
    elif not report.get("baseline_updated"):
        lines.append("No key exceeds the baseline.")
    if report.get("baseline_updated"):
        sha = report.get("measured_sha") or "unknown"
        lines.append(
            f"baseline updated: {report['baseline_path']} (measured_sha {sha}; "
            f"rustc {report['recorded_with']['rustc']!r}; cargo {report['recorded_with']['cargo']!r})"
        )
    return "\n".join(lines) + "\n"


def render_listing(baseline_path: Path, baseline_display: str) -> str:
    lines = [
        "complexity gate configuration",
        f"  scope: {SCOPE_DESCRIPTION} (non-test production lib/bin source only; "
        "#[cfg(test)] items, test harnesses, kernel/tests/** and kernel/examples/** are excluded)",
        "  lints:",
    ]
    for code, threshold, unit in MEASURED_LINTS:
        lines.append(f"    {code}: threshold {threshold} {unit} (Clippy default; enabled with -W)")
    lines.append(
        f"  clippy config: controlled temporary {CLIPPY_CONFIG_FILENAME} via {CLIPPY_CONFIG_ENV} "
        "(thresholds pinned: "
        + ", ".join(
            f"{CLIPPY_CONFIG_KEYS[code]}={LINT_THRESHOLDS[code]}" for code in LINT_CODES
        )
        + ")"
    )
    lines.append(f"  baseline: {baseline_display}")
    lines.append("  command: cargo " + " ".join(COMPLEXITY_CLIPPY_ARGS))
    try:
        baseline = load_complexity_baseline(baseline_path)
    except GateError as exc:
        lines.append(f"  baseline state: not loaded ({exc})")
    else:
        totals = _per_lint_totals(baseline["counts"])
        lines.append(
            f"  baseline state: {baseline['total']} warnings across {len(baseline['counts'])} keys"
        )
        lines.append(
            "  baseline by lint: " + ", ".join(f"{code}={totals.get(code, 0)}" for code in LINT_CODES)
        )
        recorded = baseline["recorded_with"]
        lines.append(
            f"  baseline recorded with: rustc {recorded.get('rustc')!r}; cargo {recorded.get('cargo')!r}"
        )
        lines.append(f"  baseline measured sha: {baseline.get('measured_sha') or 'not recorded'}")
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="complexity_gate.py",
        description=(
            "Per-file/lint complexity anti-growth ratchet for kernel/src/** production code: "
            "clippy::too_many_lines (100-line threshold) and clippy::cognitive_complexity "
            "(25 cognitive-score threshold). Exit 0 = pass, 1 = a key exceeds the baseline, "
            "2 = tool/precondition/measurement error."
        ),
        epilog=(
            "The gate runs cargo clippy --locked --all-features --lib --bins from the repo root with a "
            "generated temporary clippy.toml selected through CLIPPY_CONF_DIR, pinning the measured "
            "thresholds. --lib --bins builds only the normal non-test library and binary targets, so "
            "#[cfg(test)] tests, test harnesses, tests, benches and examples emit no complexity "
            "diagnostics. Counts are compared only with scripts/ci/complexity-baseline.json; --baseline "
            "overrides it for read-only checks only. Use --update-baseline only after reviewing every "
            "added or changed key; never refresh merely to get a green run. --update-baseline refuses "
            "--baseline, validates an existing baseline, and only rewrites the canonical path. Raw captures "
            "and JSON reports are review artifacts and must not be committed. Relative PATH arguments are "
            "resolved from the current directory."
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--baseline", default=None, metavar="PATH",
        help=f"baseline JSON for read-only checks (default: {DEFAULT_BASELINE} in the repo root; forbidden with --update-baseline)",
    )
    parser.add_argument(
        "--update-baseline", action="store_true",
        help=f"explicitly rewrite {DEFAULT_BASELINE} with the current measured counts, toolchain and HEAD SHA (cannot be combined with --baseline)",
    )
    parser.add_argument(
        "--capture", metavar="PATH",
        help="save raw cargo clippy JSON stdout to PATH for review (do not commit large captures)",
    )
    parser.add_argument("--json", metavar="PATH", help="write the structured report to PATH")
    parser.add_argument(
        "--list", action="store_true",
        help="list measured lints, thresholds, scope and baseline summary without running cargo",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    json_path = args.json
    if args.list and (args.update_baseline or args.capture or args.json):
        parser.error("--list cannot be combined with --update-baseline, --capture or --json")
    if args.update_baseline and args.baseline is not None:
        parser.error(
            "--update-baseline cannot be combined with --baseline; it only rewrites "
            + DEFAULT_BASELINE
        )
    try:
        repo_root = qg.discover_repo_root()
        if args.baseline is not None:
            baseline_path = Path(args.baseline).expanduser().resolve()
        else:
            baseline_path = repo_root / DEFAULT_BASELINE
        if args.list:
            display = qg._display_path(baseline_path, repo_root)
            sys.stdout.write(render_listing(baseline_path, display))
            return EXIT_OK
        cargo_executable = shutil.which("cargo")
        rustc_executable = shutil.which("rustc")
        if cargo_executable is None:
            raise GateError("cargo executable not found on PATH; a Rust toolchain is required for clippy")
        if rustc_executable is None:
            raise GateError("rustc executable not found on PATH; a Rust toolchain is required for clippy")
        capture_path = Path(args.capture).expanduser().resolve() if args.capture else None
        report = run_complexity_gate(
            repo_root,
            baseline_path,
            update_baseline=args.update_baseline,
            capture_path=capture_path,
            cargo_prefix=(cargo_executable,),
            rustc_prefix=(rustc_executable,),
        )
        if json_path:
            qg._write_json_atomic(Path(json_path).expanduser(), report)
        sys.stdout.write(render_complexity_report(report))
        return int(report["exit_code"])
    except GateError as exc:
        sys.stderr.write(f"complexity_gate: error: {exc}\n")
        if json_path:
            try:
                qg._write_json_atomic(
                    Path(json_path).expanduser(),
                    {
                        "schema": REPORT_SCHEMA,
                        "gate": "complexity",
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
