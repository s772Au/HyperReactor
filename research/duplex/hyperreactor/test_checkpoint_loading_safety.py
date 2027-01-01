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
        raw = bytes(data)
        try:
            weight = raw.decode("utf-8")
        except UnicodeDecodeError:
            # Real bundle checkpoints are Torch ZIP archives, not UTF-8 text.
            weight = hashlib.sha256(raw).hexdigest()
        return {
            "schema": "hyperreactor.test/1",
            "state_dict": {"weight": weight},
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


# --- Bounded-read regressions for oversized manifests and checkpoints ---


def _manifest_entry(public_path: str, size: int) -> dict[str, object]:
    return {
        "public_path": public_path,
        "bytes": size,
        "sha256": "a" * 64,
        "status": "advisory-candidate",
    }


def _write_manifest_entries(
    manifest_path: Path,
    files: list[dict[str, object]],
    *,
    total_bytes: int,
) -> None:
    manifest_path.write_text(
        json.dumps({
            "schema": "hyperreactor.checkpoint-bundle/v1",
            "count": len(files),
            "total_bytes": total_bytes,
            "files": files,
        }),
        encoding="utf-8",
    )


def test_read_manifest_rejects_entry_bytes_over_checkpoint_limit(monkeypatch, tmp_path):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_entry_cap", "checkpoint_loader.py"
    )
    oversized = 64 * 1024 * 1024  # Exceeds the fixed 32 MiB per-checkpoint cap.
    manifest_path = tmp_path / "manifest.json"
    _write_manifest_entries(
        manifest_path,
        [_manifest_entry("checkpoints/oversized.pt", oversized)],
        total_bytes=oversized,
    )

    with pytest.raises(ValueError, match=r"entry.*bytes.*limit"):
        loader.read_manifest(manifest_path)


def test_read_manifest_rejects_total_bytes_over_bundle_limit(monkeypatch, tmp_path):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_total_cap", "checkpoint_loader.py"
    )
    per_entry = 30 * 1024 * 1024  # Under the fixed 32 MiB per-entry cap.
    files = [
        _manifest_entry(f"checkpoints/part-{index}.pt", per_entry)
        for index in range(9)
    ]
    manifest_path = tmp_path / "manifest.json"
    # 9 * 30 MiB = 270 MiB, above the fixed 256 MiB bundle cap.
    _write_manifest_entries(manifest_path, files, total_bytes=per_entry * len(files))

    with pytest.raises(ValueError, match=r"total.*bytes.*limit"):
        loader.read_manifest(manifest_path)


def test_read_manifest_rejects_oversized_manifest_before_json_parse(monkeypatch, tmp_path):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_manifest_cap", "checkpoint_loader.py"
    )
    manifest_path = tmp_path / "manifest.json"
    # Invalid JSON larger than the fixed 1 MiB manifest cap: the loader must
    # reject on size instead of reading and parsing the whole payload.
    manifest_path.write_bytes(b" " * ((1 << 20) + 1))

    with pytest.raises(ValueError, match=r"manifest.*exceed.*limit"):
        loader.read_manifest(manifest_path)


def test_read_manifest_accepts_small_manifest_within_all_limits(monkeypatch, tmp_path):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_valid_manifest", "checkpoint_loader.py"
    )
    manifest_path = tmp_path / "manifest.json"
    _write_manifest_entries(
        manifest_path,
        [_manifest_entry("checkpoints/small.pt", 1234)],
        total_bytes=1234,
    )

    payload = loader.read_manifest(manifest_path)

    assert payload["count"] == 1
    assert payload["total_bytes"] == 1234
    assert payload["files"][0]["public_path"] == "checkpoints/small.pt"


