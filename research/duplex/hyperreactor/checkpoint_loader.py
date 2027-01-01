"""Safe loading for the public HyperReactor checkpoint bundle.

The loader treats the manifest as an allow-list. It verifies exact bytes and
SHA-256, then loads only those same in-memory bytes with torch.load and
weights_only=True. It refuses negative controls unless the caller explicitly
opts in.

The manifest status vocabulary includes mixed-pareto-advisory,
pareto-advisory-candidate and detector-proposal-advisory-comparison for
advisory-only comparisons. They all require explicit opt-in through
allow_statuses; the default remains {"advisory-candidate"} only and never
authorizes an effect.

Every read is bounded before validation: the manifest is read at most 1 MiB,
each checkpoint at most its declared byte count (capped at 32 MiB), and a
bundle may declare at most 256 MiB in total. Those fixed limits leave headroom
over the current public bundle (~42 KiB manifest, ~1.6 MiB largest entry,
~63 MiB total) while rejecting oversized inputs before they can exhaust memory.
"""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import io
import json
from pathlib import Path
from typing import Any, Mapping

_ALLOWED_STATUSES = frozenset(
    {
        "advisory-candidate",
        "diagnostic",
        "negative-control",
        "mixed-pareto-advisory",
        "pareto-advisory-candidate",
        "detector-proposal-advisory-comparison",
    }
)
_SCHEMA = "hyperreactor.checkpoint-bundle/v1"
_MAX_MANIFEST_BYTES = 1 << 20
_MAX_CHECKPOINT_BYTES = 32 << 20
_MAX_BUNDLE_BYTES = 256 << 20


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


def read_manifest(manifest_path: str | Path) -> dict[str, Any]:
    with open(manifest_path, "rb") as handle:
        raw = handle.read(_MAX_MANIFEST_BYTES + 1)
    if len(raw) > _MAX_MANIFEST_BYTES:
        raise ValueError(
            f"checkpoint manifest exceeds {_MAX_MANIFEST_BYTES}-byte limit"
        )
    payload = json.loads(raw.decode("utf-8"))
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
        if status not in _ALLOWED_STATUSES:
            raise ValueError(f"unsupported checkpoint status: {status!r}")
        if not isinstance(entry.get("bytes"), int) or entry["bytes"] <= 0:
            raise ValueError(f"invalid checkpoint byte count: {path}")
        if entry["bytes"] > _MAX_CHECKPOINT_BYTES:
            raise ValueError(
                f"checkpoint entry bytes exceed {_MAX_CHECKPOINT_BYTES}-byte limit: {path}"
            )
        if not isinstance(entry.get("sha256"), str) or len(entry["sha256"]) != 64:
            raise ValueError(f"invalid checkpoint SHA-256: {path}")
        total += entry["bytes"]
        if total > _MAX_BUNDLE_BYTES:
            raise ValueError(
                f"checkpoint bundle total bytes exceed {_MAX_BUNDLE_BYTES}-byte limit"
            )
    if payload.get("total_bytes") != total:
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
    if entry["bytes"] > _MAX_CHECKPOINT_BYTES:
        raise ValueError(
            f"checkpoint entry bytes exceed {_MAX_CHECKPOINT_BYTES}-byte limit: {public_path}"
        )
    with path.open("rb") as handle:
        data = handle.read(entry["bytes"] + 1)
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
