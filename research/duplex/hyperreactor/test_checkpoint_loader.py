from __future__ import annotations

import hashlib
import json
from pathlib import Path

import pytest

torch = pytest.importorskip("torch")
from checkpoint_loader import load_checkpoint


def make_bundle(tmp_path: Path, status: str = "advisory-candidate"):
    root = tmp_path / "bundle"
    path = root / "research/duplex/hyperreactor/checkpoints/20270101/sample.pt"
    path.parent.mkdir(parents=True)
    torch.save({"schema": "hyperreactor.test/1", "state_dict": {"weight": torch.ones(1)}}, path)
    data = path.read_bytes()
    manifest = {
        "schema": "hyperreactor.checkpoint-bundle/v1",
        "count": 1,
        "total_bytes": len(data),
        "files": [{
            "public_path": "research/duplex/hyperreactor/checkpoints/20270101/sample.pt",
            "bytes": len(data),
            "sha256": hashlib.sha256(data).hexdigest(),
            "status": status,
        }],
    }
    manifest_path = root / "research/duplex/hyperreactor/checkpoints/20270101/manifest.json"
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
    return root, manifest_path, manifest["files"][0]["public_path"], path


def test_load_checkpoint_verifies_and_returns_state_dict(tmp_path: Path):
    root, manifest, public_path, _ = make_bundle(tmp_path)
    record = load_checkpoint(manifest, root, public_path)
    assert record.model_revision.startswith("checkpoint@")
    assert list(record.state_dict) == ["weight"]


def test_negative_control_requires_explicit_opt_in(tmp_path: Path):
    root, manifest, public_path, _ = make_bundle(tmp_path, "negative-control")
    with pytest.raises(PermissionError):
        load_checkpoint(manifest, root, public_path)
    assert load_checkpoint(manifest, root, public_path, allow_statuses={"negative-control"}).status == "negative-control"


def test_hash_mismatch_is_rejected(tmp_path: Path):
    root, manifest, public_path, path = make_bundle(tmp_path)
    path.write_bytes(path.read_bytes() + b"tamper")
    with pytest.raises(ValueError, match="mismatch"):
        load_checkpoint(manifest, root, public_path)