def test_read_manifest_accepts_declarations_exactly_at_the_caps(monkeypatch, tmp_path):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_boundary", "checkpoint_loader.py"
    )
    per_entry = loader._MAX_CHECKPOINT_BYTES
    file_count = loader._MAX_BUNDLE_BYTES // per_entry
    assert file_count * per_entry == loader._MAX_BUNDLE_BYTES
    files = [
        _manifest_entry(f"checkpoints/limit-{index}.pt", per_entry)
        for index in range(file_count)
    ]
    manifest_path = tmp_path / "manifest.json"
    _write_manifest_entries(manifest_path, files, total_bytes=loader._MAX_BUNDLE_BYTES)

    payload = loader.read_manifest(manifest_path)

    assert payload["count"] == file_count
    assert sum(entry["bytes"] for entry in payload["files"]) == loader._MAX_BUNDLE_BYTES


def test_private_read_limits_are_fixed_and_cover_public_bundle(monkeypatch):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_limits", "checkpoint_loader.py"
    )
    # The public 2027-01-01 bundle fits comfortably within these fixed limits.
    assert loader._MAX_MANIFEST_BYTES == 1 << 20
    assert loader._MAX_CHECKPOINT_BYTES == 32 << 20
    assert loader._MAX_BUNDLE_BYTES == 256 << 20


def _instrument_path_open(monkeypatch, target: Path):
    original_open = Path.open
    target = target.resolve()
    read_sizes: list[int] = []
    stats = {"returned": 0}

    class _CountingFile:
        def __init__(self, handle):
            self._handle = handle

        def __enter__(self):
            self._handle.__enter__()
            return self

        def __exit__(self, *exc_info):
            return self._handle.__exit__(*exc_info)

        def read(self, size=-1):
            chunk = self._handle.read(size)
            read_sizes.append(size)
            stats["returned"] += len(chunk)
            return chunk

    def counting_open(self, mode="r", *args, **kwargs):
        handle = original_open(self, mode, *args, **kwargs)
        if self.resolve() == target:
            return _CountingFile(handle)
        return handle

    monkeypatch.setattr(Path, "open", counting_open)
    return read_sizes, stats


def test_oversized_actual_checkpoint_is_rejected_without_unbounded_read_bytes(
    monkeypatch, tmp_path
):
    root, manifest_path, public_path, path = _write_bundle(tmp_path)
    declared = len(path.read_bytes())
    path.write_bytes(b"x" * (declared + (1 << 20)))
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_bounded_mismatch", "checkpoint_loader.py"
    )

    def fail_read_bytes(self):
        raise AssertionError(
            "checkpoint_loader must not call unbounded Path.read_bytes()"
        )

    monkeypatch.setattr(Path, "read_bytes", fail_read_bytes)

    # Rejection happens before torch is imported, so no fake torch is needed.
    with pytest.raises(ValueError, match="mismatch"):
        loader.load_checkpoint(manifest_path, root, public_path)


def test_checkpoint_read_is_bounded_to_declared_bytes_plus_one(monkeypatch, tmp_path):
    root, manifest_path, public_path, path = _write_bundle(tmp_path)
    declared = len(path.read_bytes())
    path.write_bytes(b"x" * (declared + 4096))
    reads, stats = _instrument_path_open(monkeypatch, path)
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_read_bound", "checkpoint_loader.py"
    )

    with pytest.raises(ValueError, match="mismatch"):
        loader.load_checkpoint(manifest_path, root, public_path)

    assert reads, "load_checkpoint did not read the checkpoint through Path.open"
    assert all(0 < size <= declared + 1 for size in reads), (
        f"checkpoint read was not bounded to declared+1 bytes: {reads!r}"
    )
    assert stats["returned"] <= declared + 1, (
        f"checkpoint loader consumed {stats['returned']} bytes for a {declared}-byte entry"
    )


