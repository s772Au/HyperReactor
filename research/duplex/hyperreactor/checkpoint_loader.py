"""Safe loading for the public HyperReactor checkpoint bundle.

The loader treats the manifest as an allow-list. It verifies exact bytes and
SHA-256, then loads only those same in-memory bytes with torch.load and
weights_only=True. It refuses negative controls unless the caller explicitly
opts in.
"""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import io
import json
import re
from pathlib import Path
from typing import Any, Mapping

_ALLOWED_STATUSES = frozenset({"advisory-candidate", "diagnostic", "negative-control"})
_ADVISORY_STATUS = re.compile(
    r"^[a-z0-9]+(?:-[a-z0-9]+)*-(?:advisory|candidate)(?:-[a-z0-9]+)*$"
)
_NEGATIVE_CONTROL_STATUS = re.compile(
    r"^[a-z0-9]+(?:-[a-z0-9]+)*-negative-control$"
)
_SCHEMA = "hyperreactor.checkpoint-bundle/v1"

# Statuses containing a bounded ``-advisory`` or ``-candidate`` label segment
# are review labels rather than execution permissions.  Recognizing that ASCII
# vocabulary lets the public research bundle add a named comparison without
# changing the default load authorization, which remains advisory-candidate only.
# The same bounded-prefix rule applies to named negative controls such as
# ``diagnostic-negative-control``: they are recognized as regression artifacts
# but still require an explicit ``allow_statuses`` opt-in and never load by default.

# These are deliberately fixed process-wide limits.  The public bundle is
# currently much smaller, but an untrusted manifest or checkpoint must not be
# able to turn this helper into an unbounded allocator before validation.
MAX_MANIFEST_BYTES = 8 * 1024 * 1024
MAX_CHECKPOINT_BYTES = 64 * 1024 * 1024
MAX_BUNDLE_BYTES = 256 * 1024 * 1024


@dataclass(frozen=True)
class CheckpointRecord:
    public_path: str
    status: str
    sha256: str
    bytes: int
    model_revision: str
    state_dict: Mapping[str, Any]


def _safe_relative(path: str) -> Path:
    candidate = Path(path)
    if candidate.is_absolute() or ".." in candidate.parts:
        raise ValueError(f"checkpoint path must be relative: {path!r}")
    return candidate


def _read_bounded(path: Path, limit: int, *, label: str) -> bytes:
    """Read at most ``limit`` bytes and reject a larger file."""
    with path.open("rb") as handle:
        data = handle.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"{label} exceeds {limit} byte limit")
    return data


def _supported_status(status: object) -> bool:
    if not isinstance(status, str) or not status.isascii():
        return False
    if len(status) > 64:
        return False
    return (
        status in _ALLOWED_STATUSES
        or bool(_ADVISORY_STATUS.fullmatch(status))
        or bool(_NEGATIVE_CONTROL_STATUS.fullmatch(status))
    )


def read_manifest(manifest_path: str | Path) -> dict[str, Any]:
    raw = _read_bounded(
        Path(manifest_path), MAX_MANIFEST_BYTES, label="checkpoint manifest"
    )
    try:
        payload = json.loads(raw.decode("utf-8"))
    except UnicodeDecodeError as exc:
        raise ValueError("checkpoint manifest is not valid UTF-8") from exc
    if payload.get("schema") != _SCHEMA:
        raise ValueError("unsupported checkpoint manifest schema")
    files = payload.get("files")
    if not isinstance(files, list) or payload.get("count") != len(files):
        raise ValueError("checkpoint manifest count mismatch")
    if len({entry.get("public_path") for entry in files}) != len(files):
        raise ValueError("checkpoint manifest contains duplicate paths")
    total = 0
    for entry in files:
        path = entry.get("public_path")
        status = entry.get("status")
        if not isinstance(path, str):
            raise ValueError("invalid checkpoint path")
        _safe_relative(path)
        if not _supported_status(status):
            raise ValueError(f"unsupported checkpoint status: {status!r}")
        entry_bytes = entry.get("bytes")
        if (
            not isinstance(entry_bytes, int)
            or isinstance(entry_bytes, bool)
            or entry_bytes <= 0
            or entry_bytes > MAX_CHECKPOINT_BYTES
        ):
            raise ValueError(f"invalid checkpoint byte count: {path}")
        if not isinstance(entry.get("sha256"), str) or len(entry["sha256"]) != 64:
            raise ValueError(f"invalid checkpoint SHA-256: {path}")
        total += entry_bytes
        if total > MAX_BUNDLE_BYTES:
            raise ValueError("checkpoint manifest total exceeds bundle limit")
    if (
        not isinstance(payload.get("total_bytes"), int)
        or isinstance(payload.get("total_bytes"), bool)
        or payload.get("total_bytes") != total
    ):
        raise ValueError("checkpoint manifest total mismatch")
    return payload


def load_checkpoint(
    manifest_path: str | Path,
    checkpoint_root: str | Path,
    public_path: str,
    *,
    allow_statuses: set[str] | frozenset[str] = frozenset({"advisory-candidate"}),
) -> CheckpointRecord:
    manifest = read_manifest(manifest_path)
    entries = {entry["public_path"]: entry for entry in manifest["files"]}
    entry = entries.get(public_path)
    if entry is None:
        raise KeyError(public_path)
    if entry["status"] not in allow_statuses:
        raise PermissionError(f"checkpoint status is not allowed: {entry['status']}")
    rel = _safe_relative(public_path)
    root = Path(checkpoint_root).resolve()
    path = (root / rel).resolve()
    if root not in path.parents:
        raise ValueError("checkpoint path escapes checkpoint root")
    try:
        data = _read_bounded(path, entry["bytes"], label="checkpoint")
    except ValueError as exc:
        # Keep the historical public error for a file that disagrees with its
        # manifest, including the oversized case caught by the bounded read.
        raise ValueError(f"checkpoint bytes or SHA-256 mismatch: {public_path}") from exc
    digest = hashlib.sha256(data).hexdigest()
    if len(data) != entry["bytes"] or digest != entry["sha256"]:
        raise ValueError(f"checkpoint bytes or SHA-256 mismatch: {public_path}")
    try:
        import torch
    except ImportError as exc:
        raise RuntimeError("PyTorch is required to load a checkpoint") from exc
    # Load only the exact bytes just verified against the manifest. Reopening
    # the path here would let a swap after hashing substitute unverified bytes.
    payload = torch.load(io.BytesIO(data), map_location="cpu", weights_only=True)
    if not isinstance(payload, dict) or not isinstance(payload.get("state_dict"), dict):
        raise ValueError("checkpoint must contain a state_dict mapping")
    schema = payload.get("schema")
    if not isinstance(schema, str) or not schema.startswith("hyperreactor."):
        raise ValueError("checkpoint schema is missing or unsupported")
    return CheckpointRecord(
        public_path=public_path,
        status=entry["status"],
        sha256=digest,
        bytes=len(data),
        model_revision=f"checkpoint@{digest[:16]}",
        state_dict=payload["state_dict"],
    )
