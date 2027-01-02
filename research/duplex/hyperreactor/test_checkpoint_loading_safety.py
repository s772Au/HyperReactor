"""Regression tests for safe public checkpoint loading.

These tests substitute standard-library stand-ins for torch and transformers
so they run deterministically without third-party ML dependencies installed.
"""
from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import sys
import types
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent


def _load_module(monkeypatch, name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, HERE / filename)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, name, module)
    spec.loader.exec_module(module)
    return module


class _FakeShape:
    def __init__(self, shape: tuple[int, ...]):
        self.shape = shape


class _FakeModule:
    """Minimal nn.Module stand-in with the to/load_state_dict/eval chain."""

    def __init__(self, *args, **kwargs):
        self.args = args
        self.kwargs = kwargs
        self.to_calls: list[object] = []
        self.loaded_state = None
        self.eval_called = False

    def to(self, device):
        self.to_calls.append(device)
        return self

    def load_state_dict(self, state):
        self.loaded_state = state
        return self

    def eval(self):
        self.eval_called = True
        return self


class _FakeSequential(_FakeModule):
    def __init__(self, *parts):
        super().__init__(*parts)
        self.parts = parts


def _make_replay_fake_torch():
    torch_module = types.ModuleType("torch")
    load_calls: list[dict[str, object]] = []

    def load(checkpoint, map_location=None, weights_only=False, **kwargs):
        load_calls.append({
            "checkpoint": checkpoint,
            "map_location": map_location,
            "weights_only": weights_only,
        })
        if weights_only is not True:
            raise AssertionError(
                "unsafe unpickle: torch.load called without weights_only=True "
                f"(weights_only={weights_only!r})"
            )
        return {
            "schema": "hyperreactor.test.minds14-head/1",
            "classes": [0, 1],
            "state_dict": {
                "0.weight": _FakeShape((2,)),
                "1.weight": _FakeShape((3,)),
            },
        }

    nn = types.ModuleType("torch.nn")
    nn.Sequential = _FakeSequential
    nn.LayerNorm = _FakeModule
    nn.Linear = _FakeModule
    nn.GELU = _FakeModule
    nn.Dropout = _FakeModule
    torch_module.load = load
    torch_module.nn = nn
    return torch_module, load_calls


def _make_fake_transformers():
    transformers = types.ModuleType("transformers")
    for name in ("AutoTokenizer", "DistilBertModel", "WhisperFeatureExtractor", "WhisperModel"):
        setattr(transformers, name, type(name, (), {}))
    return transformers


def test_replay_head_never_uses_unsafe_unpickle(monkeypatch):
    fake_torch, load_calls = _make_replay_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    monkeypatch.setitem(sys.modules, "transformers", _make_fake_transformers())
    replay = _load_module(monkeypatch, "_safety_minds14_real_paired_replay", "minds14_real_paired_replay.py")

    checkpoint = Path("fake-minds14-head.pt")
    device = object()
    head, classes, schema = replay.make_head(checkpoint, device)

    assert load_calls, "make_head did not load the checkpoint"
    assert load_calls[0]["checkpoint"] == checkpoint
    assert load_calls[0]["map_location"] == "cpu"
    assert all(call["weights_only"] is True for call in load_calls)
    assert classes == [0, 1]
    assert schema == "hyperreactor.test.minds14-head/1"
    assert head.to_calls == [device]
    assert head.eval_called is True
    assert head.loaded_state is not None
    assert set(head.loaded_state) == {"0.weight", "1.weight"}


def _write_bundle(tmp_path: Path, *, status: str = "advisory-candidate"):
    root = tmp_path / "bundle"
    public_path = "research/duplex/hyperreactor/checkpoints/20270101/sample.pt"
    path = root / public_path
    path.parent.mkdir(parents=True)
    data = b"authenticated-checkpoint-bytes"
    path.write_bytes(data)
    manifest = {
        "schema": "hyperreactor.checkpoint-bundle/v1",
        "count": 1,
        "total_bytes": len(data),
        "files": [{
            "public_path": public_path,
            "bytes": len(data),
            "sha256": hashlib.sha256(data).hexdigest(),
            "status": status,
        }],
    }
    manifest_path = path.parent / "manifest.json"
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
    return root, manifest_path, public_path, path