def test_valid_checkpoint_read_uses_bounded_open_and_loads_verified_bytes(
    monkeypatch, tmp_path
):
    root, manifest_path, public_path, path = _write_bundle(tmp_path)
    original = path.read_bytes()
    reads, stats = _instrument_path_open(monkeypatch, path)
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_read_bound_ok", "checkpoint_loader.py"
    )

    record = loader.load_checkpoint(manifest_path, root, public_path)

    assert record.state_dict == {"weight": original.decode("utf-8")}
    assert len(load_calls) == 1
    assert load_calls[0]["weights_only"] is True
    assert reads, "load_checkpoint did not read the checkpoint through Path.open"
    assert all(0 < size <= len(original) + 1 for size in reads), (
        f"checkpoint read was not bounded to declared+1 bytes: {reads!r}"
    )
    assert stats["returned"] == len(original)


# --- Real public manifest status vocabulary and evidence consistency ---

PUBLIC_MANIFEST_PATH = HERE / "checkpoints" / "20270101" / "manifest.json"
REPO_ROOT = HERE.parents[2]


def _public_manifest_entries() -> list[dict[str, object]]:
    manifest = json.loads(PUBLIC_MANIFEST_PATH.read_text(encoding="utf-8"))
    return manifest["files"]


def _public_entry_with_status(status: str) -> dict[str, object]:
    return next(
        entry for entry in _public_manifest_entries() if entry["status"] == status
    )


def _public_entry(public_path: str) -> dict[str, object]:
    return next(
        entry
        for entry in _public_manifest_entries()
        if entry["public_path"] == public_path
    )


def test_real_public_manifest_loads_with_manifest_status_vocabulary(monkeypatch):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_public_manifest", "checkpoint_loader.py"
    )

    manifest = loader.read_manifest(PUBLIC_MANIFEST_PATH)

    files = manifest["files"]
    assert files, "public checkpoint manifest unexpectedly empty"
    assert manifest["count"] == len(files)
    assert manifest["total_bytes"] == sum(entry["bytes"] for entry in files)
    statuses = {entry["status"] for entry in files}
    assert {
        "mixed-pareto-advisory",
        "pareto-advisory-candidate",
        "detector-proposal-advisory-comparison",
    } <= statuses
    assert statuses <= loader._ALLOWED_STATUSES


@pytest.mark.parametrize(
    "status",
    [
        "mixed-pareto-advisory",
        "pareto-advisory-candidate",
        "detector-proposal-advisory-comparison",
        "negative-control",
        "diagnostic",
    ],
)
def test_default_load_rejects_real_public_entries_outside_default_status(
    monkeypatch, status
):
    loader = _load_module(
        monkeypatch,
        f"_safety_checkpoint_loader_real_default_deny_{status.replace('-', '_')}",
        "checkpoint_loader.py",
    )
    entry = _public_entry_with_status(status)

    with pytest.raises(PermissionError):
        loader.load_checkpoint(PUBLIC_MANIFEST_PATH, REPO_ROOT, entry["public_path"])


def test_default_load_accepts_real_public_advisory_candidate_entry(monkeypatch):
    loader = _load_module(
        monkeypatch, "_safety_checkpoint_loader_real_advisory_default", "checkpoint_loader.py"
    )
    entry = min(
        (
            item
            for item in _public_manifest_entries()
            if item["status"] == "advisory-candidate"
        ),
        key=lambda item: item["bytes"],
    )
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)

    record = loader.load_checkpoint(PUBLIC_MANIFEST_PATH, REPO_ROOT, entry["public_path"])

    assert record.status == "advisory-candidate"
    assert record.public_path == entry["public_path"]
    assert record.bytes == entry["bytes"]
    assert record.sha256 == entry["sha256"]
    assert record.model_revision == f"checkpoint@{entry['sha256'][:16]}"
    assert record.state_dict == {"weight": entry["sha256"]}
    assert len(load_calls) == 1
    assert load_calls[0]["weights_only"] is True
    assert load_calls[0]["map_location"] == "cpu"
    assert load_calls[0]["path_like"] is False


