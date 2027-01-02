"""Run the Speech Commands compact32/compact16 footprint Pareto wave on GPUHub.

New wave-only runner. It reuses the two terminated speech-commands-small GPUHub
queue slots (gpuhub-a seed347, gpuhub-b seed348; one lease per node, one seed per
node, executed concurrently), uploads the compact96-derived train/validation
parquets and local frozen Whisper-small cache into a wave-scoped remote scratch
directory, verifies uploaded SHA-256 values and the Python/GPU environment, trains
compact32 then compact16 sequentially on one shared in-memory frozen-encoder
feature cache per seed, downloads result.json/result.pt, removes the remote
scratch files, releases both leases, independently confirms the remote scratch
base is absent, and writes aggregate evidence plus a Markdown summary inside this
wave artifact directory. It never edits existing scripts, artifacts, manifests,
or GitHub state.
"""
from __future__ import annotations

import argparse
import base64
import concurrent.futures
import hashlib
import json
import os
import pathlib
import sys
import time

import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
Q = ROOT.parent / "resource-queue"
sys.path.insert(0, str(Q))
from queue_store_impl import QueueStore

CFG_PATH = pathlib.Path.home() / ".hyperreactor" / "resource-queue" / "providers.local.json"
MODEL = ROOT.parent / "hf-cache" / "whisper-small"
PUBLIC_VALIDATION_SOURCE = ROOT.parent / "speech-commands-v0.02" / "validation-00000-of-00001.parquet"
DATA_TRAIN_SOURCE = ROOT.parent / "model-training-20261231" / "speech-trigger-train.parquet"
DATA_VALIDATION_SOURCE = ROOT.parent / "model-training-20261231" / "speech-trigger-validation.parquet"
SCRIPT = ROOT / "speech_commands_compact32_16_head.py"
RUNNER = ROOT / "run_speech_commands_compact32_16_wave.py"
ARTIFACT_DIR = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT32-16-WAVE-20270102"
ARTIFACT_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT32-16-WAVE-20270102"

OWNER = "codex-speech-compact32-16-20270102"
GROUP = "model-training"
REMOTE_BASE = "/tmp/hr-speech-compact32-16-20270102"
REMOTE_DIR_NAME = "hr-speech-compact32-16-20270102"
LEASE_US = 3 * 60 * 60 * 1_000_000
PROBE_MAX_AGE_US = 15 * 60 * 1_000_000

NODES = [
    {"resource": "gpuhub-a", "task_id": "speech-commands-small-gpuhub-a-20270101", "seed": 347},
    {"resource": "gpuhub-b", "task_id": "speech-commands-small-gpuhub-b-20270101", "seed": 348},
]
VARIANTS = ("compact32", "compact16")
HIDDENS = "32,16"
EPOCHS = 25
BATCH = 16
MAX_PER_CLASS = 500
LABELS = "0,1,2,3,4,5,6,7,8,9"
SENSITIVITY_ROUNDS = 5
CPU_THREADS = 8

EXPECTED_SOURCE_SHA256 = "06683ef0761319a415ee516939c64b9b7a20be0b6bb17ce8d2b6e36abe373a46"
EXPECTED_TRAIN_SHA256 = "9393ac11a3b04b0405b3271d0403568ce92e7dd0ee4d4459b8046b95261f86bf"
EXPECTED_VALIDATION_SHA256 = "cf05afd51d68ebbafd4b7e23d3d980eecd7a90649b0a6b196582a85117c2c760"
EXPECTED_DATA_SHA256 = "fe3315a7588b03330c8546d0f7e1a9b6972a5e5ea767da823ced3aba68cf92b8"
EXPECTED_TRAIN_ROWS = 3089
EXPECTED_VALIDATION_ROWS = 614
EXPECTED_TRAIN_SOURCE_ROWS = 3089
EXPECTED_TRAIN_LABEL_COUNTS = {"0": 334, "1": 335, "2": 289, "3": 317, "4": 290, "5": 305, "6": 307, "7": 309, "8": 295, "9": 308}
EXPECTED_VALIDATION_LABEL_COUNTS = {"0": 63, "1": 71, "2": 61, "3": 60, "4": 62, "5": 58, "6": 56, "7": 64, "8": 55, "9": 64}
EXPECTED_LABEL_NAMES = ["yes", "no", "up", "down", "left", "right", "on", "off", "stop", "go"]

MODEL_FILE_SHA256 = {
    "config.json": "e6a2b489da1b5aed65a8eb8d1e7466fa867ad5643a8bc138ba708bd56b2875c4",
    "model.safetensors": "1d7734884874f1a1513ed9aa760a4f8e97aaa02fd6d93a3a85d27b2ae9ca596b",
    "preprocessor_config.json": "9b5cd03a36fbb8a627c64d98a5b5b126ead95a77720723944487311f0110b666",
}

COMPACT96_DECLARED = {
    "accuracy": 0.9690553746,
    "macro_f1": 0.9697768642,
    "p95_ms_head_only_after_frozen_encoder": 0.1381125,
    "checkpoint_bytes": 308361,
}
RULE_TOLERANCE = 0.005
P95_NOISE_FACTOR = 1.05

COMPACT96_EVIDENCE = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT96-WAVE-20270101.json"
COMPACT96_EVIDENCE_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT96-WAVE-20270101.json"
COMPACT96_EVIDENCE_SHA256 = "a82ba807ccc344db62e25024514256e0b268c9e762f92b493f869112f63d78ea"
COMPACT64_48_TRAINING_AGG = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102" / "aggregate.json"
COMPACT64_48_TRAINING_AGG_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/aggregate.json"
COMPACT64_48_TRAINING_AGG_SHA256 = "93f36e435fce30ea05c805a78e143bf84bcf1d08d3ad529aa2ae7f7b80ce5b62"
COMPACT64_48_LATENCY_AGG = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102" / "aggregate.json"
COMPACT64_48_LATENCY_AGG_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102/aggregate.json"
COMPACT64_48_LATENCY_AGG_SHA256 = "feefd7a9a032e66f74c7a7f91c56220409b5f9e0d77cc41dc84653e2080e4473"
GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256 = "b7545adcefb46b1cad8164f2f60c1a336691cb92939f3d2a2bdea10f78bc1679"

PROBE_ENV_SCRIPT = """import json, shutil, sys
import pyarrow, torch, transformers
props = torch.cuda.get_device_properties(0) if torch.cuda.is_available() else None
print(json.dumps({
    "python": sys.version.split()[0],
    "torch": torch.__version__,
    "cuda_available": bool(torch.cuda.is_available()),
    "cuda_version": torch.version.cuda,
    "gpu_name": props.name if props else None,
    "gpu_vram_gib": round(props.total_memory / (1024 ** 3), 2) if props else None,
    "transformers": transformers.__version__,
    "pyarrow": pyarrow.__version__,
    "tmp_free_gib": round(shutil.disk_usage("/tmp").free / (1024 ** 3), 2),
}, ensure_ascii=False, sort_keys=True))
"""