def _make_loader_fake_torch(tampered: bytes = b"tampered-checkpoint-bytes"):
    torch_module = types.ModuleType("torch")
    load_calls: list[dict[str, object]] = []

    def load(checkpoint, map_location=None, weights_only=False, **kwargs):
        load_calls.append({
            "map_location": map_location,
            "weights_only": weights_only,
            "path_like": isinstance(checkpoint, (str, os.PathLike)),
            "arg_type": type(checkpoint).__name__,
        })
        if weights_only is not True:
            raise AssertionError(
                "unsafe unpickle: torch.load called without weights_only=True "
                f"(weights_only={weights_only!r})"
            )
        if isinstance(checkpoint, (str, os.PathLike)):
            # Simulate a replacement between hashing and a path-based reload.
            Path(checkpoint).write_bytes(tampered)
            return {"schema": "hyperreactor.test/1", "state_dict": {"weight": "tampered"}}
        if not hasattr(checkpoint, "read"):
            raise AssertionError(f"unexpected checkpoint argument: {type(checkpoint).__name__}")
        data = checkpoint.read()
        if not isinstance(data, (bytes, bytearray)):
            raise AssertionError(f"checkpoint stream returned {type(data).__name__}")
        return {
            "schema": "hyperreactor.test/1",
            "state_dict": {"weight": bytes(data).decode("utf-8")},
        }

    torch_module.load = load
    return torch_module, load_calls


def test_verified_bytes_are_the_bytes_loaded(monkeypatch, tmp_path):
    root, manifest_path, public_path, path = _write_bundle(tmp_path)
    original = path.read_bytes()
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    loader = _load_module(monkeypatch, "_safety_checkpoint_loader", "checkpoint_loader.py")

    record = loader.load_checkpoint(manifest_path, root, public_path)

    assert record.state_dict == {"weight": original.decode("utf-8")}, (
        "loaded state did not come from the SHA-256-verified bytes"
    )
    assert record.sha256 == hashlib.sha256(original).hexdigest()
    assert record.bytes == len(original)
    assert record.public_path == public_path
    assert record.status == "advisory-candidate"
    assert record.model_revision == f"checkpoint@{record.sha256[:16]}"
    assert len(load_calls) == 1
    assert load_calls[0]["weights_only"] is True
    assert load_calls[0]["map_location"] == "cpu"
    assert load_calls[0]["path_like"] is False


def test_hash_mismatch_is_rejected_before_torch_load(monkeypatch, tmp_path):
    root, manifest_path, public_path, path = _write_bundle(tmp_path)
    path.write_bytes(path.read_bytes() + b"tamper")
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    loader = _load_module(monkeypatch, "_safety_checkpoint_loader_mismatch", "checkpoint_loader.py")

    with pytest.raises(ValueError, match="mismatch"):
        loader.load_checkpoint(manifest_path, root, public_path)
    assert load_calls == []


def test_negative_control_still_requires_explicit_opt_in(monkeypatch, tmp_path):
    root, manifest_path, public_path, path = _write_bundle(tmp_path, status="negative-control")
    original = path.read_bytes()
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    loader = _load_module(monkeypatch, "_safety_checkpoint_loader_negative", "checkpoint_loader.py")

    with pytest.raises(PermissionError):
        loader.load_checkpoint(manifest_path, root, public_path)
    assert load_calls == []

    record = loader.load_checkpoint(manifest_path, root, public_path, allow_statuses={"negative-control"})
    assert record.status == "negative-control"
    assert record.state_dict == {"weight": original.decode("utf-8")}
    assert len(load_calls) == 1
    assert load_calls[0]["weights_only"] is True


def test_oversized_manifest_is_rejected_before_json_parse(monkeypatch, tmp_path):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_manifest_cap", "checkpoint_loader.py"
    )
    manifest_path = tmp_path / "manifest.json"
    manifest_path.write_bytes(b"{" + b" " * loader.MAX_MANIFEST_BYTES)

    with pytest.raises(ValueError, match="manifest exceeds"):
        loader.read_manifest(manifest_path)


