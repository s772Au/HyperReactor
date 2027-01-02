"""Run the Speech Commands compact16/32/48/64 seed-replication wave on GPUHub.

New wave-only runner for seeds 349/350. It reuses the two terminated speech-commands-small
GPUHub queue slots (gpuhub-a seed349, gpuhub-b seed350; one lease per node, one seed per
node, executed concurrently), uploads the compact96-derived train/validation parquets and
local frozen Whisper-small cache into a wave-scoped remote scratch directory, verifies
uploaded SHA-256 values and the Python/GPU environment, extracts one shared frozen-encoder
feature cache per seed run, trains compact16, compact32, compact48, and compact64
sequentially, downloads result.json/result.pt for every variant, removes remote scratch
files, releases both leases, independently confirms the remote scratch base is absent, and
writes aggregate evidence plus a Markdown summary inside this wave artifact directory. It
never edits existing scripts, artifacts, manifests, or GitHub state.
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
SCRIPT = ROOT / "speech_commands_compact_seedrep_head.py"
RUNNER = ROOT / "run_speech_commands_compact_seedrep_wave.py"
ARTIFACT_DIR = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT-SEEDREP-WAVE-20270103"
ARTIFACT_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT-SEEDREP-WAVE-20270103"
WAVE = "SPEECH-COMMANDS-COMPACT-SEEDREP-WAVE-20270103"

OWNER = "codex-speech-compact-seedrep-20270103"
GROUP = "model-training"
REMOTE_BASE = "/tmp/hr-speech-compact-seedrep-20270103"
LEASE_US = 3 * 60 * 60 * 1_000_000
PROBE_MAX_AGE_US = 15 * 60 * 1_000_000

NODES = [
    {"resource": "gpuhub-a", "task_id": "speech-commands-small-gpuhub-a-20270101", "seed": 349},
    {"resource": "gpuhub-b", "task_id": "speech-commands-small-gpuhub-b-20270101", "seed": 350},
]
VARIANTS = ("compact16", "compact32", "compact48", "compact64")
HIDDENS = "16,32,48,64"
EPOCHS = 25
BATCH = 16
MAX_PER_CLASS = 500
LABELS = "0,1,2,3,4,5,6,7,8,9"
SENSITIVITY_ROUNDS = 5
CPU_THREADS = 8
NEW_SEEDS = (349, 350)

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
COMPACT32_16_TRAINING_AGG = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT32-16-WAVE-20270102" / "aggregate.json"
COMPACT32_16_TRAINING_AGG_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT32-16-WAVE-20270102/aggregate.json"
COMPACT32_16_TRAINING_AGG_SHA256 = "3f1a795254d34e2cb182567070bccaef36479a458c436a18870a0669559592ea"
COMPACT64_48_TRAINING_AGG = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102" / "aggregate.json"
COMPACT64_48_TRAINING_AGG_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-WAVE-20270102/aggregate.json"
COMPACT64_48_TRAINING_AGG_SHA256 = "93f36e435fce30ea05c805a78e143bf84bcf1d08d3ad529aa2ae7f7b80ce5b62"
COMPACT64_48_LATENCY_AGG = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102" / "aggregate.json"
COMPACT64_48_LATENCY_AGG_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT64-48-LATENCY-EVAL-WAVE-20270102/aggregate.json"
COMPACT64_48_LATENCY_AGG_SHA256 = "feefd7a9a032e66f74c7a7f91c56220409b5f9e0d77cc41dc84653e2080e4473"
GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256 = "b7545adcefb46b1cad8164f2f60c1a336691cb92939f3d2a2bdea10f78bc1679"

EXISTING_SEEDS = {"compact16": [347, 348], "compact32": [347, 348], "compact48": [345, 346], "compact64": [345, 346]}
LEGACY_DECLARED = {
    "compact32": {"accuracy": 0.9649837134, "macro_f1": 0.9652178898, "p95_ms": 0.1178865, "checkpoint_bytes": 109001, "prior_final_status": "advisory-candidate"},
    "compact16": {"accuracy": 0.9495114007, "macro_f1": 0.9494825020, "p95_ms": 0.1256465, "checkpoint_bytes": 59145, "prior_final_status": "diagnostic"},
    "compact64": {"accuracy": 0.9763843648, "macro_f1": 0.9764846399, "p95_ms_gpuhub": 0.09043275, "p95_ms_dragonrange": 0.19085, "checkpoint_bytes": 208713, "prior_final_status": "advisory-candidate"},
    "compact48": {"accuracy": 0.9755700326, "macro_f1": 0.9758659456, "p95_ms_gpuhub": 0.0798112, "p95_ms_dragonrange": 0.19075, "checkpoint_bytes": 158857, "prior_final_status": "advisory-candidate"},
}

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
    if payload.get("latency_protocol", {}).get("measured_after_checkpoint_save") is not True or payload.get("latency_measurement_order") != "head_only_p95_measured_after_checkpoint_save_within_the_same_variant":
        raise RuntimeError("result latency measurement order mismatch")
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
    reference = payloads["compact16"]
    for variant in VARIANTS[1:]:
        other = payloads[variant]
        if other["data_sha256"] != reference["data_sha256"] or other["frozen_feature_train_sha256"] != reference["frozen_feature_train_sha256"] or other["frozen_feature_validation_sha256"] != reference["frozen_feature_validation_sha256"]:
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
def _close(a, b, tol: float = 1e-9) -> bool:
    return abs(float(a) - float(b)) <= tol


def load_legacy_references():
    for path, expected_sha, label in (
        (COMPACT32_16_TRAINING_AGG, COMPACT32_16_TRAINING_AGG_SHA256, "compact32/16 training aggregate"),
        (COMPACT64_48_TRAINING_AGG, COMPACT64_48_TRAINING_AGG_SHA256, "compact64/48 training aggregate"),
        (COMPACT64_48_LATENCY_AGG, COMPACT64_48_LATENCY_AGG_SHA256, "compact64/48 latency aggregate"),
    ):
        if not path.exists() or file_sha256(path) != expected_sha:
            raise RuntimeError(f"{label} missing or SHA mismatch")
    c3216 = json.loads(COMPACT32_16_TRAINING_AGG.read_text(encoding="utf-8"))
    c6448_train = json.loads(COMPACT64_48_TRAINING_AGG.read_text(encoding="utf-8"))
    lat = json.loads(COMPACT64_48_LATENCY_AGG.read_text(encoding="utf-8"))
    if GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256 not in COMPACT64_48_LATENCY_AGG.read_text(encoding="utf-8"):
        raise RuntimeError("legacy latency aggregate does not record the expected GPUHub validation feature hash")
    refs = {}
    for variant in ("compact32", "compact16"):
        tv = c3216["variants"][variant]
        raw_runs = tv["runs"]
        if len(raw_runs) != 2 or sorted(r["seed"] for r in raw_runs) != EXISTING_SEEDS[variant]:
            raise RuntimeError(f"legacy {variant} seed mismatch")
        existing_runs = []
        for r in sorted(raw_runs, key=lambda x: x["seed"]):
            ckpt = ROOT.parent / r["checkpoint_relative_path"]
            if not ckpt.exists():
                raise RuntimeError(f"legacy {variant} checkpoint missing for seed{r['seed']}")
            actual_bytes = ckpt.stat().st_size
            actual_sha = file_sha256(ckpt)
            if actual_sha != r["checkpoint_sha256"] or actual_bytes != int(round(r["checkpoint_bytes"])):
                raise RuntimeError(f"legacy {variant} checkpoint hash/bytes mismatch for seed{r['seed']}")
            existing_runs.append({
                "seed": r["seed"],
                "training_resource": r["resource"],
                "accuracy": r["accuracy"],
                "macro_f1": r["macro_f1"],
                "confusion": r["confusion"],
                "head_p95_ms_same_hardware": r["p95_ms_head_only_after_frozen_encoder"],
                "head_p95_ms_sensitivity_5round_mean": r.get("p95_ms_head_only_sensitivity_5round_mean"),
                "head_p95_ms_dragonrange_training_wave": None,
                "head_p95_ms_gpuhub_same_hardware_remeasure": r["p95_ms_head_only_after_frozen_encoder"],
                "checkpoint_bytes": actual_bytes,
                "checkpoint_sha256": actual_sha,
                "checkpoint_relative_path": r["checkpoint_relative_path"],
                "result_relative_path": r["result_relative_path"],
                "frozen_feature_train_sha256": r["frozen_feature_train_sha256"],
                "frozen_feature_validation_sha256": r["frozen_feature_validation_sha256"],
                "data_sha256": r["data_sha256"],
                "prior_training_wave_decision_status": tv["decision"]["status"],
                "source_aggregate_relative_path": COMPACT32_16_TRAINING_AGG_REL,
                "source_aggregate_sha256": COMPACT32_16_TRAINING_AGG_SHA256,
            })
        mean_acc = sum(r["accuracy"] for r in existing_runs) / len(existing_runs)
        mean_f1 = sum(r["macro_f1"] for r in existing_runs) / len(existing_runs)
        mean_p95 = sum(r["head_p95_ms_same_hardware"] for r in existing_runs) / len(existing_runs)
        mean_bytes = sum(r["checkpoint_bytes"] for r in existing_runs) / len(existing_runs)
        declared = LEGACY_DECLARED[variant]
        if not (_close(mean_acc, declared["accuracy"]) and _close(mean_f1, declared["macro_f1"]) and _close(mean_p95, declared["p95_ms"], 1e-12)):
            raise RuntimeError(f"legacy {variant} mean mismatch vs declared reference")
        if mean_bytes != declared["checkpoint_bytes"]:
            raise RuntimeError(f"legacy {variant} checkpoint bytes mismatch vs declared reference")
        checks = tv["decision"]["checks"]
        prior_final = "advisory-candidate" if all(checks.values()) else "diagnostic"
        if prior_final != declared["prior_final_status"]:
            raise RuntimeError(f"legacy {variant} prior final status mismatch")
        refs[variant] = {
            "hidden_units": int(variant.removeprefix("compact")),
            "seeds": EXISTING_SEEDS[variant],
            "existing_runs": existing_runs,
            "existing_2seed_mean": {
                "accuracy": mean_acc,
                "macro_f1": mean_f1,
                "head_p95_ms_same_hardware": mean_p95,
                "head_p95_ms_gpuhub_same_hardware_remeasure": mean_p95,
                "head_p95_ms_dragonrange_training_wave": None,
                "checkpoint_bytes": mean_bytes,
                "checkpoint_sha256": [r["checkpoint_sha256"] for r in existing_runs],
                "head_p95_definition": "arithmetic mean of the two prior seeds' primary single-round post-training train-mode p95 values on GPUHub (identical to the legacy compact32/16 training aggregate p95 criterion)",
                "accuracy_source": "legacy compact32/16 training-wave aggregate (GPUHub)",
                "latency_source": "legacy compact32/16 training-wave aggregate (GPUHub, same hardware)",
            },
            "prior_training_wave_decision_status": tv["decision"]["status"],
            "prior_final_status": prior_final,
            "prior_decision_source": "compact32/16 training aggregate disk copy; all four predeclared conditions evaluated on GPUHub",
            "prior_aggregate_relative_path": COMPACT32_16_TRAINING_AGG_REL,
            "prior_aggregate_sha256": COMPACT32_16_TRAINING_AGG_SHA256,
        }
    for variant in ("compact64", "compact48"):
        tv = c6448_train["variants"][variant]
        lv = lat["variants"][variant]
        raw_runs = tv["runs"]
        if len(raw_runs) != 2 or sorted(r["seed"] for r in raw_runs) != EXISTING_SEEDS[variant]:
            raise RuntimeError(f"legacy {variant} seed mismatch")
        gpu_mean_p95 = lv["mean"]["p95_ms_post_training_mode_gpuhub_remeasure"]
        dragon_mean_p95 = lv["mean"]["p95_ms_dragonrange_training_wave"]
        mean_acc = tv["mean"]["accuracy"]
        mean_f1 = tv["mean"]["macro_f1"]
        mean_bytes = int(round(tv["mean"]["checkpoint_bytes"]))
        declared = LEGACY_DECLARED[variant]
        if not (_close(mean_acc, declared["accuracy"]) and _close(mean_f1, declared["macro_f1"]) and _close(gpu_mean_p95, declared["p95_ms_gpuhub"], 1e-12) and _close(dragon_mean_p95, declared["p95_ms_dragonrange"], 1e-12)):
            raise RuntimeError(f"legacy {variant} mean mismatch vs declared reference")
        if mean_bytes != declared["checkpoint_bytes"]:
            raise RuntimeError(f"legacy {variant} checkpoint bytes mismatch vs declared reference")
        if not _close(mean_acc, lv["mean"]["accuracy"], 1e-12) or not _close(mean_f1, lv["mean"]["macro_f1"], 1e-12) or int(lv["mean"]["checkpoint_bytes"]) != mean_bytes:
            raise RuntimeError(f"legacy {variant} latency/training aggregate mismatch")
        if lv["decision"]["status"] != "compact_footprint_advisory_candidate" or lv["decision"].get("all_predeclared_conditions_passed") is not True:
            raise RuntimeError(f"legacy {variant} same-hardware latency decision is not the expected advisory candidate")
        existing_runs = []
        for r in sorted(raw_runs, key=lambda x: x["seed"]):
            seed = r["seed"]
            ckpt = ROOT.parent / r["checkpoint_relative_path"]
            if not ckpt.exists():
                raise RuntimeError(f"legacy {variant} checkpoint missing for seed{seed}")
            actual_bytes = ckpt.stat().st_size
            actual_sha = file_sha256(ckpt)
            if actual_sha != r["checkpoint_sha256"] or actual_bytes != int(round(r["checkpoint_bytes"])):
                raise RuntimeError(f"legacy {variant} checkpoint hash/bytes mismatch for seed{seed}")
            head_key = f"{variant}_seed{seed}"
            if head_key not in lat["heads"] or lat["heads"][head_key].get("seed") != seed:
                raise RuntimeError(f"legacy {variant} GPUHub latency head missing for seed{seed}")
            head = lat["heads"][head_key]
            gpu_seed_p95 = head["cross_node"]["p95_ms_mean"]
            node_results = {
                node: {"head_p95_ms_post_training_mode_5round_mean": head["node_results"][node]["p95_ms_post_training_mode"]}
                for node in ("gpuhub-a", "gpuhub-b")
            }
            existing_runs.append({
                "seed": seed,
                "training_resource": r["resource"],
                "accuracy": r["accuracy"],
                "macro_f1": r["macro_f1"],
                "confusion": r["confusion"],
                "head_p95_ms_same_hardware": gpu_seed_p95,
                "head_p95_ms_gpuhub_same_hardware_remeasure": gpu_seed_p95,
                "head_p95_ms_gpuhub_same_hardware_by_node": node_results,
                "head_p95_ms_dragonrange_training_wave": r["p95_ms_head_only_after_frozen_encoder"],
                "checkpoint_bytes": actual_bytes,
                "checkpoint_sha256": actual_sha,
                "checkpoint_relative_path": r["checkpoint_relative_path"],
                "result_relative_path": r["result_relative_path"],
                "frozen_feature_train_sha256": r["frozen_feature_train_sha256"],
                "frozen_feature_validation_sha256": r["frozen_feature_validation_sha256"],
                "data_sha256": r["data_sha256"],
                "prior_training_wave_decision_status": tv["decision"]["status"],
                "source_aggregate_relative_path": COMPACT64_48_TRAINING_AGG_REL,
                "source_aggregate_sha256": COMPACT64_48_TRAINING_AGG_SHA256,
                "source_latency_aggregate_relative_path": COMPACT64_48_LATENCY_AGG_REL,
                "source_latency_aggregate_sha256": COMPACT64_48_LATENCY_AGG_SHA256,
            })
        mean_gpu_from_runs = sum(r["head_p95_ms_gpuhub_same_hardware_remeasure"] for r in existing_runs) / len(existing_runs)
        if not _close(mean_gpu_from_runs, gpu_mean_p95, 1e-12):
            raise RuntimeError(f"legacy {variant} per-seed GPUHub p95 mean mismatch")
        mean_dragon_from_runs = sum(r["head_p95_ms_dragonrange_training_wave"] for r in existing_runs) / len(existing_runs)
        if not _close(mean_dragon_from_runs, dragon_mean_p95, 1e-12):
            raise RuntimeError(f"legacy {variant} per-seed dragonrange p95 mean mismatch")
        prior_final = "advisory-candidate" if lv["decision"]["status"] == "compact_footprint_advisory_candidate" else "diagnostic"
        if prior_final != declared["prior_final_status"]:
            raise RuntimeError(f"legacy {variant} prior final status mismatch")
        refs[variant] = {
            "hidden_units": int(variant.removeprefix("compact")),
            "seeds": EXISTING_SEEDS[variant],
            "existing_runs": existing_runs,
            "existing_2seed_mean": {
                "accuracy": mean_acc,
                "macro_f1": mean_f1,
                "head_p95_ms_same_hardware": gpu_mean_p95,
                "head_p95_ms_gpuhub_same_hardware_remeasure": gpu_mean_p95,
                "head_p95_ms_dragonrange_training_wave": dragon_mean_p95,
                "checkpoint_bytes": mean_bytes,
                "checkpoint_sha256": [r["checkpoint_sha256"] for r in existing_runs],
                "head_p95_definition": "arithmetic mean of the two prior seeds' GPUHub same-hardware remeasure p95 values; each per-seed value is the mean of 5 post-training train-mode rounds over both GPUHub nodes",
                "accuracy_source": "compact64/48 training-wave aggregate (dragonrange training runs)",
                "latency_source": "compact64/48 GPUHub same-hardware latency remeasure aggregate (primary 5-round post-training train-mode mean per head)",
            },
            "prior_training_wave_decision_status": tv["decision"]["status"],
            "prior_same_hardware_remeasure_decision_status": lv["decision"]["status"],
            "prior_same_hardware_remeasure_all_predeclared_conditions_passed": bool(lv["decision"]["all_predeclared_conditions_passed"]),
            "prior_final_status": prior_final,
            "prior_decision_source": "two-stage predeclared rule: training wave on dragonrange was diagnostic on latency; separate GPUHub same-hardware remeasure passed all four declared conditions -> final advisory-candidate",
            "prior_training_aggregate_relative_path": COMPACT64_48_TRAINING_AGG_REL,
            "prior_training_aggregate_sha256": COMPACT64_48_TRAINING_AGG_SHA256,
            "prior_latency_aggregate_relative_path": COMPACT64_48_LATENCY_AGG_REL,
            "prior_latency_aggregate_sha256": COMPACT64_48_LATENCY_AGG_SHA256,
            "advisory_evidence_reference": {"commit": "0d5d622", "pull_request": 1244, "note": "external publication reference recorded by the lead; not modified by this wave"},
        }
    return refs


def collect_speech_artifact_seeds() -> set:
    used = set()
    artifacts_root = ROOT / "artifacts"
    if not artifacts_root.exists():
        return used
    for path in artifacts_root.rglob("*.json"):
        rel = str(path.relative_to(ROOT)).lower()
        if "speech" not in rel:
            continue
        try:
            payload = json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            continue
        stack = [payload]
        while stack:
            item = stack.pop()
            if isinstance(item, dict):
                seed = item.get("seed")
                if isinstance(seed, int) and 0 <= seed <= 9999:
                    used.add(seed)
                for key in ("seed349", "seed350"):
                    if key in item:
                        used.add(int(key.removeprefix("seed")))
                stack.extend(item.values())
            elif isinstance(item, list):
                stack.extend(item)
    return used


def assert_new_seeds_unused() -> list:
    used = sorted(collect_speech_artifact_seeds())
    collisions = sorted(set(NEW_SEEDS) & set(used))
    if collisions:
        raise SystemExit(f"predeclared new seeds already present in speech artifacts: {collisions}")
    return used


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

    prior_speech_seeds = assert_new_seeds_unused()
    compact96 = load_compact96_reference()
    legacy = load_legacy_references()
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
        "wave": WAVE,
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
        "latency_primary_protocol": "single 20-warmup + 200-timed-call post-training train-mode round, probe dx[:1], CUDA sync after every call, measured after each variant checkpoint is saved (identical to compact96/32/16 primary protocol)",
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
        "legacy_seed_references": {v: {"seeds": legacy[v]["seeds"], "mean": legacy[v]["existing_2seed_mean"], "prior_final_status": legacy[v]["prior_final_status"]} for v in VARIANTS},
        "prior_speech_artifact_seeds": prior_speech_seeds,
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
        "legacy": legacy,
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
            store.requeue(task_id, actor=OWNER, detail="reused terminal GPUHub slot for speech-commands compact16/32/48/64 seed-replication wave 20270103")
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
            "scripts/speech_commands_head.py": file_sha256(SCRIPT),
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
        print(f"[{resource}] remote script/data/model hashes verified", flush=True)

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
                    "pgrep -f '[s]peech_commands_head.py.*--hiddens 16,32,48,64' | wc -l"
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
def metric_stats(values):
    values = list(values)
    return {"min": min(values), "max": max(values), "range": max(values) - min(values), "mean": sum(values) / len(values), "count": len(values)}


def four_condition_evaluation(mean_acc, mean_f1, mean_p95, bytes_list, thresholds, scope: str) -> dict:
    checks = {
        "mean_accuracy_ge_compact96_mean_minus_0.005": bool(mean_acc >= thresholds["mean_accuracy_min_inclusive"]),
        "mean_macro_f1_ge_compact96_mean_minus_0.005": bool(mean_f1 >= thresholds["mean_macro_f1_min_inclusive"]),
        "mean_head_p95_le_compact96_mean_times_1.05": bool(mean_p95 <= thresholds["mean_head_p95_ms_max_inclusive"]),
        "all_checkpoint_bytes_lt_308361": bool(all(int(b) < thresholds["checkpoint_bytes_max_exclusive"] for b in bytes_list)),
    }
    mean_bytes = sum(bytes_list) / len(bytes_list)
    margins = {
        "mean_accuracy_minus_threshold": mean_acc - thresholds["mean_accuracy_min_inclusive"],
        "mean_macro_f1_minus_threshold": mean_f1 - thresholds["mean_macro_f1_min_inclusive"],
        "mean_head_p95_headroom_ms": thresholds["mean_head_p95_ms_max_inclusive"] - mean_p95,
        "checkpoint_bytes_below_max_exclusive": thresholds["checkpoint_bytes_max_exclusive"] - mean_bytes,
    }
    passed = all(checks.values())
    return {
        "scope": scope,
        "checks": checks,
        "margins": margins,
        "all_four_conditions_passed": bool(passed),
        "status": "compact_footprint_advisory_candidate" if passed else "diagnostic",
    }


def delta_vs_compact96_record(acc, f1, p95, mean_bytes, src) -> dict:
    return {
        "accuracy": acc - src["accuracy"],
        "macro_f1": f1 - src["macro_f1"],
        "head_p95_ms": p95 - src["p95_ms_head_only_after_frozen_encoder"],
        "p95_ratio": p95 / src["p95_ms_head_only_after_frozen_encoder"],
        "checkpoint_bytes": mean_bytes - src["checkpoint_bytes"],
        "checkpoint_bytes_reduction_fraction": (src["checkpoint_bytes"] - mean_bytes) / src["checkpoint_bytes"],
    }


def build_aggregate(cleanup_info: dict, pre: dict):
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
                "latency_measurement_order": d["latency_measurement_order"],
                "warning": d["warning"],
                "source_shard_train": d.get("source_shard_train"),
                "source_shard_validation": d.get("source_shard_validation"),
            })

    for node in NODES:
        seed = node["seed"]
        reference = next(r for r in runs_by_variant["compact16"] if r["seed"] == seed)
        for variant in VARIANTS:
            other = next(r for r in runs_by_variant[variant] if r["seed"] == seed)
            if other["data_sha256"] != reference["data_sha256"] or other["frozen_feature_train_sha256"] != reference["frozen_feature_train_sha256"] or other["frozen_feature_validation_sha256"] != reference["frozen_feature_validation_sha256"]:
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
            "validation_feature_identical_across_new_seeds": True,
            "matches_gpuhub_latency_remeasure_reference": runs[0]["frozen_feature_validation_sha256"] == GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256,
            "train_feature_sha256_by_seed": {str(r["seed"]): r["frozen_feature_train_sha256"] for r in runs},
            "train_feature_identical_within_seed_across_variants": True,
            "train_feature_differs_across_seeds_note": "sample_train shuffles all retained training rows with the run seed, so the ordered train feature tensor hash changes across seeds; validation rows are not shuffled, so the validation feature hash is identical across seeds and variants.",
        }
    validation_hashes = {fc["validation_feature_sha256"] for fc in feature_consistency.values()}
    if len(validation_hashes) != 1:
        raise RuntimeError("validation feature hash differs across variants")
    new_validation_feature_sha = next(iter(validation_hashes))

    compact96 = load_compact96_reference()
    legacy = load_legacy_references()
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

    legacy_c32_val = legacy["compact32"]["existing_runs"][0]["frozen_feature_validation_sha256"]
    legacy_c64_val = legacy["compact64"]["existing_runs"][0]["frozen_feature_validation_sha256"]
    legacy_feature_reference = {
        "compact32_16_legacy_gpuhub": {
            "seeds": [347, 348],
            "validation_feature_sha256": legacy_c32_val,
            "matches_new_gpuhub_reference": legacy_c32_val == new_validation_feature_sha,
            "train_feature_sha256_by_seed": {str(r["seed"]): r["frozen_feature_train_sha256"] for r in legacy["compact32"]["existing_runs"]},
            "source_aggregate_relative_path": COMPACT32_16_TRAINING_AGG_REL,
            "source_aggregate_sha256": COMPACT32_16_TRAINING_AGG_SHA256,
        },
        "compact64_48_legacy_dragonrange": {
            "seeds": [345, 346],
            "validation_feature_sha256": legacy_c64_val,
            "matches_new_gpuhub_reference": legacy_c64_val == new_validation_feature_sha,
            "train_feature_sha256_by_seed": {str(r["seed"]): r["frozen_feature_train_sha256"] for r in legacy["compact64"]["existing_runs"]},
            "source_aggregate_relative_path": COMPACT64_48_TRAINING_AGG_REL,
            "source_aggregate_sha256": COMPACT64_48_TRAINING_AGG_SHA256,
        },
        "gpuhub_latency_remeasure_reference": {
            "validation_feature_sha256": GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256,
            "same_as_new_validation_feature_sha256": GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256 == new_validation_feature_sha,
            "source_latency_aggregate_relative_path": COMPACT64_48_LATENCY_AGG_REL,
            "source_latency_aggregate_sha256": COMPACT64_48_LATENCY_AGG_SHA256,
        },
        "note": "All four variants within each new seed run share one frozen-feature extraction pass and therefore identical train/validation feature hashes. The validation feature hash is identical across new seeds 349/350 and variants and is expected to match the GPUHub batch-16/OMP8 reference. Train feature hashes differ across seeds because sample_train shuffles retained training rows with the run seed; this is expected and not a leakage or data mismatch. Legacy compact32/16 ran on GPUHub with batch 16/OMP8 and share the GPUHub validation feature hash. Legacy compact64/48 ran on dragonrange with feature-extraction batch 8/OMP4, so their recorded legacy validation feature hash differs from the GPUHub batch-16 reference; the new compact64/48 seeds are trained on GPUHub batch-16 features and are combined with legacy metrics under the predeclared layer-B rule, with this feature-extraction difference declared as a limitation.",
    }
    if legacy["compact64"]["existing_runs"][0]["frozen_feature_validation_sha256"] != legacy["compact64"]["existing_runs"][1]["frozen_feature_validation_sha256"]:
        raise RuntimeError("legacy compact64 validation feature hash mismatch across seeds")
    if legacy["compact48"]["existing_runs"][0]["frozen_feature_validation_sha256"] != legacy_c64_val:
        raise RuntimeError("legacy compact48 validation feature hash differs from compact64")

    variants = {}
    replication_summary = {}
    for variant in VARIANTS:
        runs_new = sorted(runs_by_variant[variant], key=lambda x: x["seed"])
        ref = legacy[variant]
        runs_existing = ref["existing_runs"]
        existing_mean = ref["existing_2seed_mean"]
        new_mean_acc = sum(r["accuracy"] for r in runs_new) / len(runs_new)
        new_mean_f1 = sum(r["macro_f1"] for r in runs_new) / len(runs_new)
        new_mean_p95 = sum(r["p95_ms_head_only_after_frozen_encoder"] for r in runs_new) / len(runs_new)
        new_mean_p95_sens = sum(r["p95_ms_head_only_sensitivity_mean"] for r in runs_new) / len(runs_new)
        new_mean_bytes = sum(r["checkpoint_bytes"] for r in runs_new) / len(runs_new)
        combined_acc = (existing_mean["accuracy"] + new_mean_acc) / 2
        combined_f1 = (existing_mean["macro_f1"] + new_mean_f1) / 2
        combined_p95 = (existing_mean["head_p95_ms_same_hardware"] + new_mean_p95) / 2
        combined_bytes = (existing_mean["checkpoint_bytes"] + new_mean_bytes) / 2
        new_bytes_list = [r["checkpoint_bytes"] for r in runs_new]
        combined_bytes_list = [r["checkpoint_bytes"] for r in runs_existing + runs_new]
        new_eval = four_condition_evaluation(new_mean_acc, new_mean_f1, new_mean_p95, new_bytes_list, thresholds, "new seeds 349/350 two-seed mean")
        combined_eval = four_condition_evaluation(combined_acc, combined_f1, combined_p95, combined_bytes_list, thresholds, "combined four-seed mean (legacy two seeds + new seeds 349/350)")
        replication_passed = bool(new_eval["all_four_conditions_passed"] and combined_eval["all_four_conditions_passed"])
        replication_status = "seed_replication_passed" if replication_passed else "seed_replication_failed"
        prior_final = ref["prior_final_status"]
        if prior_final == "advisory-candidate":
            if replication_passed:
                suggested = "Passed: recommend new checkpoints may be marked advisory-candidate while retaining the existing advisory-candidate status; this wave performs no direct GitHub or manifest change."
            else:
                suggested = "Failed: recommend the lead consider downgrading both existing and new checkpoints for this variant to diagnostic; this wave performs no direct GitHub or manifest change."
        else:
            if replication_passed:
                suggested = "Both new 2-seed and combined 4-seed means pass all four conditions: may recommend the lead reconsider upgrading compact16, but this wave does not self-upgrade; prior diagnostic status remains pending lead review."
            else:
                suggested = "Failed: compact16 remains diagnostic; original diagnostic status retained and no self-upgrade is performed."
        new_2seed_mean = {
            "seeds": [r["seed"] for r in runs_new],
            "accuracy": new_mean_acc,
            "macro_f1": new_mean_f1,
            "p95_ms_head_only_after_frozen_encoder": new_mean_p95,
            "p95_ms_head_only_sensitivity_5round_mean": new_mean_p95_sens,
            "checkpoint_bytes": new_mean_bytes,
            "checkpoint_sha256": [r["checkpoint_sha256"] for r in runs_new],
            "train_seconds": sum(r["train_seconds"] for r in runs_new) / len(runs_new),
            "shared_feature_pipeline_seconds": sum(r["shared_feature_pipeline_seconds"] for r in runs_new) / len(runs_new),
            "head_p95_definition": "arithmetic mean over seeds 349/350 of the primary single-round post-training train-mode head-only p95 measured after each variant checkpoint save on GPUHub",
        }
        combined_4seed_mean = {
            "seeds": sorted([r["seed"] for r in runs_existing] + [r["seed"] for r in runs_new]),
            "accuracy": combined_acc,
            "macro_f1": combined_f1,
            "p95_ms_head_only_after_frozen_encoder": combined_p95,
            "checkpoint_bytes": combined_bytes,
            "checkpoint_sha256": [r["checkpoint_sha256"] for r in runs_existing] + [r["checkpoint_sha256"] for r in runs_new],
            "accuracy_definition": "arithmetic mean over the two legacy seeds and two new seeds, equivalently 0.5 * existing_2seed_mean + 0.5 * new_2seed_mean",
            "head_p95_definition": "predeclared equal-weight average: 0.5 * existing 2-seed same-hardware mean p95 + 0.5 * new 2-seed primary mean p95 (no rounding)",
        }
        ranges = {
            "new_2seed": {
                "accuracy": metric_stats([r["accuracy"] for r in runs_new]),
                "macro_f1": metric_stats([r["macro_f1"] for r in runs_new]),
                "head_p95_ms_primary": metric_stats([r["p95_ms_head_only_after_frozen_encoder"] for r in runs_new]),
                "head_p95_ms_sensitivity_5round_mean": metric_stats([r["p95_ms_head_only_sensitivity_mean"] for r in runs_new]),
                "checkpoint_bytes": metric_stats([r["checkpoint_bytes"] for r in runs_new]),
            },
            "existing_2seed": {
                "accuracy": metric_stats([r["accuracy"] for r in runs_existing]),
                "macro_f1": metric_stats([r["macro_f1"] for r in runs_existing]),
                "head_p95_ms_same_hardware": metric_stats([r["head_p95_ms_same_hardware"] for r in runs_existing]),
                "checkpoint_bytes": metric_stats([r["checkpoint_bytes"] for r in runs_existing]),
            },
            "combined_4seed": {
                "accuracy": metric_stats([r["accuracy"] for r in runs_existing + runs_new]),
                "macro_f1": metric_stats([r["macro_f1"] for r in runs_existing + runs_new]),
                "head_p95_ms": metric_stats([r["head_p95_ms_same_hardware"] for r in runs_existing] + [r["p95_ms_head_only_after_frozen_encoder"] for r in runs_new]),
                "checkpoint_bytes": metric_stats([r["checkpoint_bytes"] for r in runs_existing + runs_new]),
            },
        }
        if variant in ("compact64", "compact48"):
            ranges["existing_2seed"]["head_p95_ms_dragonrange_training_wave"] = metric_stats([r["head_p95_ms_dragonrange_training_wave"] for r in runs_existing])
        c64_gpu = legacy["compact64"]["existing_2seed_mean"]["head_p95_ms_same_hardware"]
        c48_gpu = legacy["compact48"]["existing_2seed_mean"]["head_p95_ms_same_hardware"]
        sensitivity = {
            "protocol": "arithmetic mean over new seeds 349/350 of each seed's arithmetic mean across 5 predeclared post-training train-mode head-only p95 rounds (round 1 equals the primary p95); descriptive only and not used to change the predeclared primary-layer status",
            "new_2seed_mean_5round_p95_ms": new_mean_p95_sens,
            "per_seed_5round_mean_p95_ms": {str(r["seed"]): r["p95_ms_head_only_sensitivity_mean"] for r in runs_new},
            "per_seed_rounds_ms": {str(r["seed"]): r["p95_ms_head_only_sensitivity_rounds"] for r in runs_new},
            "threshold_max_ms_same_as_primary": thresholds["mean_head_p95_ms_max_inclusive"],
            "passed_same_primary_threshold": bool(new_mean_p95_sens <= thresholds["mean_head_p95_ms_max_inclusive"]),
            "delta_vs_compact64_gpuhub_5round_mean_ms": new_mean_p95_sens - c64_gpu,
            "ratio_vs_compact64_gpuhub_5round_mean": new_mean_p95_sens / c64_gpu,
            "delta_vs_compact48_gpuhub_5round_mean_ms": new_mean_p95_sens - c48_gpu,
            "ratio_vs_compact48_gpuhub_5round_mean": new_mean_p95_sens / c48_gpu,
            "like_for_like_note": "New 5-round sensitivity means are like-for-like with the legacy compact64/48 GPUHub remeasure p95 values (both are means of 5 post-training train-mode rounds). Legacy compact32/16 p95 values are primary single rounds and are not like-for-like with 5-round means; their own 5-round means are recorded in the legacy aggregate.",
        }
        variant_record = {
            "hidden_units": int(variant.removeprefix("compact")),
            "existing_seeds": ref["seeds"],
            "new_seeds": [r["seed"] for r in runs_new],
            "existing_runs": runs_existing,
            "new_runs": runs_new,
            "per_seed_new": {f"seed{r['seed']}": {"resource": r["resource"], "accuracy": r["accuracy"], "macro_f1": r["macro_f1"], "head_p95_ms_primary": r["p95_ms_head_only_after_frozen_encoder"], "head_p95_ms_sensitivity_5round_mean": r["p95_ms_head_only_sensitivity_mean"], "checkpoint_bytes": r["checkpoint_bytes"], "checkpoint_sha256": r["checkpoint_sha256"]} for r in runs_new},
            "per_seed_existing": {f"seed{r['seed']}": {"accuracy": r["accuracy"], "macro_f1": r["macro_f1"], "head_p95_ms_same_hardware": r["head_p95_ms_same_hardware"], "checkpoint_bytes": r["checkpoint_bytes"], "checkpoint_sha256": r["checkpoint_sha256"]} for r in runs_existing},
            "ranges": ranges,
            "mean_new_2seed": new_2seed_mean,
            "existing_2seed_mean": existing_mean,
            "combined_4seed_mean": combined_4seed_mean,
            "new_2seed_decision": new_eval,
            "combined_4seed_decision": combined_eval,
            "seed_replication": {
                "status": replication_status,
                "criterion": "seed_replication_passed iff the new seeds 349/350 two-seed mean passes all four base thresholds AND the combined four-seed mean passes all four base thresholds; otherwise seed_replication_failed",
                "new_2seed_four_conditions_passed": new_eval["all_four_conditions_passed"],
                "combined_4seed_four_conditions_passed": combined_eval["all_four_conditions_passed"],
            },
            "prior_status": {
                "final_status": prior_final,
                "prior_training_wave_decision_status": ref["prior_training_wave_decision_status"],
                "prior_decision_source": ref["prior_decision_source"],
                "prior_aggregate_relative_path": ref.get("prior_aggregate_relative_path") or ref.get("prior_training_aggregate_relative_path"),
                "prior_aggregate_sha256": ref.get("prior_aggregate_sha256") or ref.get("prior_training_aggregate_sha256"),
            },
            "recommendation": {
                "predeclared_replication_status": replication_status,
                "prior_final_status": prior_final,
                "suggested_lead_action": suggested,
                "self_applied_status_change": False,
                "note": "Advisory recommendation only; this wave does not edit GitHub, manifests, existing artifacts, or existing checkpoints.",
            },
            "sensitivity": sensitivity,
            "delta_vs_compact96": {
                "new_2seed": delta_vs_compact96_record(new_mean_acc, new_mean_f1, new_mean_p95, new_mean_bytes, compact96["mean"]),
                "existing_2seed": delta_vs_compact96_record(existing_mean["accuracy"], existing_mean["macro_f1"], existing_mean["head_p95_ms_same_hardware"], existing_mean["checkpoint_bytes"], compact96["mean"]),
                "combined_4seed": delta_vs_compact96_record(combined_acc, combined_f1, combined_p95, combined_bytes, compact96["mean"]),
            },
            "delta_new_vs_existing_2seed": {
                "accuracy": new_mean_acc - existing_mean["accuracy"],
                "macro_f1": new_mean_f1 - existing_mean["macro_f1"],
                "head_p95_ms": new_mean_p95 - existing_mean["head_p95_ms_same_hardware"],
                "head_p95_ratio": new_mean_p95 / existing_mean["head_p95_ms_same_hardware"],
                "checkpoint_bytes": new_mean_bytes - existing_mean["checkpoint_bytes"],
            },
            "legacy_p95_caveat": (
                "Legacy seeds 345/346 were trained on dragonrange and their training-wave p95 (compact64 0.19085 ms, compact48 0.19075 ms) failed the predeclared latency condition; the final advisory-candidate status rests on the separate GPUHub same-hardware remeasure aggregate (SHA feefd7a9...) recorded as the existing 2-seed p95 here. The dragonrange values are retained in existing_runs and ranges for transparency and are not used in either decision layer. The new 2-seed p95 is measured on GPUHub and the combined 4-seed p95 equally averages the two predeclared 2-seed means."
                if variant in ("compact64", "compact48") else "Legacy seeds 347/348 were trained on GPUHub; their p95 values here are the primary single-round training-aggregate criterion values (compact32 0.1178865 ms, compact16 0.1256465 ms). No cross-hardware latency values are used in either decision layer; the new 2-seed p95 is measured on GPUHub and the combined 4-seed p95 equally averages the two predeclared 2-seed means."
            ),
        }
        variants[variant] = variant_record
        replication_summary[variant] = {
            "new_2seed_four_conditions_passed": new_eval["all_four_conditions_passed"],
            "combined_4seed_four_conditions_passed": combined_eval["all_four_conditions_passed"],
            "seed_replication_status": replication_status,
            "prior_final_status": prior_final,
            "new_2seed_mean": {"accuracy": new_mean_acc, "macro_f1": new_mean_f1, "p95_ms": new_mean_p95, "checkpoint_bytes": new_mean_bytes},
            "combined_4seed_mean": {"accuracy": combined_acc, "macro_f1": combined_f1, "p95_ms": combined_p95, "checkpoint_bytes": combined_bytes},
            "suggested_lead_action": suggested,
        }
    queue_before = queue_snapshot(pre["queue_status"])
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
            "variants": list(VARIANTS),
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
            "uploaded_model_file_count": r.get("uploaded_model_file_count"),
            "uploaded_model_bytes": r.get("uploaded_model_bytes"),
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
    new_seed_resources = {f"seed{n['seed']}": {"seed": n["seed"], "resource": n["resource"], "queue_task_id": n["task_id"]} for n in NODES}
    legacy_seed_baselines = {}
    for variant in VARIANTS:
        ref = legacy[variant]
        entry = {
            "existing_seeds": ref["seeds"],
            "existing_2seed_mean": ref["existing_2seed_mean"],
            "prior_training_wave_decision_status": ref["prior_training_wave_decision_status"],
            "prior_final_status": ref["prior_final_status"],
            "prior_decision_source": ref["prior_decision_source"],
            "prior_aggregate_relative_path": ref.get("prior_aggregate_relative_path") or ref.get("prior_training_aggregate_relative_path"),
            "prior_aggregate_sha256": ref.get("prior_aggregate_sha256") or ref.get("prior_training_aggregate_sha256"),
        }
        if "prior_same_hardware_remeasure_decision_status" in ref:
            entry["prior_same_hardware_remeasure_decision_status"] = ref["prior_same_hardware_remeasure_decision_status"]
            entry["prior_same_hardware_remeasure_all_predeclared_conditions_passed"] = ref["prior_same_hardware_remeasure_all_predeclared_conditions_passed"]
            entry["prior_latency_aggregate_relative_path"] = ref["prior_latency_aggregate_relative_path"]
            entry["prior_latency_aggregate_sha256"] = ref["prior_latency_aggregate_sha256"]
            entry["advisory_evidence_reference"] = ref["advisory_evidence_reference"]
        legacy_seed_baselines[variant] = entry
    passed_variants = [v for v in VARIANTS if variants[v]["seed_replication"]["status"] == "seed_replication_passed"]
    failed_variants = [v for v in VARIANTS if variants[v]["seed_replication"]["status"] == "seed_replication_failed"]
    advisory_failed = [v for v in ("compact32", "compact48", "compact64") if v in failed_variants]
    advisory_passed = [v for v in ("compact32", "compact48", "compact64") if v in passed_variants]
    compact16_passed_both = variants["compact16"]["seed_replication"]["status"] == "seed_replication_passed"
    seq_summary = {
        "passed_variants": passed_variants,
        "failed_variants": failed_variants,
        "prior_advisory_candidate_variants_passed_replication": advisory_passed,
        "prior_advisory_candidate_variants_failed_replication": advisory_failed,
        "prior_advisory_candidate_failure_recommendation": ("recommend the lead consider downgrading both existing and new checkpoints to diagnostic for: " + ", ".join(advisory_failed)) if advisory_failed else "none",
        "compact16_prior_diagnostic_outcome": {
            "prior_final_status": "diagnostic",
            "seed_replication_status": variants["compact16"]["seed_replication"]["status"],
            "both_layers_passed_may_suggest_lead_reconsider": bool(compact16_passed_both),
            "self_upgrade_performed": False,
        },
        "no_seed_or_variant_selection": True,
        "note": "All four variants and both new seeds are reported. Recommendations only; no GitHub, manifest, or existing-artifact edits were made by this wave.",
    }

    agg = {
        "schema": "hyperreactor.speech-commands.compact-seedrep-wave.aggregate/1",
        "wave": WAVE,
        "owner": OWNER,
        "group": GROUP,
        "dataset": "Google Speech Commands v0.02 speaker-disjoint ten-label split derived from the public validation shard, identical to compact96/compact64/compact48/compact32/compact16",
        "model_variant": "Whisper-small frozen encoder plus compact16/compact32/compact48/compact64 MLP heads (seed-replication wave)",
        "seeds": new_seed_resources,
        "seeds_note": "New seeds 349/350; predeclared replication seeds verified unused in existing speech artifacts (speech-artifact seeds observed before this wave: " + ", ".join(str(x) for x in pre["summary"]["prior_speech_artifact_seeds"]) + "). seed349 ran on gpuhub-a and seed350 on gpuhub-b, one seed per GPUHub, concurrently; compact16, compact32, compact48, and compact64 were trained sequentially within each seed run on one shared frozen-feature cache.",
        "execution_route": {
            "primary_resources": ["gpuhub-a", "gpuhub-b"],
            "execution_mode": "concurrent per-node: seed349 on gpuhub-a, seed350 on gpuhub-b; one lease per node; compact16 -> compact32 -> compact48 -> compact64 sequential within each node on shared frozen-encoder features",
            "fallback_used": False,
        },
        "queue_before_claim": queue_before,
        "training_config": {
            "labels": [int(x) for x in LABELS.split(",")],
            "label_names": EXPECTED_LABEL_NAMES,
            "max_per_class": MAX_PER_CLASS,
            "epochs": EPOCHS,
            "feature_extraction_batch": BATCH,
            "feature_extraction_batch_note": "batch 16 and OMP/MKL 8 on GPUHub, restored to the compact96/compact32/compact16 protocol; training minibatch split remains 64",
            "training_minibatch_split": 64,
            "optimizer": "AdamW lr=0.002 weight_decay=0.02",
            "loss": "cross_entropy label_smoothing=0.01, minibatch split 64 over permuted train features",
            "head": "LayerNorm(768) -> Linear(768, hidden) -> GELU -> Dropout(0.10) -> Linear(hidden, 10)",
            "hidden_units": {v: int(v.removeprefix("compact")) for v in VARIANTS},
            "variant_training_order": list(VARIANTS),
            "frozen_encoder": "Whisper-small encoder mean-pooled over last_hidden_state; frozen; one shared in-memory feature extraction pass per seed run for all four variants",
            "seed_reset_per_variant": True,
            "train_feature_hash_note": "frozen_feature_train_sha256 differs across seeds because sample_train shuffles all retained training rows with the run seed (max_per_class=500 is non-binding and all 3,089 rows are retained); within each seed all four variants share identical feature tensors (same train and validation hashes), and the validation feature hash is identical across both new seeds and all variants. New-seed train feature hashes differ from legacy seeds as expected; validation features match the GPUHub batch-16 latency-remeasure reference (legacy compact64/48 dragonrange batch-8 validation features differ and that is disclosed separately).",
            "preprocessing_and_extraction": "identical to speech_commands_compact96_head.py / speech_commands_compact64_48_head.py / speech_commands_compact32_16_head.py (mono PCM16 16 kHz WAV, WhisperFeatureExtractor, frozen WhisperModel encoder, mean pooling)",
            "omp_mkl_threads": CPU_THREADS,
            "latency_protocol": {
                "primary": "single head-only p95 round identical to compact96/32/16 primary protocol: probe dx[:1] float32 [1,768], 20 warmup calls, 200 timed calls, CUDA synchronize after each timed call, sorted values[int(0.95*200)-1]/1e6, head left in post-training train mode (Dropout 0.10 active), measured after each variant checkpoint save",
                "primary_metric": "p95_ms_head_only_after_frozen_encoder",
                "sensitivity": "5 predeclared rounds total: round 1 is the primary p95 and rounds 2-5 repeat the same 20-warmup/200-timed-call protocol; all 5 round p95s retained per run; mean of 5 rounds reported as sensitivity only and not used to change predeclared primary status",
                "sensitivity_rounds_total": SENSITIVITY_ROUNDS,
                "seed_aggregation": "arithmetic mean over new seeds 349 and 350",
            },
            "train_seconds_definition": "per variant: head construction, 25 epochs training, evaluation, checkpoint save, and head-only latency measurement after shared feature extraction; shared_feature_pipeline_seconds covers data read/selection, encoder load, and feature extraction once per run",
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
            "note": "The exact compact96-derived train/validation parquet files (hashes 9393ac.../cf05af...) were uploaded to each GPUHub node's wave-scoped remote scratch directory and verified by SHA-256 before training; raw parquets and model weights are not included in artifacts.",
        },
        "feature_consistency": {
            "per_variant": feature_consistency,
            "all_variants_share_identical_validation_feature_sha256_across_new_seeds": len(validation_hashes) == 1,
            "new_validation_feature_sha256": new_validation_feature_sha,
            "matches_gpuhub_latency_remeasure_reference": new_validation_feature_sha == GPUHub_LATENCY_REFERENCE_VALIDATION_FEATURE_SHA256,
            "legacy_feature_reference": legacy_feature_reference,
            "shared_within_new_seed_note": "Within each new seed run, all four variants share one frozen-feature cache, so train and validation feature SHA-256 values are identical across compact16/32/48/64 for that seed. Across seeds, validation features are identical while train feature SHA-256 differs because sample_train shuffles rows using the run seed; new-seed train feature hashes are therefore expected to differ from legacy seeds and from each other.",
        },
        "legacy_seed_baselines": legacy_seed_baselines,
        "compute_resource": {
            "resources": queue_after["resources"],
            "hardware": hardware,
            "queue_plan_revision_before_claim": queue_before["plan_revision"],
            "queue_plan_revision_after_release": queue_after["plan_revision"],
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
            "compact32_16_training_aggregate": {"relative_path": COMPACT32_16_TRAINING_AGG_REL, "sha256": COMPACT32_16_TRAINING_AGG_SHA256},
            "trigger_replay": {
                "execution_authorized": False,
                "effect_invoked": False,
                "cases": ["suggestion", "defer", "stale_abstain", "expired_abstain", "revoked_abstain", "cancelled_abstain", "low_confidence_abstain"],
            },
        },
        "compact96_baseline": compact96,
        "compact96_declared_reference": COMPACT96_DECLARED,
        "predeclared_decision_rule": {
            "scope": "per variant independently; predeclared replication re-test; four variants and both new seeds are reported without selection or rule tuning; descriptive advisory evidence only",
            "base_four_conditions": "mean accuracy >= compact96 mean accuracy - 0.005 AND mean macro-F1 >= compact96 mean macro-F1 - 0.005 AND mean head-only p95 (post-training train mode, same primary protocol) <= compact96 mean head-only p95 * 1.05 AND checkpoint_bytes < 308361; each checkpoint must be below the byte limit",
            "thresholds": thresholds,
            "layer_A": "new seeds 349/350 two-seed mean passes all four base conditions on GPUHub (compact96 baseline hardware-class)",
            "layer_B": "combined four-seed mean (legacy two seeds + new seeds 349/350) passes all four base conditions; existing 2-seed p95 is the legacy same-hardware 2-seed mean: compact32/16 primary GPUHub training-aggregate mean 0.1178865/0.1256465 ms; compact64/48 GPUHub same-hardware latency-remeasure mean 0.09043275/0.0798112 ms; combined 4-seed p95 is the equal-weight average of the existing 2-seed mean and the new 2-seed mean",
            "replication_rule": "seed_replication_passed iff layer A passes AND layer B passes; otherwise seed_replication_failed",
            "latency_hardware": "new p95 measured on GPUHub gpuhub-a/gpuhub-b (NVIDIA GeForce RTX 4090 D, 23.52 GiB visible VRAM each), matching the GPUHub hardware of the compact96 baseline; all seeds and all 5 retained sensitivity rounds are reported; primary checks use the single-round 200-repeat protocol for layers A/B",
            "legacy_p95_policy": "compact32/16 existing p95 values are their training-aggregate GPUHub primary single-round 2-seed means; compact64/48 existing p95 values are the latency-remasure aggregate GPUHub same-hardware 2-seed means (each head mean of 5 rounds over both GPUHub nodes), while their dragonrange training-wave p95 values (0.19085/0.19075 ms) are retained as a caveat only; combined 4-seed p95 uses the predeclared equal-weight average of prior 2-seed mean and new 2-seed mean",
            "status_change_policy": {
                "prior_advisory_candidates": ["compact32", "compact48", "compact64"],
                "if_replication_passed": "recommend new checkpoints may be marked advisory-candidate and retain existing advisory-candidate status",
                "if_replication_failed": "recommend the lead consider downgrading both existing and new checkpoints to diagnostic; this wave makes no GitHub/manifest/artifact edits",
                "compact16_prior_status": "diagnostic",
                "compact16_policy": "report by rule; if both layers pass may recommend the lead reconsider upgrading, but this wave does not self-upgrade; otherwise remains diagnostic",
            },
            "no_rule_tuning_or_seed_selection": True,
        },
        "thresholds": thresholds,
        "seed_replication_overall": seq_summary,
        "seed_replication_summary": replication_summary,
        "variants": variants,
        "runner_results": runner_results,
        "remote_temp_cleanup": {
            "all_runs_cleaned_remote_workdir": all_runs_clean,
            "final_base_cleanup": cleanup_info["final_base_cleanup"],
            "independent_base_absent_check": cleanup_info["independent_base_absent_check"],
            "all_remote_scratch_absent": cleanup_info["all_remote_scratch_absent"],
            "remote_scratch_constant": REMOTE_BASE,
            "note": "Per-run remote subdirectories were removed and verified absent before queue release; the wave-scoped remote scratch base was then removed on both nodes, checked for residual training processes (0 expected), and independently re-checked via fresh SSH connections. Raw audio/model weights are not retained remotely or locally in artifacts.",
        },
        "queue_after_release": {
            "leases": queue_after["leases"],
            "plan_revision": queue_after["plan_revision"],
            "digest": queue_after["digest"],
            "tasks": queue_after["tasks"],
            "resources": queue_after["resources"],
        },
        "hardware": hardware,
        "limitations": [
            "Source Speech Commands keyword labels (yes/no/up/down/left/right/on/off/stop/go) remain separate from HyperReactor four-way policy labels; no mapping to policy labels is asserted.",
            "Latency is head-only p95 after the frozen Whisper-small encoder, measured on one precomputed validation feature row with CUDA synchronization; it excludes audio capture, feature extraction, encoder inference, streaming, and end-to-end latency.",
            "Frozen encoder comparison only; the small trained MLP head is the only learned component, and all four variants share the same frozen encoder features within each new seed run.",
            "The predeclared primary latency criterion uses the exact single-round 20-warmup + 200-timed-call protocol of compact96/compact32/compact16, with the measurement taken immediately after each variant checkpoint save; head-only p95 is noisy across runs. A 5-round mean sensitivity is also recorded with all rounds retained but does not change the predeclared status; legacy compact32/16 seeds show wide single-round spread (compact32 0.105657/0.130116 ms; compact16 0.07302/0.178273 ms).",
            "Layer A (new seeds 349/350) is internally consistent on GPUHub RTX 4090 D with feature-extraction batch 16 and OMP/MKL 8. Layer B combines legacy seeds 347/348 (GPUHub, batch 16/OMP8, compact32/16) and legacy seeds 345/346 (compact64/48: trained on dragonrange with feature-extraction batch 8/OMP4, latency remeasured on GPUHub) with the new seeds. Legacy compact64/48 validation feature hashes therefore differ from the new GPUHub batch-16 feature hash; this is expected from extraction batch/host differences and is a declared limitation of retrospectively combining layers, not a data split mismatch.",
            "Layer B p95 aggregation mixes single-round primary means (legacy compact32/16 and all new runs) with 5-round GPUHub remeasure means (legacy compact64/48) per the predeclared equal-weight rule; it is not a single homogeneous latency protocol estimate. The 5-round sensitivity means provide a like-for-like comparison against legacy compact64/48 GPUHub remeasure values.",
            "compact64/48 legacy training-wave rules on dragonrange were diagnostic on latency (dragonrange p95 0.19085/0.19075 ms); their final advisory-candidate status comes from the separate predeclared GPUHub same-hardware remeasure that passed all four conditions. Those dragonrange values are retained in existing_runs for transparency and are not used in either replication layer.",
            "New-layer evidence covers two seeds (349/350) and layer B four seeds; these are small samples and descriptive evidence only, with no claim of statistical significance or production readiness.",
            "Descriptive footprint/latency Pareto evidence only; not a production default and grants no execution authority. compact16 was previously diagnostic and this wave does not self-upgrade it; any recommendation to reconsider is left to the lead.",
            "Raw audio and checkpoints remain outside public evidence; published evidence contains only metrics, confusion matrices, hashes, and relative paths. No GitHub publishing, CI, manifest, or existing-artifact edits were performed; PR #1244 / commit 0d5d622 is referenced as external advisory evidence only.",
            "Run timings and single-round p95 are hardware/load dependent; queue leases were released and remote scratch removed before aggregate publication. All seeds, variants, checks, margins, and sensitivity rounds are reported without cherry-picking.",
        ],
    }
    return agg
def write_markdown(agg: dict):
    def f6(x):
        return f"{float(x):.6f}"
    def f10(x):
        return f"{float(x):.10f}"
    th = agg["thresholds"]
    c96 = agg["compact96_baseline"]["mean"]
    lines = [
        "# Speech Commands Whisper-small compact16/32/48/64 seed-replication wave (seeds 349/350)",
        "",
        "New seeds 349 and 350 each train compact16, compact32, compact48, and compact64 MLP heads sequentially on one shared in-memory frozen Whisper-small encoder feature cache per seed run, using the exact same speaker-disjoint ten-label parquet split and training protocol as compact96/compact64/compact48/compact32/compact16. seed349 ran on gpuhub-a and seed350 on gpuhub-b (one seed per GPUHub, concurrent nodes), with feature-extraction batch 16 and OMP/MKL 8, training minibatch split 64, and head-only p95 measured after each variant checkpoint save (single primary round plus 5-round sensitivity).",
        "",
        "## New per-seed results (seeds 349/350)",
        "",
        "| variant | resource | seed | accuracy | macro-F1 | head-only p95 ms (primary) | 5-round mean p95 ms | train s | checkpoint bytes | checkpoint SHA-256 |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for variant in VARIANTS:
        for r in agg["variants"][variant]["new_runs"]:
            lines.append(f"| {variant} | {r['resource']} | {r['seed']} | {r['accuracy']:.6f} | {r['macro_f1']:.6f} | {r['p95_ms_head_only_after_frozen_encoder']:.6f} | {r['p95_ms_head_only_sensitivity_mean']:.6f} | {r['train_seconds']:.2f} | {r['checkpoint_bytes']} | `{r['checkpoint_sha256']}` |")
        m = agg["variants"][variant]["mean_new_2seed"]
        lines.append(f"| {variant} new 2-seed mean | gpuhub-a+b | 349,350 | {m['accuracy']:.6f} | {m['macro_f1']:.6f} | {m['p95_ms_head_only_after_frozen_encoder']:.6f} | {m['p95_ms_head_only_sensitivity_5round_mean']:.6f} | {m['train_seconds']:.2f} | {m['checkpoint_bytes']:.1f} | - |")
    lines += [
        "",
        "## Layer A — new seeds 349/350 two-seed means",
        "",
        f"Predeclared base thresholds: mean accuracy >= {f10(th['mean_accuracy_min_inclusive'])}, mean macro-F1 >= {f10(th['mean_macro_f1_min_inclusive'])}, mean head-only p95 <= {f10(th['mean_head_p95_ms_max_inclusive'])} ms, checkpoint_bytes < 308361.",
        "",
        "| variant | mean accuracy | acc margin | mean macro-F1 | F1 margin | mean p95 ms | p95 headroom ms | mean bytes | bytes margin | layer A four conditions | layer A status |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |",
    ]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        m = v["mean_new_2seed"]
        d = v["new_2seed_decision"]
        mg = d["margins"]
        lines.append(f"| {variant} | {m['accuracy']:.6f} | {mg['mean_accuracy_minus_threshold']:+.6f} | {m['macro_f1']:.6f} | {mg['mean_macro_f1_minus_threshold']:+.6f} | {m['p95_ms_head_only_after_frozen_encoder']:.6f} | {mg['mean_head_p95_headroom_ms']:+.6f} | {m['checkpoint_bytes']:.0f} | {mg['checkpoint_bytes_below_max_exclusive']:+.0f} | {d['all_four_conditions_passed']} | {d['status']} |")
    lines += [
        "",
        "## Layer B — combined four-seed means",
        "",
        "| variant | legacy seeds | legacy mean acc | legacy mean F1 | legacy p95 ms (same hardware) | new mean acc | new mean F1 | new mean p95 ms | combined mean acc | combined mean F1 | combined mean p95 ms | combined mean bytes |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        e = v["existing_2seed_mean"]
        n = v["mean_new_2seed"]
        c = v["combined_4seed_mean"]
        seeds_txt = "/".join(str(x) for x in v["existing_seeds"])
        lines.append(f"| {variant} | {seeds_txt} | {e['accuracy']:.6f} | {e['macro_f1']:.6f} | {e['head_p95_ms_same_hardware']:.6f} | {n['accuracy']:.6f} | {n['macro_f1']:.6f} | {n['p95_ms_head_only_after_frozen_encoder']:.6f} | {c['accuracy']:.6f} | {c['macro_f1']:.6f} | {c['p95_ms_head_only_after_frozen_encoder']:.6f} | {c['checkpoint_bytes']:.0f} |")
    lines += [
        "",
        "| variant | combined acc margin | combined F1 margin | combined p95 headroom ms | combined bytes margin | layer B four conditions | layer B status |",
        "| --- | ---: | ---: | ---: | ---: | --- | --- |",
    ]
    for variant in VARIANTS:
        d = agg["variants"][variant]["combined_4seed_decision"]
        mg = d["margins"]
        lines.append(f"| {variant} | {mg['mean_accuracy_minus_threshold']:+.6f} | {mg['mean_macro_f1_minus_threshold']:+.6f} | {mg['mean_head_p95_headroom_ms']:+.6f} | {mg['checkpoint_bytes_below_max_exclusive']:+.0f} | {d['all_four_conditions_passed']} | {d['status']} |")
    lines += [
        "",
        "Legacy same-hardware p95 policy: compact32/16 use their training-aggregate GPUHub primary single-round 2-seed means (0.1178865 / 0.1256465 ms); compact64/48 use their GPUHub same-hardware latency-remeasure 2-seed means (0.09043275 / 0.0798112 ms). Compact64/48 dragonrange training-wave p95 values (0.19085 / 0.19075 ms) are retained as a caveat only and are not used in Layer B. Combined four-seed p95 is the predeclared equal-weight average of legacy 2-seed mean and new 2-seed mean.",
        "",
        "## Predeclared seed-replication decision and recommendation",
        "",
        "`seed_replication_passed` iff Layer A (new 2-seed mean) passes all four conditions AND Layer B (combined 4-seed mean) passes all four conditions; otherwise `seed_replication_failed`. Evaluated per variant independently.",
        "",
        "| variant | layer A | layer B | replication criterion | prior final status | suggested lead action |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        sr = v["seed_replication"]
        lines.append(f"| {variant} | {sr['new_2seed_four_conditions_passed']} | {sr['combined_4seed_four_conditions_passed']} | {sr['status']} | {v['prior_status']['final_status']} | {v['recommendation']['suggested_lead_action']} |")
    lines += [
        "",
        "## Per-seed ranges",
        "",
        "| variant | seed set | accuracy min / max / range | macro-F1 min / max / range | p95 ms min / max / range | bytes min / max / range |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        rg = v["ranges"]
        for label, key, p95key in (
            ("new " + "/".join(str(x) for x in v["new_seeds"]), "new_2seed", "head_p95_ms_primary"),
            ("existing " + "/".join(str(x) for x in v["existing_seeds"]), "existing_2seed", "head_p95_ms_same_hardware"),
            ("combined " + "/".join(str(x) for x in agg["variants"][variant]["combined_4seed_mean"]["seeds"]), "combined_4seed", "head_p95_ms"),
        ):
            s = rg[key]
            a, f, p, b = s["accuracy"], s["macro_f1"], s[p95key], s["checkpoint_bytes"]
            lines.append(f"| {variant} | {label} | {a['min']:.6f} / {a['max']:.6f} / {a['range']:.6f} | {f['min']:.6f} / {f['max']:.6f} / {f['range']:.6f} | {p['min']:.6f} / {p['max']:.6f} / {p['range']:.6f} | {b['min']:.0f} / {b['max']:.0f} / {b['range']:.0f} |")
    c64_rg = agg["variants"]["compact64"]["ranges"]["existing_2seed"]["head_p95_ms_dragonrange_training_wave"]
    c48_rg = agg["variants"]["compact48"]["ranges"]["existing_2seed"]["head_p95_ms_dragonrange_training_wave"]
    lines += [
        "",
        f"Legacy compact64/48 dragonrange training-wave p95 ranges (not used in decisions): compact64 {c64_rg['min']:.6f} / {c64_rg['max']:.6f} / {c64_rg['range']:.6f} ms; compact48 {c48_rg['min']:.6f} / {c48_rg['max']:.6f} / {c48_rg['range']:.6f} ms.",
        "",
        "## Comparison with compact96 baseline",
        "",
        f"compact96 recomputed mean: accuracy {c96['accuracy']:.10f}, macro-F1 {c96['macro_f1']:.10f}, head-only p95 {c96['p95_ms_head_only_after_frozen_encoder']:.6f} ms, checkpoint {int(c96['checkpoint_bytes'])} bytes (seeds 181/182, advisory-candidate).",
        "",
        "| variant | layer | accuracy | delta acc | macro-F1 | delta F1 | p95 ms | delta p95 ms (ratio) | bytes | delta bytes (reduction fraction) |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        rows = (
            ("new 2-seed", v["mean_new_2seed"]["accuracy"], v["mean_new_2seed"]["macro_f1"], v["mean_new_2seed"]["p95_ms_head_only_after_frozen_encoder"], v["mean_new_2seed"]["checkpoint_bytes"], v["delta_vs_compact96"]["new_2seed"]),
            ("legacy 2-seed", v["existing_2seed_mean"]["accuracy"], v["existing_2seed_mean"]["macro_f1"], v["existing_2seed_mean"]["head_p95_ms_same_hardware"], v["existing_2seed_mean"]["checkpoint_bytes"], v["delta_vs_compact96"]["existing_2seed"]),
            ("combined 4-seed", v["combined_4seed_mean"]["accuracy"], v["combined_4seed_mean"]["macro_f1"], v["combined_4seed_mean"]["p95_ms_head_only_after_frozen_encoder"], v["combined_4seed_mean"]["checkpoint_bytes"], v["delta_vs_compact96"]["combined_4seed"]),
        )
        for label, acc, f1, p95, nbytes, d in rows:
            lines.append(f"| {variant} | {label} | {acc:.6f} | {d['accuracy']:+.6f} | {f1:.6f} | {d['macro_f1']:+.6f} | {p95:.6f} | {d['head_p95_ms']:+.6f} ({d['p95_ratio']:.3f}x) | {nbytes:.0f} | {d['checkpoint_bytes']:+.0f} ({d['checkpoint_bytes_reduction_fraction']:.3f}) |")
    lines += [
        "",
        "## Existing legacy per-seed results",
        "",
        "| variant | seed | training resource | accuracy | macro-F1 | same-hardware p95 ms | dragonrange training p95 ms | checkpoint bytes | checkpoint SHA-256 |",
        "| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for variant in VARIANTS:
        for r in agg["variants"][variant]["existing_runs"]:
            dragon = "-" if r.get("head_p95_ms_dragonrange_training_wave") is None else f"{r['head_p95_ms_dragonrange_training_wave']:.6f}"
            lines.append(f"| {variant} | {r['seed']} | {r['training_resource']} | {r['accuracy']:.6f} | {r['macro_f1']:.6f} | {r['head_p95_ms_same_hardware']:.6f} | {dragon} | {r['checkpoint_bytes']} | `{r['checkpoint_sha256']}` |")
    lines += ["", "Existing legacy confusion matrices, feature hashes, and per-node GPUHub latency values are recorded in the JSON aggregate under `variants.<variant>.existing_runs`.", "", "## Confusion matrices — new seeds 349/350", ""]
    for variant in VARIANTS:
        for r in agg["variants"][variant]["new_runs"]:
            lines += [f"### {variant} seed{r['seed']} ({r['resource']})", "", "| true \\ pred | " + " | ".join(str(c) for c in range(10)) + " |", "| --- | " + " | ".join("---:" for _ in range(10)) + " |"]
            for true_label, row in enumerate(r["confusion"]):
                lines.append(f"| {true_label} | " + " | ".join(str(x) for x in row) + " |")
            lines.append("")
    feat = agg["feature_consistency"]
    lines += [
        "## Feature hashes and provenance",
        "",
        f"Train parquet SHA-256: `{agg['data_provenance']['derived_train_sha256']}` ({agg['data_provenance']['derived_train_rows']} rows). Validation parquet SHA-256: `{agg['data_provenance']['derived_validation_sha256']}` ({agg['data_provenance']['derived_validation_rows']} rows). Combined data SHA-256: `{agg['data_provenance']['derived_data_sha256']}`. Speaker overlap: {agg['data_provenance']['speaker_overlap_count']}. Public source shard SHA-256: `{agg['data_provenance']['source_shard_sha256']}`.",
        "",
        f"New-wave validation feature SHA-256 (identical across seeds 349/350 and all four variants): `{feat['new_validation_feature_sha256']}`; matches GPUHub latency-remeasure reference: {feat['matches_gpuhub_latency_remeasure_reference']}.",
        "",
        "New-wave train feature SHA-256 by seed/variant (identical across all four variants within a seed; differs across seeds because `sample_train` shuffles retained training rows with the run seed):",
        "",
    ]
    for variant in VARIANTS:
        fc = feat["per_variant"][variant]
        by_seed = ", ".join(f"seed{k}: `{val}`" for k, val in fc["train_feature_sha256_by_seed"].items())
        lines.append(f"- {variant}: {by_seed}")
    lf = feat["legacy_feature_reference"]
    lines += [
        "",
        f"Legacy compact32/16 GPUHub validation feature SHA-256: `{lf['compact32_16_legacy_gpuhub']['validation_feature_sha256']}` (matches new-wave hash: {lf['compact32_16_legacy_gpuhub']['matches_new_gpuhub_reference']}); legacy compact64/48 dragonrange validation feature SHA-256: `{lf['compact64_48_legacy_dragonrange']['validation_feature_sha256']}` (matches new-wave hash: {lf['compact64_48_legacy_dragonrange']['matches_new_gpuhub_reference']}, expected difference because legacy compact64/48 used feature-extraction batch 8/OMP4 on dragonrange while this wave uses batch 16/OMP8 on GPUHub).",
        "",
        "## Cleanup and queue",
        "",
        f"Per-run remote workdirs cleaned: {agg['remote_temp_cleanup']['all_runs_cleaned_remote_workdir']}; wave-scoped remote scratch absent after final cleanup and independent fresh-SSH re-check: {agg['remote_temp_cleanup']['all_remote_scratch_absent']}; residual training processes reported: gpuhub-a={agg['remote_temp_cleanup']['final_base_cleanup']['gpuhub-a']['residual_training_process_count']}, gpuhub-b={agg['remote_temp_cleanup']['final_base_cleanup']['gpuhub-b']['residual_training_process_count']}. Queue before claim: leases={agg['queue_before_claim']['leases']}, plan_revision={agg['queue_before_claim']['plan_revision']}. Queue after release: leases={agg['queue_after_release']['leases']}, tasks={agg['queue_after_release']['tasks']}, plan_revision={agg['queue_after_release']['plan_revision']}.",
        "",
        "## Limitations",
        "",
    ]
    for item in agg["limitations"]:
        lines.append(f"- {item}")
    env_a = (agg.get("hardware", {}).get("device_environment_by_resource") or {}).get("gpuhub-a", {})
    env_b = (agg.get("hardware", {}).get("device_environment_by_resource") or {}).get("gpuhub-b", {})
    lines += [
        "",
        "## Hardware and scripts",
        "",
        f"gpuhub-a: python={env_a.get('python')}, torch={env_a.get('torch')}, cuda={env_a.get('cuda_version')}, GPU={env_a.get('gpu_name')} ({env_a.get('gpu_vram_gib')} GiB), transformers={env_a.get('transformers')}, pyarrow={env_a.get('pyarrow')}. gpuhub-b: python={env_b.get('python')}, torch={env_b.get('torch')}, cuda={env_b.get('cuda_version')}, GPU={env_b.get('gpu_name')} ({env_b.get('gpu_vram_gib')} GiB), transformers={env_b.get('transformers')}, pyarrow={env_b.get('pyarrow')}.",
        "",
        f"Head script: `{agg['runtime_provenance']['head_script_sha256']}` ({agg['runtime_provenance']['head_script_bytes']} bytes). Runner: `{agg['runtime_provenance']['runner_sha256']}` ({agg['runtime_provenance']['runner_bytes']} bytes).",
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

    agg = build_aggregate(cleanup_info, pre)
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
        "aggregate_markdown_relative_path": ARTIFACT_REL + "/aggregate.md",
        "aggregate_sha256": file_sha256(ARTIFACT_DIR / "aggregate.json"),
        "aggregate_bytes": (ARTIFACT_DIR / "aggregate.json").stat().st_size,
        "aggregate_markdown_sha256": file_sha256(ARTIFACT_DIR / "aggregate.md"),
        "variants": {
            v: {
                "new_2seed_mean": agg["variants"][v]["mean_new_2seed"],
                "combined_4seed_mean": agg["variants"][v]["combined_4seed_mean"],
                "new_2seed_decision": agg["variants"][v]["new_2seed_decision"],
                "combined_4seed_decision": agg["variants"][v]["combined_4seed_decision"],
                "seed_replication": agg["variants"][v]["seed_replication"],
                "prior_final_status": agg["variants"][v]["prior_status"]["final_status"],
                "suggested_lead_action": agg["variants"][v]["recommendation"]["suggested_lead_action"],
            }
            for v in VARIANTS
        },
        "seed_replication_overall": agg["seed_replication_overall"],
        "queue_after_release": agg["queue_after_release"],
        "remote_temp_cleanup": agg["remote_temp_cleanup"],
        "runner_results": agg["runner_results"],
        "head_script_sha256": agg["runtime_provenance"]["head_script_sha256"],
        "runner_sha256": agg["runtime_provenance"]["runner_sha256"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    main()
