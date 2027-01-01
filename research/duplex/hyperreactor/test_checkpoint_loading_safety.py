"""Regression tests for safe public checkpoint loading.

These tests substitute standard-library stand-ins for torch and transformers
so they run deterministically without third-party ML dependencies installed.
"""
from __future__ import annotations

import importlib.util
import sys
import types
from pathlib import Path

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