@pytest.mark.parametrize(
    ("public_path", "status", "expected_bytes"),
    [
        (
            "research/duplex/hyperreactor/checkpoints/20270101/"
            "mot17-velocity-smoothing-alpha95t6-gpuhub-a-20270101.pt",
            "pareto-advisory-candidate",
            1383,
        ),
        (
            "research/duplex/hyperreactor/checkpoints/20270101/"
            "mot17-velocity-smoothing-alpha95-gpuhub-a-20270101.pt",
            "mixed-pareto-advisory",
            1383,
        ),
        (
            "research/duplex/hyperreactor/checkpoints/20270101/"
            "mot17-detector-proposal-motion-short-gpuhub-a-20270101.pt",
            "detector-proposal-advisory-comparison",
            1639,
        ),
    ],
)
def test_explicit_opt_in_loads_real_new_status_checkpoints(
    monkeypatch, public_path, status, expected_bytes
):
    loader = _load_module(
        monkeypatch,
        f"_safety_checkpoint_loader_real_opt_in_{status.replace('-', '_')}",
        "checkpoint_loader.py",
    )
    entry = _public_entry(public_path)
    assert entry["status"] == status
    assert entry["bytes"] == expected_bytes
    fake_torch, load_calls = _make_loader_fake_torch()
    monkeypatch.setitem(sys.modules, "torch", fake_torch)

    record = loader.load_checkpoint(
        PUBLIC_MANIFEST_PATH,
        REPO_ROOT,
        public_path,
        allow_statuses={status},
    )

    assert record.status == status
    assert record.public_path == public_path
    assert record.bytes == expected_bytes
    assert record.sha256 == entry["sha256"]
    assert record.model_revision == f"checkpoint@{entry['sha256'][:16]}"
    assert record.state_dict == {"weight": entry["sha256"]}
    assert len(load_calls) == 1
    assert load_calls[0]["weights_only"] is True
    assert load_calls[0]["map_location"] == "cpu"
    assert load_calls[0]["path_like"] is False


@pytest.mark.parametrize(
    ("evidence_name", "expected_status"),
    [
        (
            "mot17-velocity-smoothing-alpha95-20270101.json",
            "mixed-pareto-advisory",
        ),
        (
            "mot17-velocity-smoothing-alpha95t6-20270101.json",
            "pareto-advisory-candidate",
        ),
    ],
)
def test_velocity_smoothing_evidence_status_matches_manifest_and_stays_advisory(
    evidence_name, expected_status
):
    manifest = json.loads(PUBLIC_MANIFEST_PATH.read_text(encoding="utf-8"))
    evidence_path = HERE / "evidence" / evidence_name
    evidence = json.loads(evidence_path.read_text(encoding="utf-8"))
    evidence_shas = {run["checkpoint_sha256"] for run in evidence["runs"]}
    matched = [entry for entry in manifest["files"] if entry["sha256"] in evidence_shas]

    assert len(evidence["runs"]) == 2
    assert len(evidence_shas) == 2
    assert len(matched) == 2
    assert {entry["status"] for entry in matched} == {evidence["status"]}
    assert evidence["status"] == expected_status
    assert evidence["contract"]["advisory_only"] is True
    assert evidence["contract"]["execution_authorized"] is False


def test_detector_proposal_evidence_status_matches_manifest_and_stays_advisory():
    manifest = json.loads(PUBLIC_MANIFEST_PATH.read_text(encoding="utf-8"))
    evidence_path = (
        HERE / "evidence" / "mot17-detector-proposal-motion-20270101.json"
    )
    evidence = json.loads(evidence_path.read_text(encoding="utf-8"))
    evidence_shas = {run["checkpoint_sha256"] for run in evidence["runs"]}
    matched = [entry for entry in manifest["files"] if entry["sha256"] in evidence_shas]

    assert evidence["status"] == "detector-proposal-advisory-comparison"
    assert len(evidence["runs"]) == 2
    assert len(evidence_shas) == 1  # both servers published the same checkpoint bytes
    assert len(matched) == 2
    assert {entry["status"] for entry in matched} == {evidence["status"]}
    assert evidence["contract"]["advisory_only"] is True
    assert evidence["contract"]["execution_authorized"] is False