def test_manifest_rejects_oversized_declared_checkpoint(monkeypatch, tmp_path):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_declared_cap", "checkpoint_loader.py"
    )
    manifest_path = tmp_path / "manifest.json"
    manifest_path.write_text(
        json.dumps(
            {
                "schema": "hyperreactor.checkpoint-bundle/v1",
                "count": 1,
                "total_bytes": loader.MAX_CHECKPOINT_BYTES + 1,
                "files": [
                    {
                        "public_path": "sample.pt",
                        "bytes": loader.MAX_CHECKPOINT_BYTES + 1,
                        "sha256": "0" * 64,
                        "status": "advisory-candidate",
                    }
                ],
            }
        ),
        encoding="utf-8",
    )

    with pytest.raises(ValueError, match="invalid checkpoint byte count"):
        loader.read_manifest(manifest_path)


def test_oversized_checkpoint_is_rejected_before_torch_load(monkeypatch, tmp_path):
    root, manifest_path, public_path, path = _write_bundle(tmp_path)
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_file_cap", "checkpoint_loader.py"
    )
    path.write_bytes(b"x" * (loader.MAX_CHECKPOINT_BYTES + 1))
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)

    with pytest.raises(ValueError, match="bytes or SHA-256 mismatch"):
        loader.load_checkpoint(manifest_path, root, public_path)
    assert load_calls == []


def test_current_public_manifest_statuses_are_recognized(monkeypatch):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_public_statuses", "checkpoint_loader.py"
    )
    manifest_path = HERE / "checkpoints" / "20270101" / "manifest.json"

    manifest = loader.read_manifest(manifest_path)

    assert manifest["count"] == len(manifest["files"])
    assert manifest["total_bytes"] == sum(entry["bytes"] for entry in manifest["files"])
    assert all(loader._supported_status(entry["status"]) for entry in manifest["files"])


def test_named_advisory_status_requires_explicit_opt_in(monkeypatch, tmp_path):
    status = "detector-proposal-advisory-comparison"
    root, manifest_path, public_path, path = _write_bundle(tmp_path, status=status)
    original = path.read_bytes()
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_named_advisory", "checkpoint_loader.py"
    )

    with pytest.raises(PermissionError):
        loader.load_checkpoint(manifest_path, root, public_path)
    assert load_calls == []

    record = loader.load_checkpoint(
        manifest_path, root, public_path, allow_statuses={status}
    )
    assert record.status == status
    assert record.state_dict == {"weight": original.decode("utf-8")}
    assert len(load_calls) == 1


def test_named_negative_control_status_requires_explicit_opt_in(monkeypatch, tmp_path):
    status = "diagnostic-negative-control"
    root, manifest_path, public_path, path = _write_bundle(tmp_path, status=status)
    original = path.read_bytes()
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_named_negative", "checkpoint_loader.py"
    )

    assert loader._supported_status(status) is True
    with pytest.raises(PermissionError):
        loader.load_checkpoint(manifest_path, root, public_path)
    assert load_calls == []

    record = loader.load_checkpoint(
        manifest_path, root, public_path, allow_statuses={status}
    )
    assert record.status == status
    assert record.state_dict == {"weight": original.decode("utf-8")}
    assert len(load_calls) == 1


@pytest.mark.parametrize("status", ["not-approved", "advisory", "坏-status", "a" * 65])
def test_unrecognized_status_is_rejected(monkeypatch, tmp_path, status):
    loader = _load_module(
        monkeypatch,
        f"_safety_checkpoint_loader_bad_status_{len(status)}",
        "checkpoint_loader.py",
    )
    manifest_path = tmp_path / "manifest.json"
    manifest_path.write_text(
        json.dumps(
            {
                "schema": "hyperreactor.checkpoint-bundle/v1",
                "count": 1,
                "total_bytes": 1,
                "files": [{
                    "public_path": "sample.pt",
                    "bytes": 1,
                    "sha256": "0" * 64,
                    "status": status,
                }],
            }
        ),
        encoding="utf-8",
    )

    with pytest.raises(ValueError, match="unsupported checkpoint status"):
        loader.read_manifest(manifest_path)