def file_sha256(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def load_cfg():
    return json.loads(CFG_PATH.read_text(encoding="utf-8"))


def sanitize(text, cfg=None, extra=None) -> str:
    if text is None:
        return ""
    s = str(text)
    replacements = [str(ROOT), str(ROOT.parent), str(ROOT.parent.parent), str(ROOT.parent.parent.parent), str(pathlib.Path.home())]
    for v in (cfg or {}).values():
        if not isinstance(v, dict):
            continue
        for key in ("host", "user", "identity_file", "password", "api_key", "base_url", "probe_command"):
            val = v.get(key)
            if val:
                replacements.append(str(val))
    if extra:
        replacements.extend(str(x) for x in extra if x)
    replacements.extend(["/tmp", "/home/", "/root/"])
    for value in sorted(set(replacements), key=len, reverse=True):
        if value:
            s = s.replace(value, "<redacted>")
    return s


def assert_clean_text(text: str, cfg: dict, extra=None, allow_tmp: int = 0, label: str = "artifact") -> None:
    forbidden = [str(ROOT), str(ROOT.parent), str(ROOT.parent.parent), str(ROOT.parent.parent.parent), str(pathlib.Path.home())]
    for rid in ("gpuhub-a", "gpuhub-b"):
        v = (cfg or {}).get(rid)
        if not isinstance(v, dict):
            continue
        for key in ("host", "user", "identity_file", "password", "api_key", "base_url", "probe_command"):
            val = v.get(key)
            if val and len(str(val)) >= 3:
                forbidden.append(str(val))
    for value in forbidden:
        if value and value in text:
            raise RuntimeError(f"{label} contains forbidden local/provider value")
    if extra:
        for value in extra:
            if value and str(value) in text and str(value) != REMOTE_BASE:
                raise RuntimeError(f"{label} contains forbidden remote scratch path")
    if text.count("/tmp") > allow_tmp:
        raise RuntimeError(f"{label} contains unexpected remote /tmp path")
    if any(x in text for x in ("D:\\", "C:\\", "D:/", "C:/")):
        raise RuntimeError(f"{label} contains Windows absolute path")


def fingerprint_sha256(key) -> str:
    digest = base64.b64encode(hashlib.sha256(key.asbytes()).digest()).decode("ascii").rstrip("=")
    return f"SHA256:{digest}"


def connect(resource: str, cfg: dict):
    v = cfg[resource]
    if v.get("kind") != "gpuhub":
        raise RuntimeError("provider kind mismatch for GPUHub resource")
    last = None
    for _attempt in range(3):
        client = paramiko.SSHClient()
        client.load_system_host_keys()
        client.set_missing_host_key_policy(paramiko.RejectPolicy())
        try:
            client.connect(
                v["host"],
                port=int(v.get("port", 22)),
                username=v["user"],
                look_for_keys=False,
                allow_agent=False,
                timeout=30,
                banner_timeout=30,
                auth_timeout=30,
                key_filename=os.path.expandvars(os.path.expanduser(str(v["identity_file"]))),
            )
            expected = v.get("host_key_sha256")
            if expected and fingerprint_sha256(client.get_transport().get_remote_server_key()) != expected:
                client.close()
                raise RuntimeError("host key fingerprint mismatch")
            client.get_transport().set_keepalive(30)
            return client
        except Exception as exc:
            last = exc
            try:
                client.close()
            except Exception:
                pass
            time.sleep(2)
    raise RuntimeError(f"SSH connection failed after retries: {type(last).__name__}")


def exec_run(client, command: str, timeout: int | None = None):
    _stdin, stdout, stderr = client.exec_command(command, timeout=timeout)
    so = stdout.read().decode("utf-8", "replace")
    se = stderr.read().decode("utf-8", "replace")
    rc = stdout.channel.recv_exit_status()
    return rc, so, se


def write_text_sftp(sftp, text: str, dst: str):
    with sftp.open(dst, "wb") as f:
        f.write(text.encode("utf-8"))


def put_file(sftp, src: pathlib.Path, dst: str):
    sftp.put(str(src), dst, confirm=False)


def head_parameter_count(hidden: int) -> int:
    return (768 + 768) + (768 * hidden + hidden) + (hidden * 10 + 10)


def validate_result_payload(payload: dict, seed: int, variant: str, hidden: int) -> None:
    if payload.get("schema") != "hyperreactor.speech-commands-v0.02.whisper-head/1":
        raise RuntimeError("unexpected result schema")
    if payload.get("seed") != seed or payload.get("variant") != variant or payload.get("hidden_units") != hidden:
        raise RuntimeError("result identity mismatch")
    if payload.get("train_data_sha256") != EXPECTED_TRAIN_SHA256 or payload.get("validation_data_sha256") != EXPECTED_VALIDATION_SHA256:
        raise RuntimeError("result data hash mismatch")
    if payload.get("data_sha256") != EXPECTED_DATA_SHA256:
        raise RuntimeError("result combined data hash mismatch")
    if payload.get("rows_train_source") != EXPECTED_TRAIN_SOURCE_ROWS or payload.get("rows_train_used") != EXPECTED_TRAIN_ROWS or payload.get("rows_validation_used") != EXPECTED_VALIDATION_ROWS:
        raise RuntimeError("result row count mismatch")
    if payload.get("train_label_counts") != EXPECTED_TRAIN_LABEL_COUNTS or payload.get("validation_label_counts") != EXPECTED_VALIDATION_LABEL_COUNTS:
        raise RuntimeError("result label count mismatch")
    if payload.get("speaker_overlap_count") != 0:
        raise RuntimeError("result reports nonzero speaker overlap")
    if payload.get("max_per_class") != MAX_PER_CLASS or payload.get("epochs") != EPOCHS or payload.get("batch") != BATCH:
        raise RuntimeError("result training protocol mismatch")
    if payload.get("classes") != list(range(10)):
        raise RuntimeError("result classes mismatch")
    names = payload.get("class_names") or {}
    if [names.get(str(c)) for c in range(10)] != EXPECTED_LABEL_NAMES:
        raise RuntimeError("result class names mismatch")
    if payload.get("feature_dim") != 768 or payload.get("feature_cache_shared") is not True or payload.get("feature_extraction_passes") != 1:
        raise RuntimeError("result feature-cache protocol mismatch")
    if payload.get("head_parameter_count") != head_parameter_count(hidden):
        raise RuntimeError("result head parameter count mismatch")
    for key in ("frozen_feature_train_sha256", "frozen_feature_validation_sha256"):
        value = payload.get(key)
        if not isinstance(value, str) or len(value) != 64:
            raise RuntimeError("result frozen feature hash malformed")
    cm = payload.get("confusion")
    if not isinstance(cm, list) or len(cm) != 10 or any(not isinstance(row, list) or len(row) != 10 for row in cm):
        raise RuntimeError("result confusion matrix malformed")
    row_sums = [sum(row) for row in cm]
    if row_sums != [EXPECTED_VALIDATION_LABEL_COUNTS[str(c)] for c in range(10)] or sum(row_sums) != EXPECTED_VALIDATION_ROWS:
        raise RuntimeError("result confusion row sums mismatch validation label counts")
    if not (0.0 <= float(payload.get("accuracy", -1)) <= 1.0 and 0.0 <= float(payload.get("macro_f1", -1)) <= 1.0):
        raise RuntimeError("result accuracy/F1 out of range")
    rounds = payload.get("p95_ms_head_only_sensitivity_rounds")
    if not isinstance(rounds, list) or len(rounds) != SENSITIVITY_ROUNDS or payload.get("p95_ms_head_only_sensitivity_rounds_count") != SENSITIVITY_ROUNDS:
        raise RuntimeError("result latency sensitivity rounds malformed")
    primary = float(payload.get("p95_ms_head_only_after_frozen_encoder", -1))
    if primary <= 0 or any(float(x) <= 0 for x in rounds) or abs(float(rounds[0]) - primary) > 1e-12:
        raise RuntimeError("result primary/sensitivity p95 mismatch")
    mean_sens = sum(float(x) for x in rounds) / len(rounds)
    if abs(mean_sens - float(payload.get("p95_ms_head_only_sensitivity_mean", -1))) > 1e-12:
        raise RuntimeError("result sensitivity mean mismatch")
    sha = payload.get("checkpoint_sha256")
    if not isinstance(sha, str) or len(sha) != 64:
        raise RuntimeError("result checkpoint sha malformed")
    if int(payload.get("checkpoint_bytes", 0)) <= 0:
        raise RuntimeError("result checkpoint bytes malformed")


def validate_seed_outputs(seed: int) -> dict:
    local_dir = ARTIFACT_DIR / f"seed{seed}"
    payloads = {}
    for variant in VARIANTS:
        hidden = int(variant.removeprefix("compact"))
        rdir = local_dir / variant
        rj = rdir / "result.json"
        pt = rdir / "result.pt"
        if not rj.exists() or not pt.exists():
            raise RuntimeError(f"missing result files for seed{seed}/{variant}")
        payload = json.loads(rj.read_text(encoding="utf-8"))
        validate_result_payload(payload, seed, variant, hidden)
        actual_bytes = pt.stat().st_size
        actual_sha = file_sha256(pt)
        if actual_bytes != payload.get("checkpoint_bytes") or actual_sha != payload.get("checkpoint_sha256"):
            raise RuntimeError(f"checkpoint hash/bytes mismatch for seed{seed}/{variant}")
        payloads[variant] = payload
    r32 = payloads["compact32"]
    r16 = payloads["compact16"]
    if r32["data_sha256"] != r16["data_sha256"] or r32["frozen_feature_train_sha256"] != r16["frozen_feature_train_sha256"] or r32["frozen_feature_validation_sha256"] != r16["frozen_feature_validation_sha256"]:
        raise RuntimeError(f"shared data/feature mismatch between variants for seed{seed}")
    return payloads


def queue_snapshot(status: dict) -> dict:
    plan = status["plan"]
    resources = {r["id"]: r for r in plan["resources"]}
    tasks = {t["id"]: t for t in plan["tasks"]}
    now_us = int(time.time() * 1_000_000)
    return {
        "plan_revision": plan["revision"],
        "digest": status["digest"],
        "leases": len(status["leases"]),
        "resources": {
            rid: {
                "state": resources[rid].get("state"),
                "probe_at_us": resources[rid].get("probe_at_us"),
                "probe_age_seconds": (round((now_us - int(resources[rid]["probe_at_us"])) / 1e6, 1) if resources[rid].get("probe_at_us") is not None else None),
                "capacity": resources[rid].get("capacity"),
                "architecture": resources[rid].get("architecture"),
            }
            for rid in ("gpuhub-a", "gpuhub-b")
        },
        "slots": {
            n["task_id"]: {
                "state": tasks[n["task_id"]]["state"],
                "resource": tasks[n["task_id"]]["required"]["resource_id"],
                "owner_label": tasks[n["task_id"]].get("context", {}).get("owner_label"),
                "priority": tasks[n["task_id"]].get("priority"),
                "purpose": tasks[n["task_id"]].get("purpose"),
            }
            for n in NODES
        },
    }


def load_compact96_reference():
    runs = []
    for resource in ("gpuhub-a", "gpuhub-b"):
        d = ROOT / "artifacts" / f"speech-commands-compact96-{resource}-20270101"
        payload = json.loads((d / "result.json").read_text(encoding="utf-8"))
        pt = d / "result.pt"
        actual_bytes = pt.stat().st_size
        actual_sha = file_sha256(pt)
        if actual_sha != payload["checkpoint_sha256"] or actual_bytes != COMPACT96_DECLARED["checkpoint_bytes"]:
            raise RuntimeError("compact96 reference checkpoint mismatch")
        if payload.get("data_sha256") != EXPECTED_DATA_SHA256 or payload.get("rows_train_used") != EXPECTED_TRAIN_ROWS or payload.get("rows_validation_used") != EXPECTED_VALIDATION_ROWS:
            raise RuntimeError("compact96 reference data mismatch")
        runs.append({
            "resource": resource,
            "accuracy": payload["accuracy"],
            "macro_f1": payload["macro_f1"],
            "p95_ms_head_only_after_frozen_encoder": payload["p95_ms_head_only_after_frozen_encoder"],
            "checkpoint_bytes": actual_bytes,
            "checkpoint_sha256": actual_sha,
            "rows_train_used": payload["rows_train_used"],
            "rows_validation_used": payload["rows_validation_used"],
            "data_sha256": payload["data_sha256"],
        })
    mean = {
        "accuracy": sum(r["accuracy"] for r in runs) / len(runs),
        "macro_f1": sum(r["macro_f1"] for r in runs) / len(runs),
        "p95_ms_head_only_after_frozen_encoder": sum(r["p95_ms_head_only_after_frozen_encoder"] for r in runs) / len(runs),
        "checkpoint_bytes": sum(r["checkpoint_bytes"] for r in runs) / len(runs),
    }
    for key in ("accuracy", "macro_f1", "p95_ms_head_only_after_frozen_encoder"):
        if abs(mean[key] - COMPACT96_DECLARED[key]) > 1e-9:
            raise RuntimeError(f"compact96 reference mean mismatch for {key}")
    if mean["checkpoint_bytes"] != COMPACT96_DECLARED["checkpoint_bytes"]:
        raise RuntimeError("compact96 reference checkpoint bytes mismatch")
    if not COMPACT96_EVIDENCE.exists() or file_sha256(COMPACT96_EVIDENCE) != COMPACT96_EVIDENCE_SHA256:
        raise RuntimeError("compact96 evidence missing or SHA mismatch")
    return {"source": "recomputed from compact96 per-run artifacts", "runs": runs, "mean": mean}


def load_compact64_48_reference():
    if not COMPACT64_48_TRAINING_AGG.exists() or file_sha256(COMPACT64_48_TRAINING_AGG) != COMPACT64_48_TRAINING_AGG_SHA256:
        raise RuntimeError("compact64/48 training aggregate missing or SHA mismatch")
    if not COMPACT64_48_LATENCY_AGG.exists() or file_sha256(COMPACT64_48_LATENCY_AGG) != COMPACT64_48_LATENCY_AGG_SHA256:
        raise RuntimeError("compact64/48 latency aggregate missing or SHA mismatch")
    training = json.loads(COMPACT64_48_TRAINING_AGG.read_text(encoding="utf-8"))
    latency = json.loads(COMPACT64_48_LATENCY_AGG.read_text(encoding="utf-8"))
    refs = {}
    for variant in ("compact64", "compact48"):
        tv = training["variants"][variant]
        lv = latency["variants"][variant]
        tm = tv["mean"]
        lm = lv["mean"]
        gpu_p95 = lm["p95_ms_post_training_mode_gpuhub_remeasure"]
        if abs(tm["accuracy"] - lm["accuracy"]) > 1e-12 or abs(tm["macro_f1"] - lm["macro_f1"]) > 1e-12 or int(round(tm["checkpoint_bytes"])) != int(lm["checkpoint_bytes"]):
            raise RuntimeError(f"compact64/48 reference accuracy/latency mismatch for {variant}")
        refs[variant] = {
            "hidden_units": int(variant.removeprefix("compact")),
            "accuracy": tm["accuracy"],
            "macro_f1": tm["macro_f1"],
            "p95_ms_head_only_gpuhub_same_hardware_remeasure": gpu_p95,
            "p95_ms_head_only_dragonrange_training_wave": tm["p95_ms_head_only_after_frozen_encoder"],
            "checkpoint_bytes": int(round(tm["checkpoint_bytes"])),
            "checkpoint_sha256": list(tm["checkpoint_sha256"]),
            "training_wave_decision_status": tv["decision"]["status"],
            "training_aggregate_relative_path": COMPACT64_48_TRAINING_AGG_REL,
            "training_aggregate_sha256": COMPACT64_48_TRAINING_AGG_SHA256,
            "same_hardware_gpuhub_remeasure_decision_status": lv["decision"]["status"],
            "same_hardware_gpuhub_remeasure_all_predeclared_conditions_passed": bool(lv["decision"]["all_predeclared_conditions_passed"]),
            "latency_aggregate_relative_path": COMPACT64_48_LATENCY_AGG_REL,
            "latency_aggregate_sha256": COMPACT64_48_LATENCY_AGG_SHA256,
        }
    return refs


def load_existing_run(seed: int, node: dict) -> dict | None:
    local_dir = ARTIFACT_DIR / f"seed{seed}"
    try:
        payloads = validate_seed_outputs(seed)
    except Exception:
        return None
    rr = local_dir / "runner_result.json"
    if not rr.exists():
        return None
    try:
        prev = json.loads(rr.read_text(encoding="utf-8"))
    except Exception:
        return None
    if not prev.get("remote_cleanup_ok", False) or prev.get("returncode") != 0 or prev.get("status") != "done":
        return None
    if prev.get("seed") != seed or prev.get("resource") != node["resource"] or prev.get("task_id") != node["task_id"]:
        return None
    return {
        "task_id": node["task_id"],
        "resource": node["resource"],
        "seed": seed,
        "variants": list(VARIANTS),
        "status": "done",
        "returncode": 0,
        "missing_files": [],
        "remote_cleanup_ok": True,
        "reused_existing_result": True,
        "data_preparation": prev.get("data_preparation"),
        "device_environment": prev.get("device_environment"),
        "queue_outcome": "done",
        "variants_payloads": payloads,
    }


def preflight(dry_run: bool, resume: bool):
    # In-memory syntax checks; no bytecode files written.
    compile(SCRIPT.read_text(encoding="utf-8"), SCRIPT.name, "exec")
    compile(RUNNER.read_text(encoding="utf-8"), RUNNER.name, "exec")

    cfg = load_cfg()
    for node in NODES:
        v = cfg.get(node["resource"])
        if not isinstance(v, dict) or v.get("kind") != "gpuhub":
            raise SystemExit(f"GPUHub provider config missing for {node['resource']}")
        for key in ("host", "port", "user", "identity_file"):
            if key not in v or v[key] in (None, ""):
                raise SystemExit(f"GPUHub provider config incomplete for {node['resource']}")

    if not SCRIPT.exists():
        raise SystemExit("head script is missing")
    for path, expected_sha, label in (
        (DATA_TRAIN_SOURCE, EXPECTED_TRAIN_SHA256, "compact96-derived train parquet"),
        (DATA_VALIDATION_SOURCE, EXPECTED_VALIDATION_SHA256, "compact96-derived validation parquet"),
        (PUBLIC_VALIDATION_SOURCE, EXPECTED_SOURCE_SHA256, "public validation shard"),
    ):
        if not path.exists() or file_sha256(path) != expected_sha:
            raise SystemExit(f"{label} is missing or does not match the expected data hash")
    model_files = {}
    for name, expected_sha in MODEL_FILE_SHA256.items():
        p = MODEL / name
        if not p.exists():
            raise SystemExit(f"Whisper-small cache file is missing: {name}")
        actual_sha = file_sha256(p)
        if actual_sha != expected_sha:
            raise SystemExit(f"Whisper-small cache file SHA mismatch: {name}")
        model_files[name] = {"sha256": actual_sha, "bytes": p.stat().st_size}
    direct_model_files = [p for p in sorted(MODEL.iterdir()) if p.is_file()]

    compact96 = load_compact96_reference()
    compact64_48 = load_compact64_48_reference()
    thresholds = {
        "mean_accuracy_min_inclusive": compact96["mean"]["accuracy"] - RULE_TOLERANCE,
        "mean_macro_f1_min_inclusive": compact96["mean"]["macro_f1"] - RULE_TOLERANCE,
        "mean_head_p95_ms_max_inclusive": compact96["mean"]["p95_ms_head_only_after_frozen_encoder"] * P95_NOISE_FACTOR,
        "checkpoint_bytes_max_exclusive": COMPACT96_DECLARED["checkpoint_bytes"],
    }

    store = QueueStore(Q)
    status = store.status()
    if status["leases"]:
        raise SystemExit(f"active queue leases present: {len(status['leases'])}")
    plan = status["plan"]
    resources = {r["id"]: r for r in plan["resources"]}
    tasks = {t["id"]: t for t in plan["tasks"]}
    now_us = int(time.time() * 1_000_000)
    node_info = []
    for node in NODES:
        rid = node["resource"]
        tid = node["task_id"]
        if rid not in resources or tid not in tasks:
            raise SystemExit(f"queue resource or slot missing for {rid}")
        task = tasks[tid]
        if task["required"]["resource_id"] != rid:
            raise SystemExit(f"queue slot resource mismatch for {tid}")
        if task["state"] not in ("done", "failed", "cancelled", "expired", "queued"):
            raise SystemExit(f"queue slot is not terminal or queued: {tid} state={task['state']}")
        if task.get("context", {}).get("owner_label") != GROUP:
            raise SystemExit(f"queue slot belongs to another group: {tid}")
        cap = resources[rid].get("capacity") or {}
        req = task["required"]
        if req.get("cpu_threads", 0) > cap.get("cpu_threads", 0) or req.get("gpu_vram_gib", 0) > cap.get("gpu_vram_gib", 0) or req.get("ram_gib", 0) > cap.get("ram_gib", 0):
            raise SystemExit(f"queue slot requirements exceed capacity for {tid}")
        gpus = int(cap.get("gpu_count", 0))
        if any(int(i) < 0 or int(i) >= gpus for i in req.get("gpu_indices", [])):
            raise SystemExit(f"queue slot GPU index exceeds capacity for {tid}")
        res = resources[rid]
        probe_at = res.get("probe_at_us")
        age_us = (now_us - int(probe_at)) if probe_at is not None else None
        if res.get("state") != "ready":
            raise SystemExit(f"GPUHub resource not ready: {rid} state={res.get('state')}")
        if age_us is None or age_us < 0 or age_us > PROBE_MAX_AGE_US:
            raise SystemExit(f"GPUHub probe is stale or missing for {rid}; run provider_probe.py --force before claiming")
        node_info.append({
            "resource": rid,
            "task_id": tid,
            "seed": node["seed"],
            "slot_state": task["state"],
            "resource_state": res["state"],
            "probe_age_seconds": round(age_us / 1e6, 1),
            "capacity": cap,
            "required": req,
            "resource_architecture": res.get("architecture"),
        })

    existing_valid = {}
    if ARTIFACT_DIR.exists():
        existing_files = [p for p in ARTIFACT_DIR.rglob("*") if p.is_file()]
        if existing_files and not resume:
            raise SystemExit("artifact directory is not empty; refusing overwrite (use --resume only for validated completed seeds)")
        if existing_files:
            for node in NODES:
                seed = node["seed"]
                seed_dir = ARTIFACT_DIR / f"seed{seed}"
                if seed_dir.exists() and any(p.is_file() for p in seed_dir.rglob("*")):
                    if tasks[node["task_id"]]["state"] != "done":
                        raise SystemExit(f"existing artifacts for seed{seed} exist but queue slot is not done; resolve manually")
                    valid = load_existing_run(seed, node)
                    if valid is None:
                        raise SystemExit(f"existing artifacts for seed{seed} are partial or invalid; resolve manually")
                    existing_valid[seed] = valid

    summary = {
        "mode": "dry_run" if dry_run else "run_preflight",
        "wave": "SPEECH-COMMANDS-COMPACT32-16-WAVE-20270102",
        "owner": OWNER,
        "group": GROUP,
        "nodes": node_info,
        "queue_leases": len(status["leases"]),
        "queue_plan_revision": plan["revision"],
        "queue_digest": status["digest"],
        "variants": list(VARIANTS),
        "hiddens": HIDDENS,
        "seeds": [n["seed"] for n in NODES],
        "epochs": EPOCHS,
        "feature_extraction_batch": BATCH,
        "max_per_class": MAX_PER_CLASS,
        "omp_mkl_threads": CPU_THREADS,
        "latency_primary_protocol": "single 20-warmup + 200-timed-call post-training train-mode round, probe dx[:1], CUDA sync after every call (identical to compact96/64/48 scripts)",
        "latency_sensitivity_rounds": SENSITIVITY_ROUNDS,
        "data_source_mode": "exact_compact96_derived_parquets",
        "data_source_parquets": [DATA_TRAIN_SOURCE.name, DATA_VALIDATION_SOURCE.name],
        "public_source_shard": PUBLIC_VALIDATION_SOURCE.name,
        "public_source_shard_sha256": EXPECTED_SOURCE_SHA256,
        "expected_train_sha256": EXPECTED_TRAIN_SHA256,
        "expected_validation_sha256": EXPECTED_VALIDATION_SHA256,
        "expected_data_sha256": EXPECTED_DATA_SHA256,
        "expected_rows": {"train": EXPECTED_TRAIN_ROWS, "validation": EXPECTED_VALIDATION_ROWS},
        "model_files": model_files,
        "model_direct_upload_file_count": len(direct_model_files),
        "model_direct_upload_bytes": sum(p.stat().st_size for p in direct_model_files),
        "compact96_baseline_mean": compact96["mean"],
        "compact96_declared_reference": COMPACT96_DECLARED,
        "compact64_compact48_reference": compact64_48,
        "predeclared_thresholds": thresholds,
        "head_script": {"relative_path": "model-training-20270101/" + SCRIPT.name, "sha256": file_sha256(SCRIPT), "bytes": SCRIPT.stat().st_size},
        "runner_script": {"relative_path": "model-training-20270101/" + RUNNER.name, "sha256": file_sha256(RUNNER), "bytes": RUNNER.stat().st_size},
        "existing_completed_seeds": sorted(existing_valid),
        "remote_scratch_constant": REMOTE_BASE,
    }
    return {
        "cfg": cfg,
        "summary": summary,
        "thresholds": thresholds,
        "compact96": compact96,
        "compact64_48": compact64_48,
        "existing_valid": existing_valid,
        "queue_status": status,
        "model_files": model_files,
        "model_direct_files": direct_model_files,
    }


def run_node(node: dict, cfg: dict, pre: dict):
    resource = node["resource"]
    task_id = node["task_id"]
    seed = node["seed"]
    store = QueueStore(Q)
    local_dir = ARTIFACT_DIR / f"seed{seed}"
    local_dir.mkdir(parents=True, exist_ok=True)
    out = {
        "task_id": task_id,
        "resource": resource,
        "seed": seed,
        "variants": list(VARIANTS),
        "status": "failed",
        "returncode": None,
        "data_source_mode": "exact_compact96_derived_parquets",
        "missing_files": [],
        "remote_cleanup_ok": False,
        "reused_existing_result": False,
        "requeued": False,
    }
    claim = None
    client = None
    remote_clean = False
    extra = []
    try:
        st = store.status()
        task = next((t for t in st["plan"]["tasks"] if t["id"] == task_id), None)
        if task is None:
            raise RuntimeError("queue slot missing")
        if task["state"] != "queued":
            if task["state"] not in ("done", "failed", "cancelled", "expired"):
                raise RuntimeError(f"queue slot not claimable: {task['state']}")
            store.requeue(task_id, actor=OWNER, detail="reused terminal GPUHub slot for speech-commands compact32/16 wave 20270102")
            out["requeued"] = True
        claim = store.claim_next(OWNER, GROUP, task_id=task_id, lease_us=LEASE_US)
        out["lease_epoch"] = claim["fence_epoch"]
        out["lease_task_id"] = claim["task_id"]
        print(f"[{resource}] lease claimed task={task_id} epoch={claim['fence_epoch']}", flush=True)

        client = connect(resource, cfg)
        remote_root = f"{REMOTE_BASE}/{resource}"
        extra = [remote_root, REMOTE_BASE, task_id]
        prep_cmd = (
            f"rm -rf {remote_root} && mkdir -p {remote_root}/scripts {remote_root}/data {remote_root}/model {remote_root}/out "
            f"&& test -d {remote_root}/out"
        )
        rc_prep, _so_prep, _se_prep = exec_run(client, prep_cmd, timeout=60)
        if rc_prep != 0:
            raise RuntimeError("remote workdir preparation failed")

        t_up = time.perf_counter()
        sftp = client.open_sftp()
        try:
            put_file(sftp, SCRIPT, remote_root + "/scripts/speech_commands_head.py")
            write_text_sftp(sftp, PROBE_ENV_SCRIPT, remote_root + "/scripts/probe_env.py")
            put_file(sftp, DATA_TRAIN_SOURCE, remote_root + "/data/train.parquet")
            put_file(sftp, DATA_VALIDATION_SOURCE, remote_root + "/data/validation.parquet")
            model_file_count = 0
            model_file_bytes = 0
            for p in pre["model_direct_files"]:
                put_file(sftp, p, remote_root + "/model/" + p.name)
                model_file_count += 1
                model_file_bytes += p.stat().st_size
        finally:
            sftp.close()
        out["upload_seconds"] = time.perf_counter() - t_up
        out["uploaded_model_file_count"] = model_file_count
        out["uploaded_model_bytes"] = model_file_bytes
        print(f"[{resource}] inputs uploaded in {out['upload_seconds']:.1f}s (model_files={model_file_count}, model_bytes={model_file_bytes})", flush=True)

        required_remote = {
            "data/train.parquet": EXPECTED_TRAIN_SHA256,
            "data/validation.parquet": EXPECTED_VALIDATION_SHA256,
            "model/config.json": MODEL_FILE_SHA256["config.json"],
            "model/model.safetensors": MODEL_FILE_SHA256["model.safetensors"],
            "model/preprocessor_config.json": MODEL_FILE_SHA256["preprocessor_config.json"],
        }
        hash_cmd = f"cd {remote_root} && sha256sum " + " ".join(required_remote.keys())
        rc_v, so_v, _se_v = exec_run(client, hash_cmd, timeout=600)
        if rc_v != 0:
            raise RuntimeError("remote uploaded-file hash command failed")
        got_hashes = {}
        for line in so_v.splitlines():
            parts = line.strip().split()
            if len(parts) >= 2:
                got_hashes[parts[1]] = parts[0]
        for rel, expected_sha in required_remote.items():
            if got_hashes.get(rel) != expected_sha:
                raise RuntimeError(f"remote uploaded file hash mismatch: {rel}")
        out["remote_upload_hashes_verified"] = True
        print(f"[{resource}] remote data/model hashes verified", flush=True)

        probe_cmd = (
            f"cd {remote_root} && HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS={CPU_THREADS} "
            f"MKL_NUM_THREADS={CPU_THREADS} python3 -u scripts/probe_env.py"
        )
        rc_p, so_p, _se_p = exec_run(client, probe_cmd, timeout=180)
        if rc_p != 0:
            raise RuntimeError("remote environment probe failed")
        try:
            env = json.loads([line for line in so_p.splitlines() if line.strip()][-1])
        except Exception:
            raise RuntimeError("could not parse remote environment probe")
        out["device_environment"] = env
        print(f"[{resource}] env python={env.get('python')} torch={env.get('torch')} gpu={env.get('gpu_name')} vram={env.get('gpu_vram_gib')}", flush=True)

        train_cmd = (
            f"cd {remote_root} && HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS={CPU_THREADS} MKL_NUM_THREADS={CPU_THREADS} "
            "CUDA_VISIBLE_DEVICES=0 python3 -u scripts/speech_commands_head.py "
            "--model model --train-parquet data/train.parquet --validation-parquet data/validation.parquet "
            f"--device cuda:0 --seed {seed} --epochs {EPOCHS} --batch {BATCH} --max-per-class {MAX_PER_CLASS} "
            f"--labels {LABELS} --hiddens {HIDDENS} --latency-sensitivity-rounds {SENSITIVITY_ROUNDS} --out-dir out"
        )
        t_train = time.perf_counter()
        rc, so, se = exec_run(client, train_cmd, timeout=3600)
        out["returncode"] = rc
        out["train_wall_seconds"] = time.perf_counter() - t_train
        out["stdout_tail"] = sanitize(so[-4000:], cfg, extra)
        out["stderr_tail"] = sanitize(se[-2000:], cfg, extra)
        print(f"[{resource}] training rc={rc} wall={out['train_wall_seconds']:.1f}s", flush=True)

        sftp = client.open_sftp()
        missing = []
        try:
            for variant in VARIANTS:
                for name in ("result.json", "result.pt"):
                    dst = local_dir / variant / name
                    dst.parent.mkdir(parents=True, exist_ok=True)
                    try:
                        sftp.get(remote_root + f"/out/{variant}/{name}", str(dst))
                    except IOError:
                        missing.append(f"{variant}/{name}")
                        try:
                            dst.unlink()
                        except OSError:
                            pass
        finally:
            sftp.close()
        out["missing_files"] = missing
        if rc == 0 and not missing:
            try:
                validate_seed_outputs(seed)
            except Exception as exc:
                out["validation_error"] = sanitize(str(exc), cfg, extra)[:500]
                out["status"] = "failed"
                print(f"[{resource}] local result validation failed: {out['validation_error']}", flush=True)
            else:
                out["status"] = "done"
                print(f"[{resource}] results downloaded and validated", flush=True)
        else:
            out["status"] = "failed"
    except Exception as exc:
        out["status"] = "failed"
        out["exception_type"] = type(exc).__name__
        out["exception_message"] = sanitize(str(exc), cfg, extra)[:500]
        print(f"[{resource}] failed: {out['exception_type']} {out['exception_message']}", flush=True)
    finally:
        if client is not None:
            remote_root = f"{REMOTE_BASE}/{resource}"
            cleanup_cmd = f"rm -rf {remote_root} && (test ! -e {remote_root} && echo ABSENT || echo PRESENT)"
            try:
                rc_c, so_c, _se_c = exec_run(client, cleanup_cmd, timeout=60)
                remote_clean = rc_c == 0 and "ABSENT" in so_c and "PRESENT" not in so_c
            except Exception:
                remote_clean = False
            if not remote_clean:
                try:
                    client.close()
                except Exception:
                    pass
                try:
                    client2 = connect(resource, cfg)
                    rc_c, so_c, _se_c = exec_run(client2, cleanup_cmd, timeout=60)
                    remote_clean = rc_c == 0 and "ABSENT" in so_c and "PRESENT" not in so_c
                    client2.close()
                except Exception:
                    remote_clean = False
            try:
                client.close()
            except Exception:
                pass
        out["remote_cleanup_ok"] = bool(remote_clean)
        if not remote_clean:
            out["status"] = "failed"
        if claim is not None:
            outcome = "done" if (out.get("status") == "done" and remote_clean) else "failed"
            try:
                store.release(task_id, OWNER, claim["fence_token"], outcome, f"returncode={out.get('returncode')};cleanup={int(remote_clean)}")
                out["queue_outcome"] = outcome
            except Exception as exc:
                out["queue_release_error"] = sanitize(str(exc), cfg, extra)[:300]
            print(f"[{resource}] finished status={out.get('status')} rc={out.get('returncode')} cleanup={remote_clean} queue_outcome={out.get('queue_outcome')}", flush=True)
        try:
            local_dir.mkdir(parents=True, exist_ok=True)
            text = json.dumps(out, ensure_ascii=False, indent=2) + "\n"
            assert_clean_text(text, cfg, extra=[REMOTE_BASE], allow_tmp=0, label="runner_result")
            (local_dir / "runner_result.json").write_text(text, encoding="utf-8")
        except Exception as exc:
            print(f"[{resource}] runner_result write failed: {sanitize(str(exc), cfg, extra)[:200]}", flush=True)
    return out


def final_remote_cleanup(cfg: dict) -> dict:
    out = {}
    for node in NODES:
        rid = node["resource"]
        info = {"base_removed": False, "base_absent": False, "residual_training_process_count": None, "attempts": 0}
        for attempt in (1, 2):
            info["attempts"] = attempt
            client = None
            try:
                client = connect(rid, cfg)
                cmd = (
                    f"rm -rf {REMOTE_BASE}; "
                    f"if [ -e {REMOTE_BASE} ]; then echo BASE_PRESENT; else echo BASE_ABSENT; fi; "
                    "pgrep -f '[s]peech_commands_head.py.*--hiddens 32,16' | wc -l"
                )
                rc, so, _se = exec_run(client, cmd, timeout=60)
                lines = [x.strip() for x in so.splitlines() if x.strip()]
                absent = "BASE_ABSENT" in lines and "BASE_PRESENT" not in lines
                residual = None
                for line in reversed(lines):
                    if line.isdigit():
                        residual = int(line)
                        break
                info["base_removed"] = bool(rc == 0 and absent)
                info["base_absent"] = bool(rc == 0 and absent)
                info["residual_training_process_count"] = residual
                if info["base_absent"] and residual == 0:
                    break
            except Exception as exc:
                info["error_type"] = type(exc).__name__
            finally:
                if client is not None:
                    try:
                        client.close()
                    except Exception:
                        pass
        out[rid] = info
    return out


def verify_remote_base_absent(cfg: dict) -> dict:
    out = {}
    for node in NODES:
        rid = node["resource"]
        info = {"base_absent": False, "attempts": 0}
        for attempt in (1, 2):
            info["attempts"] = attempt
            client = None
            try:
                client = connect(rid, cfg)
                rc, so, _se = exec_run(client, f"if [ -e {REMOTE_BASE} ]; then echo PRESENT; else echo ABSENT; fi", timeout=60)
                lines = [x.strip() for x in so.splitlines() if x.strip()]
                info["base_absent"] = bool(rc == 0 and "ABSENT" in lines and "PRESENT" not in lines)
                if info["base_absent"]:
                    break
            except Exception as exc:
                info["error_type"] = type(exc).__name__
            finally:
                if client is not None:
                    try:
                        client.close()
                    except Exception:
                        pass
        out[rid] = info
    return out


def build_aggregate(cleanup_info: dict):
    runs_by_variant = {v: [] for v in VARIANTS}
    payloads_by_seed = {}
    for node in NODES:
        seed = node["seed"]
        payloads = validate_seed_outputs(seed)
        payloads_by_seed[seed] = payloads
        for variant in VARIANTS:
            hidden = int(variant.removeprefix("compact"))
            rdir = ARTIFACT_DIR / f"seed{seed}" / variant
            d = payloads[variant]
            pt = rdir / "result.pt"
            actual_bytes = pt.stat().st_size
            actual_sha = file_sha256(pt)
            if actual_bytes != d.get("checkpoint_bytes") or actual_sha != d.get("checkpoint_sha256"):
                raise RuntimeError(f"checkpoint hash/bytes mismatch for seed{seed}/{variant}")
            runs_by_variant[variant].append({
                "resource": node["resource"],
                "seed": seed,
                "variant": variant,
                "hidden_units": hidden,
                "accuracy": d["accuracy"],
                "macro_f1": d["macro_f1"],
                "confusion": d["confusion"],
                "p95_ms_head_only_after_frozen_encoder": d["p95_ms_head_only_after_frozen_encoder"],
                "p95_ms_head_only_sensitivity_rounds": d["p95_ms_head_only_sensitivity_rounds"],
                "p95_ms_head_only_sensitivity_mean": d["p95_ms_head_only_sensitivity_mean"],
                "checkpoint_bytes": actual_bytes,
                "checkpoint_sha256": actual_sha,
                "checkpoint_relative_path": f"{ARTIFACT_REL}/seed{seed}/{variant}/result.pt",
                "result_relative_path": f"{ARTIFACT_REL}/seed{seed}/{variant}/result.json",
                "train_seconds": d["train_seconds"],
                "shared_feature_pipeline_seconds": d["shared_feature_pipeline_seconds"],
                "total_variant_pipeline_seconds": d["total_variant_pipeline_seconds"],
                "rows_train_source": d["rows_train_source"],
                "rows_train_used": d["rows_train_used"],
                "rows_validation_used": d["rows_validation_used"],
                "train_label_counts": d["train_label_counts"],
                "validation_label_counts": d["validation_label_counts"],
                "max_per_class": d["max_per_class"],
                "classes": d["classes"],
                "class_names": d["class_names"],
                "speaker_overlap_count": d["speaker_overlap_count"],
                "train_data_sha256": d["train_data_sha256"],
                "validation_data_sha256": d["validation_data_sha256"],
                "data_sha256": d["data_sha256"],
                "feature_dim": d["feature_dim"],
                "feature_cache_shared": d["feature_cache_shared"],
                "feature_extraction_passes": d["feature_extraction_passes"],
                "frozen_feature_train_sha256": d["frozen_feature_train_sha256"],
                "frozen_feature_validation_sha256": d["frozen_feature_validation_sha256"],
                "head_parameter_count": d["head_parameter_count"],
                "epochs": d["epochs"],
                "batch": d["batch"],
                "device": d["device"],
                "latency_protocol": d["latency_protocol"],
                "warning": d["warning"],
                "source_shard_train": d.get("source_shard_train"),
                "source_shard_validation": d.get("source_shard_validation"),
            })

    # Cross-variant/cross-seed consistency of data and shared frozen features.
    for node in NODES:
        seed = node["seed"]
        r32 = next(r for r in runs_by_variant["compact32"] if r["seed"] == seed)
        r16 = next(r for r in runs_by_variant["compact16"] if r["seed"] == seed)
        if r32["data_sha256"] != r16["data_sha256"] or r32["frozen_feature_train_sha256"] != r16["frozen_feature_train_sha256"] or r32["frozen_feature_validation_sha256"] != r16["frozen_feature_validation_sha256"]:
            raise RuntimeError(f"shared data/feature mismatch between variants for seed{seed}")
    feature_consistency = {}
    for variant in VARIANTS:
        runs = runs_by_variant[variant]
        if len(runs) != 2:
            raise RuntimeError(f"expected two runs for {variant}")
        if runs[0]["data_sha256"] != runs[1]["data_sha256"] or runs[0]["frozen_feature_validation_sha256"] != runs[1]["frozen_feature_validation_sha256"]:
            raise RuntimeError(f"shared data/validation-feature mismatch across seeds for {variant}")
        feature_consistency[variant] = {
            "validation_feature_sha256": runs[0]["frozen_feature_validation_sha256"],
            "matches_gpuhub_latency_remeasure_reference": runs[0]["frozen_feature_validation_sha256"] == GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256,
            "train_feature_sha256_by_seed": {str(r["seed"]): r["frozen_feature_train_sha256"] for r in runs},
        }

    compact96 = load_compact96_reference()
    compact64_48 = load_compact64_48_reference()
    for key in ("accuracy", "macro_f1", "p95_ms_head_only_after_frozen_encoder"):
        if abs(compact96["mean"][key] - COMPACT96_DECLARED[key]) > 1e-9:
            raise RuntimeError(f"compact96 reference mean mismatch for {key}")
    if compact96["mean"]["checkpoint_bytes"] != COMPACT96_DECLARED["checkpoint_bytes"]:
        raise RuntimeError("compact96 reference checkpoint bytes mismatch")
    thresholds = {
        "mean_accuracy_min_inclusive": compact96["mean"]["accuracy"] - RULE_TOLERANCE,
        "mean_macro_f1_min_inclusive": compact96["mean"]["macro_f1"] - RULE_TOLERANCE,
        "mean_head_p95_ms_max_inclusive": compact96["mean"]["p95_ms_head_only_after_frozen_encoder"] * P95_NOISE_FACTOR,
        "checkpoint_bytes_max_exclusive": COMPACT96_DECLARED["checkpoint_bytes"],
    }

    variants = {}
    for variant in VARIANTS:
        runs = runs_by_variant[variant]
        mean_acc = sum(r["accuracy"] for r in runs) / len(runs)
        mean_f1 = sum(r["macro_f1"] for r in runs) / len(runs)
        mean_p95 = sum(r["p95_ms_head_only_after_frozen_encoder"] for r in runs) / len(runs)
        mean_p95_sens = sum(r["p95_ms_head_only_sensitivity_mean"] for r in runs) / len(runs)
        mean_bytes = sum(r["checkpoint_bytes"] for r in runs) / len(runs)
        checks = {
            "mean_accuracy_ge_compact96_mean_minus_0.005": mean_acc >= compact96["mean"]["accuracy"] - RULE_TOLERANCE,
            "mean_macro_f1_ge_compact96_mean_minus_0.005": mean_f1 >= compact96["mean"]["macro_f1"] - RULE_TOLERANCE,
            "mean_head_p95_le_compact96_mean_times_1.05": mean_p95 <= compact96["mean"]["p95_ms_head_only_after_frozen_encoder"] * P95_NOISE_FACTOR,
            "all_checkpoint_bytes_lt_308361": all(r["checkpoint_bytes"] < COMPACT96_DECLARED["checkpoint_bytes"] for r in runs),
        }
        status = "compact_footprint_advisory_candidate" if all(checks.values()) else "diagnostic"
        src = compact96["mean"]
        c64 = compact64_48["compact64"]
        c48 = compact64_48["compact48"]
        variants[variant] = {
            "hidden_units": int(variant.removeprefix("compact")),
            "runs": runs,
            "mean": {
                "accuracy": mean_acc,
                "macro_f1": mean_f1,
                "p95_ms_head_only_after_frozen_encoder": mean_p95,
                "p95_ms_head_only_sensitivity_5round_mean": mean_p95_sens,
                "checkpoint_bytes": mean_bytes,
                "checkpoint_sha256": [r["checkpoint_sha256"] for r in runs],
                "train_seconds": sum(r["train_seconds"] for r in runs) / len(runs),
                "shared_feature_pipeline_seconds": sum(r["shared_feature_pipeline_seconds"] for r in runs) / len(runs),
            },
            "sensitivity": {
                "protocol": "mean over seeds of each seed's arithmetic mean of 5 predeclared post-training train-mode head-only p95 rounds (first round equals primary p95); not used to change the predeclared primary status",
                "mean_head_p95_5round_ms": mean_p95_sens,
                "threshold_max_ms_same_as_primary": thresholds["mean_head_p95_ms_max_inclusive"],
                "passed_same_threshold": mean_p95_sens <= thresholds["mean_head_p95_ms_max_inclusive"],
                "delta_vs_compact64_gpuhub_5round_mean_ms": mean_p95_sens - c64["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "ratio_vs_compact64_gpuhub_5round_mean": mean_p95_sens / c64["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "delta_vs_compact48_gpuhub_5round_mean_ms": mean_p95_sens - c48["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "ratio_vs_compact48_gpuhub_5round_mean": mean_p95_sens / c48["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "like_for_like_note": "compact64/48 GPUHub remeasure p95 values are means of 5 per-head rounds; these sensitivity deltas/ratios compare like-for-like 5-round means.",
            },
            "delta_vs_compact96": {
                "accuracy": mean_acc - src["accuracy"],
                "macro_f1": mean_f1 - src["macro_f1"],
                "p95_ms_head_only_after_frozen_encoder": mean_p95 - src["p95_ms_head_only_after_frozen_encoder"],
                "p95_ratio": mean_p95 / src["p95_ms_head_only_after_frozen_encoder"],
                "checkpoint_bytes": mean_bytes - src["checkpoint_bytes"],
                "checkpoint_bytes_reduction_fraction": (src["checkpoint_bytes"] - mean_bytes) / src["checkpoint_bytes"],
            },
            "delta_vs_compact64": {
                "accuracy": mean_acc - c64["accuracy"],
                "macro_f1": mean_f1 - c64["macro_f1"],
                "p95_ms_head_only_gpuhub_same_hardware_remeasure": mean_p95 - c64["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "p95_ratio_vs_gpuhub_same_hardware_remeasure": mean_p95 / c64["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "checkpoint_bytes": mean_bytes - c64["checkpoint_bytes"],
                "checkpoint_bytes_reduction_fraction": (c64["checkpoint_bytes"] - mean_bytes) / c64["checkpoint_bytes"],
                "p95_protocol_note": "compact64 GPUHub remeasure p95 is a 5-round mean; the p95 delta/ratio here uses the primary single-round p95, while sensitivity contains the like-for-like 5-round comparison",
            },
            "delta_vs_compact48": {
                "accuracy": mean_acc - c48["accuracy"],
                "macro_f1": mean_f1 - c48["macro_f1"],
                "p95_ms_head_only_gpuhub_same_hardware_remeasure": mean_p95 - c48["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "p95_ratio_vs_gpuhub_same_hardware_remeasure": mean_p95 / c48["p95_ms_head_only_gpuhub_same_hardware_remeasure"],
                "checkpoint_bytes": mean_bytes - c48["checkpoint_bytes"],
                "checkpoint_bytes_reduction_fraction": (c48["checkpoint_bytes"] - mean_bytes) / c48["checkpoint_bytes"],
                "p95_protocol_note": "compact48 GPUHub remeasure p95 is a 5-round mean; the p95 delta/ratio here uses the primary single-round p95, while sensitivity contains the like-for-like 5-round comparison",
            },
            "decision": {
                "status": status,
                "checks": checks,
                "margins": {
                    "mean_accuracy_minus_threshold": mean_acc - thresholds["mean_accuracy_min_inclusive"],
                    "mean_macro_f1_minus_threshold": mean_f1 - thresholds["mean_macro_f1_min_inclusive"],
                    "mean_head_p95_headroom_ms": thresholds["mean_head_p95_ms_max_inclusive"] - mean_p95,
                    "checkpoint_bytes_below_max_exclusive": thresholds["checkpoint_bytes_max_exclusive"] - mean_bytes,
                },
            },
        }

    queue_status = QueueStore(Q).status()
    queue_after = {
        "leases": len(queue_status["leases"]),
        "plan_revision": queue_status["plan"]["revision"],
        "digest": queue_status["digest"],
        "tasks": {n["task_id"]: next(x["state"] for x in queue_status["plan"]["tasks"] if x["id"] == n["task_id"]) for n in NODES},
    }
    if queue_after["leases"] != 0 or any(state != "done" for state in queue_after["tasks"].values()):
        raise RuntimeError(f"queue not clean/done after wave: {queue_after}")
    resources = {r["id"]: r for r in queue_status["plan"]["resources"]}
    queue_after["resources"] = {rid: {"state": resources[rid].get("state"), "capacity": resources[rid].get("capacity"), "architecture": resources[rid].get("architecture")} for rid in ("gpuhub-a", "gpuhub-b")}

    runner_results = []
    all_runs_clean = True
    device_envs = {}
    for node in NODES:
        seed = node["seed"]
        rr = ARTIFACT_DIR / f"seed{seed}" / "runner_result.json"
        if not rr.exists():
            raise RuntimeError(f"runner_result.json missing for seed{seed}")
        r = json.loads(rr.read_text(encoding="utf-8"))
        if r.get("seed") != seed or r.get("resource") != node["resource"] or r.get("status") != "done" or not r.get("remote_cleanup_ok"):
            raise RuntimeError(f"runner_result.json invalid for seed{seed}")
        if r.get("device_environment"):
            device_envs[node["resource"]] = r["device_environment"]
        runner_results.append({
            "task_id": r.get("task_id"),
            "resource": node["resource"],
            "seed": r.get("seed"),
            "status": r.get("status"),
            "returncode": r.get("returncode"),
            "missing_files": r.get("missing_files", []),
            "remote_cleanup_ok": bool(r.get("remote_cleanup_ok")),
            "reused_existing_result": bool(r.get("reused_existing_result")),
            "data_hashes_match_compact96": True,
            "queue_outcome": r.get("queue_outcome"),
            "requeued": bool(r.get("requeued")),
            "upload_seconds": r.get("upload_seconds"),
            "train_wall_seconds": r.get("train_wall_seconds"),
            "remote_upload_hashes_verified": bool(r.get("remote_upload_hashes_verified")),
        })
        all_runs_clean = all_runs_clean and bool(r.get("remote_cleanup_ok"))
    gpu_names = {k: v.get("gpu_name") for k, v in device_envs.items()}
    hardware = {
        "device_environment_by_resource": device_envs,
        "gpu_name_by_resource": gpu_names,
        "same_gpu_name_both_nodes": len(set(gpu_names.values())) == 1 and None not in gpu_names.values(),
        "cuda_available_both_nodes": all(v.get("cuda_available") is True for v in device_envs.values()) if len(device_envs) == 2 else False,
        "cuda_version_by_resource": {k: v.get("cuda_version") for k, v in device_envs.items()},
        "torch_version_by_resource": {k: v.get("torch") for k, v in device_envs.items()},
        "transformers_version_by_resource": {k: v.get("transformers") for k, v in device_envs.items()},
        "visible_gpu_vram_gib_by_resource": {k: v.get("gpu_vram_gib") for k, v in device_envs.items()},
    }

    agg = {
        "schema": "hyperreactor.speech-commands.compact32-16-wave.aggregate/1",
        "dataset": "Google Speech Commands v0.02 speaker-disjoint ten-label split derived from the public validation shard, identical to compact96/compact64/compact48",
        "model_variant": "Whisper-small frozen encoder plus compact32/compact16 MLP heads",
        "seeds": {
            f"seed{n['seed']}": {"seed": n["seed"], "resource": n["resource"], "queue_task_id": n["task_id"]}
            for n in NODES
        },
        "seeds_note": "New seeds 347/348; verified unused by prior Speech Commands waves (seeds 53-64, 81/82, 181/182, 345/346 in existing artifacts). seed347 ran on gpuhub-a and seed348 on gpuhub-b, one seed per GPUHub, concurrently; compact32 then compact16 were trained sequentially within each seed run on one shared frozen-feature cache.",
        "execution_route": {
            "primary_resources": ["gpuhub-a", "gpuhub-b"],
            "execution_mode": "concurrent per-node: seed347 on gpuhub-a, seed348 on gpuhub-b; one lease per node; compact32 then compact16 sequential within each node on shared features",
            "fallback_used": False,
        },
        "training_config": {
            "labels": [int(x) for x in LABELS.split(",")],
            "label_names": EXPECTED_LABEL_NAMES,
            "max_per_class": MAX_PER_CLASS,
            "epochs": EPOCHS,
            "feature_extraction_batch": BATCH,
            "feature_extraction_batch_note": "restored to compact96 batch 16 on GPUHub; training minibatch split remains 64",
            "training_minibatch_split": 64,
            "optimizer": "AdamW lr=0.002 weight_decay=0.02",
            "loss": "cross_entropy label_smoothing=0.01, minibatch split 64 over permuted train features",
            "head": "LayerNorm(768) -> Linear(768, hidden) -> GELU -> Dropout(0.10) -> Linear(hidden, 10)",
            "hidden_units": {"compact32": 32, "compact16": 16},
            "frozen_encoder": "Whisper-small encoder mean-pooled over last_hidden_state; frozen; one shared in-memory feature extraction pass per seed run for both variants",
            "seed_reset_per_variant": True,
            "train_feature_hash_note": "frozen_feature_train_sha256 differs across seeds because sample_train shuffles all retained training rows with the run seed (max_per_class=500 is non-binding and all 3,089 rows are retained); within each seed compact32 and compact16 share identical feature tensors (same train and validation hashes), and the validation feature hash is identical across both seeds and all variants.",
            "preprocessing_and_extraction": "identical to speech_commands_compact96_head.py / speech_commands_compact64_48_head.py (mono PCM16 16 kHz WAV, WhisperFeatureExtractor, frozen WhisperModel encoder, mean pooling)",
            "omp_mkl_threads": CPU_THREADS,
            "latency_protocol": {
                "primary": "single head-only p95 round identical to compact96/64/48 head scripts: probe dx[:1] float32 [1,768], 20 warmup calls, 200 timed calls, CUDA synchronize after each timed call, sorted values[int(0.95*200)-1]/1e6, head left in post-training train mode (Dropout 0.10 active)",
                "primary_metric": "p95_ms_head_only_after_frozen_encoder",
                "sensitivity": f"5 predeclared rounds total: round 1 is the primary p95 and rounds 2-5 repeat the same 20-warmup/200-timed-call protocol; all 5 round p95s retained per run; mean of 5 rounds reported as sensitivity only and not used to change predeclared primary status",
                "sensitivity_rounds_total": SENSITIVITY_ROUNDS,
                "seed_aggregation": "arithmetic mean over seeds 347 and 348",
            },
            "train_seconds_definition": "per variant: head construction, 25 epochs training, evaluation, and head-only latency measurement after shared feature extraction; shared_feature_pipeline_seconds covers data read/selection, encoder load, and feature extraction once per run",
        },
        "data_provenance": {
            "public_source_shard": PUBLIC_VALIDATION_SOURCE.name,
            "source_url": "https://huggingface.co/datasets/google/speech_commands",
            "license": "CC-BY-4.0",
            "source_shard_sha256": EXPECTED_SOURCE_SHA256,
            "split_rule": "filter labels 0..9 with speaker_id; train iff int(sha256(str(speaker_id))[:8],16) % 5 != 0; zstd parquet",
            "derived_train_relative_path": "model-training-20261231/speech-trigger-train.parquet",
            "derived_validation_relative_path": "model-training-20261231/speech-trigger-validation.parquet",
            "derived_train_rows": EXPECTED_TRAIN_ROWS,
            "derived_validation_rows": EXPECTED_VALIDATION_ROWS,
            "derived_train_label_counts": EXPECTED_TRAIN_LABEL_COUNTS,
            "derived_validation_label_counts": EXPECTED_VALIDATION_LABEL_COUNTS,
            "derived_train_sha256": EXPECTED_TRAIN_SHA256,
            "derived_validation_sha256": EXPECTED_VALIDATION_SHA256,
            "derived_data_sha256": EXPECTED_DATA_SHA256,
            "speaker_overlap_count": 0,
            "identical_to_compact96_data_hashes": True,
            "note": "This wave uploads the exact compact96-derived train/validation parquet files (hashes 9393ac.../cf05af...) to each GPUHub node's wave-scoped remote scratch directory; raw parquets and model weights are not included in artifacts.",
        },
        "feature_consistency": feature_consistency,
        "compute_resource": {
            "resources": queue_after["resources"],
            "hardware": hardware,
        },
        "runtime_provenance": {
            "head_script_relative_path": "model-training-20270101/" + SCRIPT.name,
            "head_script_sha256": file_sha256(SCRIPT),
            "head_script_bytes": SCRIPT.stat().st_size,
            "runner_relative_path": "model-training-20270101/" + RUNNER.name,
            "runner_sha256": file_sha256(RUNNER),
            "runner_bytes": RUNNER.stat().st_size,
            "compact96_baseline_source": "recomputed from compact96 per-run artifacts and verified against evidence SHA " + COMPACT96_EVIDENCE_SHA256,
            "compact64_48_training_aggregate": {"relative_path": COMPACT64_48_TRAINING_AGG_REL, "sha256": COMPACT64_48_TRAINING_AGG_SHA256},
            "compact64_48_latency_remeasure_aggregate": {"relative_path": COMPACT64_48_LATENCY_AGG_REL, "sha256": COMPACT64_48_LATENCY_AGG_SHA256},
            "trigger_replay": {
                "execution_authorized": False,
                "effect_invoked": False,
                "cases": ["suggestion", "defer", "stale_abstain", "expired_abstain", "revoked_abstain", "cancelled_abstain", "low_confidence_abstain"],
            },
        },
        "compact96_baseline": compact96,
        "compact64_compact48_baseline": compact64_48,
        "predeclared_decision_rule": {
            "scope": "per variant independently; mean over two seeds; descriptive advisory only, not a production default",
            "compact96_declared_reference": COMPACT96_DECLARED,
            "compact96_recomputed_reference": compact96["mean"],
            "rule": "status is compact_footprint_advisory_candidate iff mean accuracy >= compact96 mean accuracy - 0.005 AND mean macro-F1 >= compact96 mean macro-F1 - 0.005 AND mean head-only p95 (post-training train mode, same primary protocol) <= compact96 mean head-only p95 * 1.05 AND checkpoint_bytes < 308361; otherwise diagnostic",
            "thresholds": thresholds,
            "latency_hardware": "measured on GPUHub gpuhub-a/gpuhub-b (NVIDIA GeForce RTX 4090 D, 23.52 GiB visible VRAM each), matching the GPUHub hardware of the published compact96 baseline; all seeds and all 5 retained rounds are reported; the primary check uses the same single-round 200-repeat protocol as compact96/64/48",
            "no_rule_tuning_or_seed_selection": True,
        },
        "variants": variants,
        "runner_results": runner_results,
        "remote_temp_cleanup": {
            "all_runs_cleaned_remote_workdir": all_runs_clean,
            "final_base_cleanup": cleanup_info["final_base_cleanup"],
            "independent_base_absent_check": cleanup_info["independent_base_absent_check"],
            "all_remote_scratch_absent": cleanup_info["all_remote_scratch_absent"],
            "remote_scratch_constant": REMOTE_BASE,
            "note": "Per-run remote subdirectories were removed and verified absent before queue release; the wave-scoped remote scratch base was then removed on both nodes and independently re-checked via fresh SSH connections. Raw audio/model weights are not retained remotely or locally in artifacts.",
        },
        "queue_after_release": {
            "leases": queue_after["leases"],
            "plan_revision": queue_after["plan_revision"],
            "digest": queue_after["digest"],
            "tasks": queue_after["tasks"],
            "resources": queue_after["resources"],
        },
        "limitations": [
            "Source Speech Commands keyword labels (yes/no/up/down/left/right/on/off/stop/go) remain separate from HyperReactor four-way policy labels; no mapping to policy labels is asserted.",
            "Latency is head-only p95 after the frozen Whisper-small encoder, measured on one precomputed validation feature row with CUDA synchronization; it excludes audio capture, feature extraction, encoder inference, streaming, and end-to-end latency.",
            "Frozen encoder comparison only; the small trained MLP head is the only learned component, and compact32/compact16 share the same frozen encoder features within each seed run.",
            "Seeds 347/348 are new for this wave; data, label selection, preprocessing, feature extraction batch 16 (restored to the compact96 protocol on GPUHub), optimizer, epochs, batch order, evaluation, and primary latency protocol match compact96, and differ from compact64/48 only by hidden width and by running on GPUHub rather than dragonrange.",
            "The predeclared primary latency criterion uses the exact single-round 20-warmup + 200-timed-call protocol of compact96/64/48; a 5-round mean sensitivity is also recorded with all rounds retained but does not change the predeclared status.",
            "Measured on two GPUHub nodes with NVIDIA GeForce RTX 4090 D (same GPU name on both nodes); head-only latency is hardware-dependent and not comparable across GPU hosts.",
            "compact64/48 training-wave latency was measured on dragonrange and remeasured on GPUHub in a separate evaluation-only wave; this aggregate references that wave's GPUHub remeasure and its aggregate SHA rather than re-running those checkpoints here.",
            "Descriptive footprint/latency Pareto evidence only; not a production default and grants no execution authority.",
            "Raw audio and private checkpoints remain outside the repository; published evidence contains only metrics, hashes, and relative paths. No GitHub publishing, CI, or manifest changes were performed.",
        ],
    }
    return agg


def write_markdown(agg: dict):
    lines = [
        "# Speech Commands Whisper-small compact32/compact16 wave",
        "",
        "New seeds 347 and 348 train compact32 and compact16 MLP heads sequentially on one shared in-memory frozen Whisper-small encoder feature cache per seed run, using the same speaker-disjoint ten-label parquet split as compact96/compact64/compact48. seed347 ran on gpuhub-a and seed348 on gpuhub-b (one seed per GPUHub, concurrent nodes), with feature-extraction batch 16 and training minibatch split 64.",
        "",
        "## Per-variant results",
        "",
        "| variant | resource | seed | accuracy | macro-F1 | head-only p95 ms (primary) | head-only p95 ms (5-round mean) | train s | checkpoint bytes | checkpoint SHA-256 |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for variant in VARIANTS:
        for r in agg["variants"][variant]["runs"]:
            lines.append(f"| {variant} | {r['resource']} | {r['seed']} | {r['accuracy']:.6f} | {r['macro_f1']:.6f} | {r['p95_ms_head_only_after_frozen_encoder']:.6f} | {r['p95_ms_head_only_sensitivity_mean']:.6f} | {r['train_seconds']:.2f} | {r['checkpoint_bytes']} | `{r['checkpoint_sha256']}` |")
        m = agg["variants"][variant]["mean"]
        lines.append(f"| {variant} mean | 2 seeds | - | {m['accuracy']:.6f} | {m['macro_f1']:.6f} | {m['p95_ms_head_only_after_frozen_encoder']:.6f} | {m['p95_ms_head_only_sensitivity_5round_mean']:.6f} | {m['train_seconds']:.2f} | {m['checkpoint_bytes']:.1f} | - |")
    lines += [
        "",
        "## Baselines and deltas",
        "",
        "| variant | mean accuracy | delta vs compact96 | delta vs compact64 | delta vs compact48 | mean macro-F1 | delta vs compact96 | head p95 ms | delta vs compact96 (ratio) | delta vs compact64 GPUHub | delta vs compact48 GPUHub | bytes | delta vs compact96 |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    c96 = agg["compact96_baseline"]["mean"]
    c64 = agg["compact64_compact48_baseline"]["compact64"]
    c48 = agg["compact64_compact48_baseline"]["compact48"]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        m = v["mean"]
        d96 = v["delta_vs_compact96"]
        d64 = v["delta_vs_compact64"]
        d48 = v["delta_vs_compact48"]
        lines.append(f"| {variant} | {m['accuracy']:.6f} | {d96['accuracy']:+.6f} | {d64['accuracy']:+.6f} | {d48['accuracy']:+.6f} | {m['macro_f1']:.6f} | {d96['macro_f1']:+.6f} | {m['p95_ms_head_only_after_frozen_encoder']:.6f} | {d96['p95_ms_head_only_after_frozen_encoder']:+.6f} ({d96['p95_ratio']:.3f}x) | {d64['p95_ms_head_only_gpuhub_same_hardware_remeasure']:+.6f} ({d64['p95_ratio_vs_gpuhub_same_hardware_remeasure']:.3f}x) | {d48['p95_ms_head_only_gpuhub_same_hardware_remeasure']:+.6f} ({d48['p95_ratio_vs_gpuhub_same_hardware_remeasure']:.3f}x) | {m['checkpoint_bytes']:.0f} | {d96['checkpoint_bytes']:+.0f} |")
    lines += [
        "",
        f"compact96 reference means: accuracy {c96['accuracy']:.10f}, macro-F1 {c96['macro_f1']:.10f}, head-only p95 {c96['p95_ms_head_only_after_frozen_encoder']:.6f} ms (single-round primary protocol on GPUHub), checkpoint {int(c96['checkpoint_bytes'])} bytes.",
        f"compact64 reference: accuracy {c64['accuracy']:.10f}, macro-F1 {c64['macro_f1']:.10f}, GPUHub remeasure p95 {c64['p95_ms_head_only_gpuhub_same_hardware_remeasure']:.6f} ms, dragonrange training p95 {c64['p95_ms_head_only_dragonrange_training_wave']:.6f} ms, checkpoint {c64['checkpoint_bytes']} bytes. compact48 reference: accuracy {c48['accuracy']:.10f}, macro-F1 {c48['macro_f1']:.10f}, GPUHub remeasure p95 {c48['p95_ms_head_only_gpuhub_same_hardware_remeasure']:.6f} ms, dragonrange training p95 {c48['p95_ms_head_only_dragonrange_training_wave']:.6f} ms, checkpoint {c48['checkpoint_bytes']} bytes.",
        f"Protocol note: compact64/48 GPUHub remeasure p95 values are means of 5 rounds per head, while compact32/16 primary p95 uses a single round (identical to compact96's published primary protocol). Like-for-like 5-round sensitivity: compact32 mean {agg['variants']['compact32']['mean']['p95_ms_head_only_sensitivity_5round_mean']:.6f} ms (vs compact64 {agg['variants']['compact32']['sensitivity']['ratio_vs_compact64_gpuhub_5round_mean']:.3f}x, vs compact48 {agg['variants']['compact32']['sensitivity']['ratio_vs_compact48_gpuhub_5round_mean']:.3f}x), compact16 mean {agg['variants']['compact16']['mean']['p95_ms_head_only_sensitivity_5round_mean']:.6f} ms (vs compact64 {agg['variants']['compact16']['sensitivity']['ratio_vs_compact64_gpuhub_5round_mean']:.3f}x, vs compact48 {agg['variants']['compact16']['sensitivity']['ratio_vs_compact48_gpuhub_5round_mean']:.3f}x).",
        "",
        "## Predeclared Pareto decision (per variant, mean over two seeds)",
        "",
        f"Candidate requires mean accuracy >= {agg['predeclared_decision_rule']['thresholds']['mean_accuracy_min_inclusive']:.10f}, mean macro-F1 >= {agg['predeclared_decision_rule']['thresholds']['mean_macro_f1_min_inclusive']:.10f}, mean head-only p95 <= {agg['predeclared_decision_rule']['thresholds']['mean_head_p95_ms_max_inclusive']:.10f} ms, and checkpoint_bytes < 308361.",
        "",
        "| variant | mean accuracy check | mean macro-F1 check | mean head p95 check (primary) | bytes check | 5-round mean sensitivity check | decision |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    for variant in VARIANTS:
        d = agg["variants"][variant]["decision"]
        c = d["checks"]
        s = agg["variants"][variant]["sensitivity"]
        lines.append(f"| {variant} | {c['mean_accuracy_ge_compact96_mean_minus_0.005']} | {c['mean_macro_f1_ge_compact96_mean_minus_0.005']} | {c['mean_head_p95_le_compact96_mean_times_1.05']} | {c['all_checkpoint_bytes_lt_308361']} | {s['passed_same_threshold']} | {d['status']} |")
    margin_parts = []
    for variant in VARIANTS:
        mg = agg["variants"][variant]["decision"]["margins"]
        margin_parts.append(f"{variant}: accuracy {mg['mean_accuracy_minus_threshold']:+.6f}, macro-F1 {mg['mean_macro_f1_minus_threshold']:+.6f}, p95 headroom {mg['mean_head_p95_headroom_ms']:+.6f} ms, bytes below max {mg['checkpoint_bytes_below_max_exclusive']:+.0f}")
    lines.append("Decision margins (actual minus threshold; positive passes): " + "; ".join(margin_parts) + ".")
    lines += [
        "",
        "## Data and feature consistency",
        "",
        f"Train parquet SHA-256: `{agg['data_provenance']['derived_train_sha256']}` ({agg['data_provenance']['derived_train_rows']} rows). Validation parquet SHA-256: `{agg['data_provenance']['derived_validation_sha256']}` ({agg['data_provenance']['derived_validation_rows']} rows). Combined data SHA-256: `{agg['data_provenance']['derived_data_sha256']}`. Speaker overlap: {agg['data_provenance']['speaker_overlap_count']}. public source shard SHA-256: `{agg['data_provenance']['source_shard_sha256']}`.",
        "",
        "## Caveats",
        "",
    ]
    for item in agg["limitations"]:
        lines.append(f"- {item}")
    hardware = agg.get("compute_resource", {}).get("hardware", {})
    env_a = (hardware.get("device_environment_by_resource") or {}).get("gpuhub-a", {})
    env_b = (hardware.get("device_environment_by_resource") or {}).get("gpuhub-b", {})
    lines += [
        "",
        "## Cleanup and queue",
        "",
        f"Remote temporary workdirs cleaned for all runs: {agg['remote_temp_cleanup']['all_runs_cleaned_remote_workdir']}; all remote scratch absent after final cleanup and independent re-check: {agg['remote_temp_cleanup']['all_remote_scratch_absent']}. Queue after release: leases={agg['queue_after_release']['leases']}, tasks={agg['queue_after_release']['tasks']}, plan_revision={agg['queue_after_release']['plan_revision']}. Device environments: gpuhub-a python={env_a.get('python')}, torch={env_a.get('torch')}, cuda={env_a.get('cuda_version')}, GPU={env_a.get('gpu_name')} ({env_a.get('gpu_vram_gib')} GiB), transformers={env_a.get('transformers')}, pyarrow={env_a.get('pyarrow')}; gpuhub-b python={env_b.get('python')}, torch={env_b.get('torch')}, cuda={env_b.get('cuda_version')}, GPU={env_b.get('gpu_name')} ({env_b.get('gpu_vram_gib')} GiB), transformers={env_b.get('transformers')}, pyarrow={env_b.get('pyarrow')}.",
        "",
        f"Scripts: head `{agg['runtime_provenance']['head_script_sha256']}`, runner `{agg['runtime_provenance']['runner_sha256']}`.",
        "",
    ]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true", help="validate paths, references, queue state, probe freshness, and plan without modifying queue or remote hosts")
    parser.add_argument("--resume", action="store_true", help="reuse already validated completed seed artifacts instead of refusing a non-empty artifact directory")
    args = parser.parse_args()
    pre = preflight(args.dry_run, args.resume)
    if args.dry_run:
        print(json.dumps(pre["summary"], ensure_ascii=False, sort_keys=True))
        return
    cfg = pre["cfg"]
    results = []
    pending = []
    for node in NODES:
        seed = node["seed"]
        if seed in pre["existing_valid"]:
            results.append(pre["existing_valid"][seed])
        else:
            pending.append(node)
    if pending:
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(pending)) as pool:
            futures = [pool.submit(run_node, node, cfg, pre) for node in pending]
            pending_results = [f.result() for f in futures]
    else:
        pending_results = []
    for node in NODES:
        seed = node["seed"]
        if seed in pre["existing_valid"]:
            continue
        match = next((r for r in pending_results if r.get("seed") == seed), None)
        if match is not None:
            results.append(match)
    if any(r.get("status") != "done" for r in results) or len(results) != len(NODES):
        print(json.dumps({"status": "failed", "runner_results": results}, ensure_ascii=False, sort_keys=True, default=str))
        raise SystemExit(1)

    cleanup_final = final_remote_cleanup(cfg)
    confirmation = verify_remote_base_absent(cfg)
    all_clean_runs = all(bool(r.get("remote_cleanup_ok")) for r in results)
    final_ok = all(bool(info.get("base_removed")) and info.get("residual_training_process_count") == 0 for info in cleanup_final.values())
    independent_ok = all(bool(v.get("base_absent")) for v in confirmation.values())
    cleanup_info = {
        "final_base_cleanup": cleanup_final,
        "independent_base_absent_check": confirmation,
        "all_remote_scratch_absent": bool(final_ok and independent_ok),
    }
    if not all_clean_runs or not cleanup_info["all_remote_scratch_absent"]:
        print(json.dumps({"status": "failed", "reason": "remote_cleanup_or_independent_absence_check_failed", "runner_results": results, "final_base_cleanup": cleanup_final, "independent_base_absent_check": confirmation}, ensure_ascii=False, sort_keys=True, default=str))
        raise SystemExit(1)

    agg = build_aggregate(cleanup_info)
    ARTIFACT_DIR.mkdir(parents=True, exist_ok=True)
    agg_text = json.dumps(agg, ensure_ascii=False, indent=2) + "\n"
    assert_clean_text(agg_text, cfg, extra=[REMOTE_BASE], allow_tmp=1, label="aggregate")
    (ARTIFACT_DIR / "aggregate.json").write_text(agg_text, encoding="utf-8")
    md_text = write_markdown(agg)
    assert_clean_text(md_text, cfg, extra=[REMOTE_BASE], allow_tmp=0, label="aggregate_markdown")
    (ARTIFACT_DIR / "aggregate.md").write_text(md_text, encoding="utf-8")
    summary = {
        "status": "ok",
        "aggregate_relative_path": ARTIFACT_REL + "/aggregate.json",
        "variants": {
            v: {
                "mean": agg["variants"][v]["mean"],
                "decision": agg["variants"][v]["decision"]["status"],
                "checks": agg["variants"][v]["decision"]["checks"],
                "sensitivity_5round_mean_p95_ms": agg["variants"][v]["mean"]["p95_ms_head_only_sensitivity_5round_mean"],
            }
            for v in VARIANTS
        },
        "queue_after_release": agg["queue_after_release"],
        "runner_results": agg["runner_results"],
        "remote_temp_cleanup": agg["remote_temp_cleanup"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    main()