class _FakeHvbSequential(_FakeModule):
    def load_state_dict(self, state, strict=None):
        self.loaded_state = state
        self.load_strict = strict
        return self


class _FakeDevice:
    def __init__(self, name: str):
        self.name = name
        self.type = name.split(":", 1)[0]


class _FakePretrained:
    def __init__(self):
        self.to_calls: list[object] = []
        self.eval_called = False

    def to(self, device):
        self.to_calls.append(device)
        return self

    def eval(self):
        self.eval_called = True
        return self

    def parameters(self):
        return []


def _make_hvb_fake_transformers():
    transformers = types.ModuleType("transformers")
    for name in (
        "AutoTokenizer",
        "DistilBertModel",
        "WhisperFeatureExtractor",
        "WhisperForConditionalGeneration",
        "WhisperProcessor",
    ):
        def from_pretrained(cls, *args, **kwargs):
            return _FakePretrained()

        setattr(transformers, name, type(name, (), {"from_pretrained": classmethod(from_pretrained)}))
    return transformers


def _make_hvb_fake_torch():
    torch_module = types.ModuleType("torch")
    load_calls: list[dict[str, object]] = []
    devices: list[_FakeDevice] = []

    def load(checkpoint, map_location=None, weights_only=False, **kwargs):
        load_calls.append({
            "checkpoint": checkpoint,
            "map_location": map_location,
            "weights_only": weights_only,
        })
        if weights_only is not True:
            raise AssertionError(
                "unsafe unpickle: torch.load called without weights_only=True "
                f"(weights_only={weights_only!r})"
            )
        return {"state_dict": {"0.weight": _FakeShape((4,))}}

    def device(name):
        created = _FakeDevice(name)
        devices.append(created)
        return created

    def manual_seed(seed):
        return None

    nn = types.ModuleType("torch.nn")
    nn.Sequential = _FakeHvbSequential
    nn.LayerNorm = _FakeModule
    nn.Linear = _FakeModule
    nn.GELU = _FakeModule
    nn.Dropout = _FakeModule
    torch_module.load = load
    torch_module.device = device
    torch_module.manual_seed = manual_seed
    torch_module.nn = nn
    return torch_module, load_calls, devices


def test_hvb_streaming_entrypoint_loads_checkpoint_with_weights_only(monkeypatch, tmp_path):
    fake_torch, load_calls, devices = _make_hvb_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    monkeypatch.setitem(sys.modules, "transformers", _make_hvb_fake_transformers())
    hvb = _load_module(
        monkeypatch,
        "_safety_hvb_streaming_prefix_latency_dynamic",
        "hvb_streaming_prefix_latency_dynamic.py",
    )

    jsonl = tmp_path / "rows.jsonl"
    jsonl.write_bytes(b"")
    checkpoint = tmp_path / "head.pt"
    checkpoint.write_bytes(b"fake-checkpoint-bytes")
    out = tmp_path / "out" / "report.json"
    monkeypatch.setattr(sys, "argv", [
        "hvb_streaming_prefix_latency_dynamic.py",
        "--audio-model", "fake-audio-model",
        "--text-model", "fake-text-model",
        "--audio-root", str(tmp_path / "audio"),
        "--jsonl", str(jsonl),
        "--checkpoint", str(checkpoint),
        "--out", str(out),
        "--device", "cpu",
    ])

    hvb.main()

    assert len(load_calls) == 1
    call = load_calls[0]
    assert call["checkpoint"] == str(checkpoint)
    assert call["weights_only"] is True
    assert devices and call["map_location"] is devices[0]
    assert devices[0].name == "cpu"
    payload = json.loads(out.read_text(encoding="utf-8"))
    assert payload["schema"] == "hyperreactor.slue-hvb.streaming-prefix-latency/1"
    assert payload["event_stream"] == []
    assert payload["metrics"]["execution_authorized_any"] is False
