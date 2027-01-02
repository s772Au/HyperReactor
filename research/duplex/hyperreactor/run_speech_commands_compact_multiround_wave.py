"""Run the prospective Speech Commands compact16/32/48/64 multi-round wave on GPUHub.

Wave 20270103 seeds351/352: train compact16/32/48/64 sequentially on one shared
frozen Whisper-small feature cache per node (seed351 on gpuhub-a, seed352 on
gpuhub-b), with the predeclared primary latency defined as the arithmetic mean of
5 independent post-training train-mode head-only p95 rounds (20 warmup + 200 timed
calls each, CUDA sync). Round 1 single-round p95 is retained for descriptive
disclosure only and is never substituted for primary. The same nodes remeasure the
existing compact96 seeds181/182 checkpoints with the exact same 5-round protocol;
the reference latency is the equal-weight mean of the two seeds' 5-round means.

This runner reuses two terminal speech-commands-small GPUHub queue slots, uploads
verified data/model/reference checkpoints to a wave-scoped remote scratch directory,
downloads and validates every result/checkpoint, generates aggregate evidence plus
Markdown summary and a self-check file, releases leases, and independently verifies
remote cleanup. It never edits existing scripts, artifacts, manifests, GitHub state,
or old checkpoint statuses. All predeclared rule constants below are fixed before
the formal run.
"""
from __future__ import annotations

import argparse
import base64
import concurrent.futures
import hashlib
import json
import math
import os
import pathlib
import statistics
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
SCRIPT = ROOT / "speech_commands_compact_multiround_head.py"
RUNNER = ROOT / "run_speech_commands_compact_multiround_wave.py"
ARTIFACT_DIR = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT-MULTIROUND-WAVE-20270103"
ARTIFACT_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT-MULTIROUND-WAVE-20270103"
WAVE = "SPEECH-COMMANDS-COMPACT-MULTIROUND-WAVE-20270103"

OWNER = "codex-speech-compact-multiround-20270103"
GROUP = "model-training"
REMOTE_BASE = "/tmp/hr-speech-compact-multiround-20270103"
LEASE_US = 3 * 60 * 60 * 1_000_000
PROBE_MAX_AGE_US = 15 * 60 * 1_000_000

NODES = [
    {
        "resource": "gpuhub-a",
        "task_id": "speech-commands-small-gpuhub-a-20270101",
        "seed": 351,
        "reference_seed": 181,
        "reference_result_artifact": "speech-commands-compact96-gpuhub-a-20270101",
        "reference_checkpoint_sha256": "e1f2767de671233ca155adddbbe93bfcb4901a3d3c7bce69453c9c3858bebc8f",
    },
    {
        "resource": "gpuhub-b",
        "task_id": "speech-commands-small-gpuhub-b-20270101",
        "seed": 352,
        "reference_seed": 182,
        "reference_result_artifact": "speech-commands-compact96-gpuhub-b-20270101",
        "reference_checkpoint_sha256": "6d7173c23e1ad4d2df4a7082ecbb6df68e08dec42cf47b5ffeaf0cc4b23f5908",
    },
]
VARIANTS = ("compact16", "compact32", "compact48", "compact64")
HIDDENS = "16,32,48,64"
SEEDS = (351, 352)
REFERENCE_SEEDS = (181, 182)
EPOCHS = 25
BATCH = 16
MAX_PER_CLASS = 500
LABELS = "0,1,2,3,4,5,6,7,8,9"
LATENCY_ROUNDS = 5
WARMUP_CALLS = 20
TIMED_REPEATS = 200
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
EXPECTED_VALIDATION_FEATURE_SHA256 = "b7545adcefb46b1cad8164f2f60c1a336691cb92939f3d2a2bdea10f78bc1679"
MODEL_FILE_SHA256 = {
    "config.json": "e6a2b489da1b5aed65a8eb8d1e7466fa867ad5643a8bc138ba708bd56b2875c4",
    "model.safetensors": "1d7734884874f1a1513ed9aa760a4f8e97aaa02fd6d93a3a85d27b2ae9ca596b",
    "preprocessor_config.json": "9b5cd03a36fbb8a627c64d98a5b5b126ead95a77720723944487311f0110b666",
}

RESULT_SCHEMA = "hyperreactor.speech-commands-v0.02.whisper-head-multiround/1"
CHECKPOINT_SCHEMA = "hyperreactor.speech-commands-v0.02.whisper-head/1"
REFERENCE_SCHEMA = "hyperreactor.speech-commands.compact96-multiround-reference/1"
PROTOCOL_ID = "speech-compact-multiround-5x20warmup-200timed-20270103"

COMPACT96_DECLARED = {
    "mean_accuracy": 0.9690553745928339,
    "mean_macro_f1": 0.9697768642388198,
    "checkpoint_bytes": 308361,
    "historical_reported_mean_single_round_p95_ms": 0.1381125,
    "per_seed": {
        "gpuhub-a": {"seed": 181, "accuracy": 0.9609120521172638, "macro_f1": 0.9622068971435656, "historical_reported_p95_ms": 0.160412},
        "gpuhub-b": {"seed": 182, "accuracy": 0.9771986970684039, "macro_f1": 0.977346831334074, "historical_reported_p95_ms": 0.115813},
    },
}
MEAN_ACCURACY_MIN = 0.9640553745928339
MEAN_MACRO_F1_MIN = 0.9647768642388198
P95_NOISE_FACTOR = 1.05
CHECKPOINT_BYTES_MAX_EXCLUSIVE = 308361

COMPACT96_EVIDENCE = ROOT / "artifacts" / "SPEECH-COMMANDS-COMPACT96-WAVE-20270101.json"
COMPACT96_EVIDENCE_REL = "model-training-20270101/artifacts/SPEECH-COMMANDS-COMPACT96-WAVE-20270101.json"
COMPACT96_EVIDENCE_SHA256 = "a82ba807ccc344db62e25024514256e0b268c9e762f92b493f869112f63d78ea"
PRIOR_WAVE = "SPEECH-COMMANDS-COMPACT-SEEDREP-WAVE-20270103"
PRIOR_AGG = ROOT / "artifacts" / PRIOR_WAVE / "aggregate.json"
PRIOR_AGG_REL = "model-training-20270101/artifacts/" + PRIOR_WAVE + "/aggregate.json"
PRIOR_AGG_SHA256 = "481bb72284ad9e1a362915b9ea20dae6e91742792c0fbcade402f567ee66ae6f"
EXISTING_HEAD = ROOT / "speech_commands_compact_seedrep_head.py"
EXISTING_RUNNER = ROOT / "run_speech_commands_compact_seedrep_wave.py"
EXISTING_HEAD_SHA256 = "e13b5e47d20d784eacfcad334027f9e63c74175adea3f816827f9ffdd5aaa100"
EXISTING_RUNNER_SHA256 = "2fde838ee63313960521e844dbd497c963038ce89c9e8ef12bcef3bf94215163"

PROTOCOL_MOTIVATION = (
    "Prior compact speech-commands waves used a single 20-warmup + 200-timed-call post-training train-mode p95 round as the primary latency metric. "
    "That single-round statistic showed wide round-to-round noise in the prior wave's retained 5-round sensitivity data, and old seeds349/350 failed the old predeclared A+B rule on the single-round primary latency. "
    "This new wave prospectively predeclares the arithmetic mean of 5 independent rounds per checkpoint as the primary latency on previously unused seeds351/352, and applies the identical 5-round protocol to the existing compact96 seeds181/182 checkpoints on the same two GPUHub nodes. "
    "This is a new prospective protocol test, not a retroactive modification of the old A+B rule. Old seeds349/350 remain failed/diagnostic, old compact32/48/64 checkpoints remain diagnostic, and compact96 seeds181/182 remain advisory-candidate."
)

PREDECLARED_DECISION_RULE = {
    "rule_id": "speech-compact-multiround-prospective-20270103",
    "predeclared_before_formal_run": True,
    "scope": "Prospective per-variant rule on new seeds351/352 only. All four variants, both seeds, and all 5 latency rounds per new checkpoint and compact96 reference seed are reported without selection, exclusions, or rule tuning.",
    "protocol_motivation": PROTOCOL_MOTIVATION,
    "primary_latency_definition": "per-seed latency = arithmetic mean of the 5 independent post-training train-mode head-only p95 rounds (each: 20 warmup calls + 200 timed calls, CUDA synchronize, probe dx[:1]); variant 2-seed mean latency = arithmetic mean of the two per-seed 5-round means; compact96 reference latency = equal-weight arithmetic mean of seeds181/182 this-wave 5-round means",
    "round1_policy": "the first single-round p95 is retained and disclosed as a descriptive comparison only; it is never substituted for the predeclared 5-round mean primary",
    "conditions_per_variant_independently": {
        "1_mean_accuracy_ge": 0.9640553745928339,
        "2_mean_macro_f1_ge": 0.9647768642388198,
        "3_mean_5round_p95_ms_le": "compact96_this_wave_reference_latency_ms * 1.05",
        "4_every_new_checkpoint_bytes_lt": 308361,
    },
    "accuracy_threshold_derivation": "compact96 existing 2-seed mean accuracy 0.9690553745928339 minus 0.005",
    "macro_f1_threshold_derivation": "compact96 existing 2-seed mean macro-F1 0.9697768642388198 minus 0.005",
    "latency_threshold_derivation": "this-wave compact96 reference remeasurement latency (equal-weight mean of seeds181/182 5-round mean p95 values) times 1.05",
    "bytes_threshold_derivation": "strictly less than compact96 checkpoint bytes 308361 for every new checkpoint",
    "pass_decision_status": "multi_round_footprint_advisory_candidate",
    "fail_decision_status": "multi_round_footprint_diagnostic",
    "suggested_new_checkpoint_label_if_pass": "advisory-candidate",
    "suggested_new_checkpoint_label_if_fail": "diagnostic",
    "recommendation_scope": "only the 8 new checkpoints from seeds351/352 in this wave; this wave makes no GitHub, manifest, or old-artifact edits and applies no status changes",
    "old_states_unchanged": "prior seeds349/350 remain failed/diagnostic; old compact32/48/64 six checkpoints remain diagnostic; compact96 seeds181/182 remain advisory-candidate",
    "old_rule_not_modified": "this wave does not retroactively alter the prior predeclared A+B rule; prior 5-round values remain descriptive sensitivity only in the old wave",
    "no_seed_round_node_or_variant_selection": True,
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


def rel_local(path: pathlib.Path) -> str:
    return path.resolve().relative_to(ROOT.parent.resolve()).as_posix()


def head_parameter_count(hidden: int) -> int:
    return (768 + 768) + (768 * hidden + hidden) + (hidden * 10 + 10)


def _close(a, b, tol: float = 1e-9) -> bool:
    return abs(float(a) - float(b)) <= tol


def metric_stats(values) -> dict:
    vals = [float(x) for x in values]
    return {
        "count": len(vals),
        "mean": sum(vals) / len(vals),
        "std_dev_sample": statistics.stdev(vals) if len(vals) > 1 else 0.0,
        "std_dev_population": statistics.pstdev(vals),
        "min": min(vals),
        "max": max(vals),
        "range": max(vals) - min(vals),
    }


def round_statistics(values) -> dict:
    vals = [float(x) for x in values]
    if not vals or any(not math.isfinite(x) or x <= 0 for x in vals):
        raise ValueError("latency rounds must be finite positive numbers")
    mean = sum(vals) / len(vals)
    return {
        "count": len(vals),
        "mean": mean,
        "std_dev_sample": statistics.stdev(vals) if len(vals) > 1 else 0.0,
        "std_dev_population": statistics.pstdev(vals),
        "min": min(vals),
        "max": max(vals),
        "range": max(vals) - min(vals),
        "std_dev_sample_definition": "sample standard deviation (n-1) across the retained rounds; descriptive",
        "std_dev_population_definition": "population standard deviation (n) across the retained rounds; descriptive",
    }


def recompute_metrics_from_confusion(cm):
    if not isinstance(cm, list) or len(cm) != 10 or any(not isinstance(row, list) or len(row) != 10 for row in cm):
        raise RuntimeError("confusion matrix malformed")
    total = sum(sum(row) for row in cm)
    if total <= 0:
        raise RuntimeError("empty confusion matrix")
    acc = sum(cm[i][i] for i in range(10)) / total
    f1s = []
    for k in range(10):
        tp = cm[k][k]
        fp = sum(cm[r][k] for r in range(10)) - tp
        fn = sum(cm[k]) - tp
        p = tp / max(1, tp + fp)
        r = tp / max(1, tp + fn)
        f1s.append(2 * p * r / max(1e-12, p + r))
    return acc, sum(f1s) / len(f1s)


def validate_data_fields(payload: dict) -> None:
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
    if payload.get("classes") != list(range(10)):
        raise RuntimeError("result classes mismatch")
    names = payload.get("class_names") or {}
    if [names.get(str(c)) for c in range(10)] != EXPECTED_LABEL_NAMES:
        raise RuntimeError("result class names mismatch")
    if payload.get("feature_dim") != 768:
        raise RuntimeError("result feature dim mismatch")
    if payload.get("frozen_feature_validation_sha256") != EXPECTED_VALIDATION_FEATURE_SHA256:
        raise RuntimeError("result validation feature hash does not match the predeclared GPUHub reference feature hash")
    for key in ("frozen_feature_train_sha256", "frozen_feature_validation_sha256"):
        value = payload.get(key)
        if not isinstance(value, str) or len(value) != 64:
            raise RuntimeError("result frozen feature hash malformed")


def validate_round_fields(payload: dict, order_expected: str, save_flag: bool, load_flag: bool, ref_flag: bool) -> None:
    rounds = payload.get("p95_ms_head_only_rounds")
    if not isinstance(rounds, list) or len(rounds) != LATENCY_ROUNDS or payload.get("p95_ms_head_only_rounds_count") != LATENCY_ROUNDS:
        raise RuntimeError("result latency rounds malformed")
    vals = [float(x) for x in rounds]
    if any(not math.isfinite(x) or x <= 0 for x in vals):
        raise RuntimeError("result latency rounds contain nonfinite or nonpositive value")
    mean = sum(vals) / len(vals)
    if abs(mean - float(payload.get("p95_ms_head_only_5round_mean", -1))) > 1e-12:
        raise RuntimeError("result 5-round mean mismatch")
    if payload.get("p95_ms_head_only_primary_metric") != "p95_ms_head_only_5round_mean":
        raise RuntimeError("result primary metric label mismatch")
    round1 = float(payload.get("p95_ms_head_only_round1_single_round_descriptive_only", -1))
    if abs(round1 - vals[0]) > 1e-12:
        raise RuntimeError("result round1 descriptive value mismatch")
    if payload.get("p95_ms_head_only_round1_is_primary") is not False:
        raise RuntimeError("round1 must not be recorded as primary")
    stats = payload.get("p95_ms_head_only_round_statistics")
    if not isinstance(stats, dict):
        raise RuntimeError("result round statistics missing")
    exp = round_statistics(vals)
    for key in ("count", "mean", "std_dev_sample", "std_dev_population", "min", "max", "range"):
        if key not in stats:
            raise RuntimeError(f"result round statistics missing {key}")
        if key == "count":
            if stats[key] != exp[key]:
                raise RuntimeError("result round statistics count mismatch")
        elif abs(float(stats[key]) - exp[key]) > 1e-12:
            raise RuntimeError(f"result round statistics {key} mismatch")
    lp = payload.get("latency_protocol") or {}
    if not (
        lp.get("protocol_id") == PROTOCOL_ID
        and lp.get("primary_metric") == "p95_ms_head_only_5round_mean"
        and lp.get("primary_rounds") == LATENCY_ROUNDS
        and lp.get("rounds_total") == LATENCY_ROUNDS
        and lp.get("rounds_all_retained") is True
        and lp.get("warmup_calls_per_round") == WARMUP_CALLS
        and lp.get("timed_repeats_per_round") == TIMED_REPEATS
        and lp.get("measured_after_checkpoint_save") is bool(save_flag)
        and lp.get("measured_after_checkpoint_load") is bool(load_flag)
        and lp.get("reference_remeasurement") is bool(ref_flag)
        and lp.get("round1_single_round_is_primary") is False
        and lp.get("predeclared_before_formal_run") is True
        and "train mode" in str(lp.get("head_mode", "")).lower()
        and "Dropout 0.10 active" in str(lp.get("head_mode", ""))
        and lp.get("round1_single_round_field") == "p95_ms_head_only_round1_single_round_descriptive_only"
    ):
        raise RuntimeError("result latency protocol mismatch")
    if payload.get("latency_measurement_order") != order_expected:
        raise RuntimeError("result latency measurement order mismatch")


def validate_result_payload(payload: dict, seed: int, variant: str, hidden: int) -> None:
    if payload.get("schema") != RESULT_SCHEMA:
        raise RuntimeError("unexpected multiround result schema")
    if payload.get("seed") != seed or payload.get("variant") != variant or payload.get("hidden_units") != hidden:
        raise RuntimeError("result identity mismatch")
    if payload.get("checkpoint_schema") != CHECKPOINT_SCHEMA:
        raise RuntimeError("result checkpoint schema mismatch")
    validate_data_fields(payload)
    if payload.get("max_per_class") != MAX_PER_CLASS or payload.get("epochs") != EPOCHS or payload.get("batch") != BATCH:
        raise RuntimeError("result training protocol mismatch")
    if payload.get("feature_cache_shared") is not True or payload.get("feature_extraction_passes") != 1:
        raise RuntimeError("result feature-cache protocol mismatch")
    if payload.get("head_parameter_count") != head_parameter_count(hidden):
        raise RuntimeError("result head parameter count mismatch")
    cm = payload.get("confusion")
    row_sums = [sum(row) for row in cm] if isinstance(cm, list) and all(isinstance(row, list) for row in cm) else []
    if row_sums != [EXPECTED_VALIDATION_LABEL_COUNTS[str(c)] for c in range(10)] or sum(row_sums) != EXPECTED_VALIDATION_ROWS:
        raise RuntimeError("result confusion row sums mismatch validation label counts")
    acc, f1 = recompute_metrics_from_confusion(cm)
    if not (0.0 <= float(payload.get("accuracy", -1)) <= 1.0 and 0.0 <= float(payload.get("macro_f1", -1)) <= 1.0):
        raise RuntimeError("result accuracy/F1 out of range")
    if abs(acc - float(payload.get("accuracy", -1))) > 1e-12:
        raise RuntimeError("result accuracy does not recompute from confusion matrix")
    if abs(f1 - float(payload.get("macro_f1", -1))) > 1e-12:
        raise RuntimeError("result macro-F1 does not recompute from confusion matrix")
    validate_round_fields(payload, "head_only_p95_5rounds_measured_after_checkpoint_save_within_the_same_variant", True, False, False)
    if payload.get("head_training_mode_at_latency") != "train":
        raise RuntimeError("result latency was not measured in train mode")
    sha = payload.get("checkpoint_sha256")
    if not isinstance(sha, str) or len(sha) != 64:
        raise RuntimeError("result checkpoint sha malformed")
    if int(payload.get("checkpoint_bytes", 0)) <= 0:
        raise RuntimeError("result checkpoint bytes malformed")


def validate_reference_payload(payload: dict, node: dict) -> None:
    if payload.get("schema") != REFERENCE_SCHEMA:
        raise RuntimeError("unexpected compact96 reference schema")
    if payload.get("variant") != "compact96" or payload.get("hidden_units") != 96 or payload.get("seed") != node["reference_seed"]:
        raise RuntimeError("compact96 reference identity mismatch")
    if payload.get("checkpoint_sha256") != node["reference_checkpoint_sha256"]:
        raise RuntimeError("compact96 reference checkpoint SHA mismatch")
    if payload.get("checkpoint_bytes") != COMPACT96_DECLARED["checkpoint_bytes"]:
        raise RuntimeError("compact96 reference checkpoint bytes mismatch")
    if payload.get("checkpoint_schema") != CHECKPOINT_SCHEMA or payload.get("checkpoint_loaded_strict") is not True:
        raise RuntimeError("compact96 reference checkpoint load verification mismatch")
    if payload.get("checkpoint_state_dict_parameter_count") != head_parameter_count(96):
        raise RuntimeError("compact96 reference parameter count mismatch")
    validate_data_fields(payload)
    if payload.get("feature_cache_shared_with_new_variants") is not True or payload.get("reference_remeasurement_feature_pass_extra") != 0:
        raise RuntimeError("compact96 reference feature-cache protocol mismatch")
    validate_round_fields(payload, "compact96_reference_5rounds_measured_after_loading_checkpoint_before_new_variant_training_using_same_shared_validation_probe", False, True, True)
    if float(payload.get("reference_measurement_seconds", 0)) <= 0:
        raise RuntimeError("compact96 reference measurement time malformed")
    if payload.get("measurement_performed_before_new_variant_training") is not True:
        raise RuntimeError("compact96 reference measurement order flag mismatch")


def collect_speech_artifact_seeds(exclude_dirs=()) -> set:
    used = set()
    artifacts_root = ROOT / "artifacts"
    if not artifacts_root.exists():
        return used
    excludes = [str(p.resolve()) for p in exclude_dirs]
    for path in artifacts_root.rglob("*.json"):
        resolved = str(path.resolve())
        if any(resolved.startswith(ex + "/") or resolved == ex for ex in excludes):
            continue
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
                for key in ("seed349", "seed350", "seed351", "seed352"):
                    if key in item:
                        used.add(int(key.removeprefix("seed")))
                stack.extend(item.values())
            elif isinstance(item, list):
                stack.extend(item)
    return used


def assert_new_seeds_unused() -> list:
    used = sorted(collect_speech_artifact_seeds(exclude_dirs=(ARTIFACT_DIR,)))
    collisions = sorted(set(SEEDS) & set(used))
    if collisions:
        raise SystemExit(f"predeclared new seeds already present in speech artifacts: {collisions}")
    return used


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
    if not COMPACT96_EVIDENCE.exists() or file_sha256(COMPACT96_EVIDENCE) != COMPACT96_EVIDENCE_SHA256:
        raise RuntimeError("compact96 evidence missing or SHA mismatch")
    evidence = json.loads(COMPACT96_EVIDENCE.read_text(encoding="utf-8"))
    if evidence.get("schema") != "hyperreactor.speech-commands.compact96-wave.aggregate/1":
        raise RuntimeError("compact96 evidence schema mismatch")
    if not _close(evidence["mean"]["accuracy"], COMPACT96_DECLARED["mean_accuracy"], 1e-12) or not _close(evidence["mean"]["macro_f1"], COMPACT96_DECLARED["mean_macro_f1"], 1e-12):
        raise RuntimeError("compact96 evidence mean accuracy/F1 mismatch")
    ev_by_resource = {r["resource"]: r for r in evidence.get("runs", [])}
    per_seed = {}
    for node in NODES:
        rid = node["resource"]
        seed = node["reference_seed"]
        ref_dir = ROOT / "artifacts" / node["reference_result_artifact"]
        rj = ref_dir / "result.json"
        pt = ref_dir / "result.pt"
        rr = ref_dir / "runner_result.json"
        if not rj.exists() or not pt.exists() or not rr.exists():
            raise RuntimeError(f"compact96 reference artifacts missing for {rid}")
        payload = json.loads(rj.read_text(encoding="utf-8"))
        runner = json.loads(rr.read_text(encoding="utf-8"))
        if runner.get("seed") != seed or runner.get("resource") != rid:
            raise RuntimeError(f"compact96 runner_result seed/resource mapping mismatch for {rid}")
        actual_bytes = pt.stat().st_size
        actual_sha = file_sha256(pt)
        decl = COMPACT96_DECLARED["per_seed"][rid]
        if actual_bytes != COMPACT96_DECLARED["checkpoint_bytes"] or actual_sha != node["reference_checkpoint_sha256"]:
            raise RuntimeError(f"compact96 reference checkpoint bytes/SHA mismatch for seed{seed}")
        if payload.get("checkpoint_sha256") != actual_sha:
            raise RuntimeError(f"compact96 result.json checkpoint SHA mismatch for seed{seed}")
        if payload.get("train_data_sha256") != EXPECTED_TRAIN_SHA256 or payload.get("validation_data_sha256") != EXPECTED_VALIDATION_SHA256 or payload.get("data_sha256") != EXPECTED_DATA_SHA256:
            raise RuntimeError(f"compact96 reference data hash mismatch for seed{seed}")
        if payload.get("rows_train_used") != EXPECTED_TRAIN_ROWS or payload.get("rows_validation_used") != EXPECTED_VALIDATION_ROWS or payload.get("speaker_overlap_count") != 0:
            raise RuntimeError(f"compact96 reference row/overlap mismatch for seed{seed}")
        if payload.get("classes") != list(range(10)):
            raise RuntimeError(f"compact96 reference classes mismatch for seed{seed}")
        cm = payload.get("confusion")
        row_sums = [sum(row) for row in cm] if isinstance(cm, list) and all(isinstance(row, list) for row in cm) else []
        if row_sums != [EXPECTED_VALIDATION_LABEL_COUNTS[str(c)] for c in range(10)] or sum(row_sums) != EXPECTED_VALIDATION_ROWS:
            raise RuntimeError(f"compact96 reference confusion row sums mismatch for seed{seed}")
        acc, f1 = recompute_metrics_from_confusion(cm)
        if abs(acc - float(payload.get("accuracy", -1))) > 1e-12 or abs(f1 - float(payload.get("macro_f1", -1))) > 1e-12:
            raise RuntimeError(f"compact96 reference accuracy/F1 does not recompute for seed{seed}")
        if not _close(payload["accuracy"], decl["accuracy"], 1e-12) or not _close(payload["macro_f1"], decl["macro_f1"], 1e-12):
            raise RuntimeError(f"compact96 existing accuracy/F1 mismatch declared value for seed{seed}")
        if not _close(payload["p95_ms_head_only_after_frozen_encoder"], decl["historical_reported_p95_ms"], 1e-12):
            raise RuntimeError(f"compact96 historical p95 mismatch either evidence or declared value for seed{seed}")
        evrun = ev_by_resource.get(rid)
        if evrun is None:
            raise RuntimeError(f"compact96 evidence run missing for {rid}")
        if not (_close(evrun["accuracy"], payload["accuracy"], 1e-12) and _close(evrun["macro_f1"], payload["macro_f1"], 1e-12) and _close(evrun["p95_ms_head_only"], payload["p95_ms_head_only_after_frozen_encoder"], 1e-12) and evrun.get("checkpoint_sha256") == actual_sha and int(evrun.get("checkpoint_bytes", -1)) == actual_bytes):
            raise RuntimeError(f"compact96 evidence mismatch existing artifact for seed{seed}")
        per_seed[str(seed)] = {
            "resource": rid,
            "seed": seed,
            "accuracy_existing": payload["accuracy"],
            "macro_f1_existing": payload["macro_f1"],
            "historical_reported_single_round_p95_ms": payload["p95_ms_head_only_after_frozen_encoder"],
            "checkpoint_bytes": actual_bytes,
            "checkpoint_sha256": actual_sha,
            "checkpoint_relative_path": rel_local(pt),
            "result_relative_path": rel_local(rj),
            "runner_result_relative_path": rel_local(rr),
            "data_sha256": payload["data_sha256"],
            "train_data_sha256": payload["train_data_sha256"],
            "validation_data_sha256": payload["validation_data_sha256"],
        }
    mean_acc = sum(x["accuracy_existing"] for x in per_seed.values()) / len(per_seed)
    mean_f1 = sum(x["macro_f1_existing"] for x in per_seed.values()) / len(per_seed)
    hist_by_seed = {f"seed{k}": v["historical_reported_single_round_p95_ms"] for k, v in per_seed.items()}
    hist_mean = sum(hist_by_seed.values()) / len(hist_by_seed)
    if not _close(mean_acc, COMPACT96_DECLARED["mean_accuracy"], 1e-12) or not _close(mean_f1, COMPACT96_DECLARED["mean_macro_f1"], 1e-12):
        raise RuntimeError("compact96 existing 2-seed mean accuracy/F1 mismatch declared values")
    if not _close(hist_mean, COMPACT96_DECLARED["historical_reported_mean_single_round_p95_ms"], 1e-12):
        raise RuntimeError("compact96 historical mean p95 mismatch declared value")
    return {
        "source_evidence_relative_path": COMPACT96_EVIDENCE_REL,
        "source_evidence_sha256": COMPACT96_EVIDENCE_SHA256,
        "source_note": "Existing seeds181/182 accuracy, macro-F1, and checkpoint bytes are reused from existing result.json artifacts and verified from confusion matrices/checkpoint bytes/SHA; latency is remeasured on the same two GPUHub nodes in this wave with the predeclared 5-round protocol.",
        "per_seed": per_seed,
        "existing_accuracy_mean_reused": mean_acc,
        "existing_macro_f1_mean_reused": mean_f1,
        "historical_reported_single_round_p95_ms": {
            "per_seed": hist_by_seed,
            "mean": hist_mean,
            "role": "historical reported values retained for context only; NOT used for this wave's latency threshold; this wave uses its own 5-round remeasurement",
        },
        "checkpoint_bytes_each": COMPACT96_DECLARED["checkpoint_bytes"],
        "checkpoint_sha256_by_seed": {str(n["reference_seed"]): n["reference_checkpoint_sha256"] for n in NODES},
    }


def load_prior_wave_reference():
    if not PRIOR_AGG.exists() or file_sha256(PRIOR_AGG) != PRIOR_AGG_SHA256:
        raise RuntimeError("prior seedrep aggregate missing or SHA mismatch")
    prior = json.loads(PRIOR_AGG.read_text(encoding="utf-8"))
    if prior.get("schema") != "hyperreactor.speech-commands.compact-seedrep-wave.aggregate/1" or prior.get("wave") != PRIOR_WAVE:
        raise RuntimeError("prior seedrep aggregate schema/wave mismatch")
    overall = prior.get("seed_replication_overall") or {}
    if overall.get("passed_variants") != [] or sorted(overall.get("failed_variants", [])) != sorted(VARIANTS):
        raise RuntimeError("prior wave overall status is not failed for all four variants")
    variants = {}
    for variant in VARIANTS:
        vv = prior["variants"][variant]
        sr = vv.get("seed_replication") or {}
        if sr.get("status") != "seed_replication_failed":
            raise RuntimeError(f"prior wave {variant} status mismatch")
        raw_runs = vv.get("new_runs") or []
        if sorted(r["seed"] for r in raw_runs) != [349, 350] or len(raw_runs) != 2:
            raise RuntimeError(f"prior wave {variant} seed set mismatch")
        old_runs = []
        for r in sorted(raw_runs, key=lambda x: x["seed"]):
            ckpt = ROOT.parent / r["checkpoint_relative_path"]
            rj = ROOT.parent / r["result_relative_path"]
            if not ckpt.exists() or not rj.exists():
                raise RuntimeError(f"prior wave {variant} seed{r['seed']} artifacts missing")
            actual_bytes = ckpt.stat().st_size
            actual_sha = file_sha256(ckpt)
            if actual_sha != r["checkpoint_sha256"] or actual_bytes != int(r["checkpoint_bytes"]):
                raise RuntimeError(f"prior wave {variant} seed{r['seed']} checkpoint hash/bytes mismatch")
            old_payload = json.loads(rj.read_text(encoding="utf-8"))
            if old_payload.get("checkpoint_sha256") != actual_sha:
                raise RuntimeError(f"prior wave {variant} seed{r['seed']} result.json checkpoint SHA mismatch")
            if old_payload.get("frozen_feature_validation_sha256") != EXPECTED_VALIDATION_FEATURE_SHA256:
                raise RuntimeError(f"prior wave {variant} seed{r['seed']} feature validation hash mismatch expected GPUHub reference")
            old_runs.append({
                "seed": r["seed"],
                "resource": r["resource"],
                "accuracy": r["accuracy"],
                "macro_f1": r["macro_f1"],
                "p95_ms_primary_single_round": r["p95_ms_head_only_after_frozen_encoder"],
                "p95_ms_sensitivity_rounds": r["p95_ms_head_only_sensitivity_rounds"],
                "p95_ms_sensitivity_5round_mean": r["p95_ms_head_only_sensitivity_mean"],
                "checkpoint_bytes": actual_bytes,
                "checkpoint_sha256": actual_sha,
                "checkpoint_relative_path": r["checkpoint_relative_path"],
                "result_relative_path": r["result_relative_path"],
                "frozen_feature_train_sha256": r["frozen_feature_train_sha256"],
                "frozen_feature_validation_sha256": r["frozen_feature_validation_sha256"],
                "data_sha256": r["data_sha256"],
            })
        old_mean_acc = sum(r["accuracy"] for r in old_runs) / 2
        old_mean_f1 = sum(r["macro_f1"] for r in old_runs) / 2
        old_mean_p95 = sum(r["p95_ms_primary_single_round"] for r in old_runs) / 2
        old_mean_sens = sum(r["p95_ms_sensitivity_5round_mean"] for r in old_runs) / 2
        old_mean_bytes = sum(r["checkpoint_bytes"] for r in old_runs) / 2
        declared = vv.get("mean_new_2seed") or {}
        if not (_close(old_mean_acc, declared.get("accuracy", -1), 1e-12) and _close(old_mean_f1, declared.get("macro_f1", -1), 1e-12) and _close(old_mean_p95, declared.get("p95_ms_head_only_after_frozen_encoder", -1), 1e-12) and _close(old_mean_sens, declared.get("p95_ms_head_only_sensitivity_5round_mean", -1), 1e-12)):
            raise RuntimeError(f"prior wave {variant} mean recomputation mismatch")
        if int(round(old_mean_bytes)) != int(round(declared.get("checkpoint_bytes", -1))):
            raise RuntimeError(f"prior wave {variant} mean bytes mismatch")
        variants[variant] = {
            "old_seeds": [349, 350],
            "old_seed_resources": {str(r["seed"]): r["resource"] for r in old_runs},
            "old_runs": old_runs,
            "old_2seed_mean": {
                "accuracy": old_mean_acc,
                "macro_f1": old_mean_f1,
                "p95_ms_primary_single_round": old_mean_p95,
                "p95_ms_sensitivity_5round_mean": old_mean_sens,
                "checkpoint_bytes": old_mean_bytes,
            },
            "old_round_statistics_by_seed": {
                f"seed{r['seed']}": round_statistics(r["p95_ms_sensitivity_rounds"]) for r in old_runs
            },
            "prior_wave_rule_status": "seed_replication_failed",
            "current_checkpoint_status_unchanged": "diagnostic",
            "note": "Prior wave single-round primary latency failed; its 5-round values were recorded as descriptive sensitivity only. This new wave does not retroactively modify that rule or status. All prior checkpoints are verified unchanged on disk.",
        }
    return {
        "source_aggregate_relative_path": PRIOR_AGG_REL,
        "source_aggregate_sha256": PRIOR_AGG_SHA256,
        "wave": PRIOR_WAVE,
        "old_seeds": [349, 350],
        "old_seed_resources": {"349": "gpuhub-a", "350": "gpuhub-b"},
        "old_rule_status": "seed_replication_failed",
        "old_checkpoints_current_status_unchanged": "diagnostic",
        "old_compact32_48_64_prior_advisory_candidates_status_unchanged": "diagnostic",
        "old_checkpoint_count": 8,
        "old_checkpoints_unchanged_verified": True,
        "note": "Old seeds349/350 remain failed/diagnostic; the six old compact32/48/64 advisory-candidate checkpoints remain downgraded/listed diagnostic; compact96 seeds181/182 remain advisory-candidate. This wave only gives recommendations for its new seeds351/352 checkpoints.",
        "variants": variants,
    }


def validate_seed_outputs(seed: int) -> dict:
    node = next(n for n in NODES if n["seed"] == seed)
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


def validate_seed_reference(seed: int) -> dict:
    node = next(n for n in NODES if n["seed"] == seed)
    path = ARTIFACT_DIR / f"seed{seed}" / "compact96_reference_result.json"
    if not path.exists():
        raise RuntimeError(f"missing compact96 reference result for seed{seed}")
    payload = json.loads(path.read_text(encoding="utf-8"))
    validate_reference_payload(payload, node)
    return payload


def load_existing_run(seed: int, node: dict) -> dict | None:
    local_dir = ARTIFACT_DIR / f"seed{seed}"
    try:
        payloads = validate_seed_outputs(seed)
        ref_payload = validate_seed_reference(seed)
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
        "reference_payload": ref_payload,
    }


def preflight(dry_run: bool, resume: bool):
    # In-memory syntax checks; no bytecode files written.
    compile(SCRIPT.read_text(encoding="utf-8"), SCRIPT.name, "exec")
    compile(RUNNER.read_text(encoding="utf-8"), RUNNER.name, "exec")
    if not EXISTING_HEAD.exists() or file_sha256(EXISTING_HEAD) != EXISTING_HEAD_SHA256:
        raise SystemExit("existing seedrep head script missing or SHA mismatch; old script must remain untouched")
    if not EXISTING_RUNNER.exists() or file_sha256(EXISTING_RUNNER) != EXISTING_RUNNER_SHA256:
        raise SystemExit("existing seedrep runner script missing or SHA mismatch; old script must remain untouched")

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
    prior = load_prior_wave_reference()
    thresholds_pre = {
        "mean_accuracy_min_inclusive": MEAN_ACCURACY_MIN,
        "mean_macro_f1_min_inclusive": MEAN_MACRO_F1_MIN,
        "compact96_latency_multiplier": P95_NOISE_FACTOR,
        "mean_head_p95_ms_max_inclusive_formula": "compact96_this_wave_reference_latency_ms * 1.05",
        "checkpoint_bytes_max_exclusive": CHECKPOINT_BYTES_MAX_EXCLUSIVE,
        "all_four_conditions_required": True,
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
        ref_path = ROOT / "artifacts" / node["reference_result_artifact"] / "result.pt"
        if not ref_path.exists() or file_sha256(ref_path) != node["reference_checkpoint_sha256"]:
            raise SystemExit(f"compact96 checkpoint missing or SHA mismatch for {rid}")
        node_info.append({
            "resource": rid,
            "task_id": tid,
            "seed": node["seed"],
            "reference_seed": node["reference_seed"],
            "reference_checkpoint_sha256": node["reference_checkpoint_sha256"],
            "reference_checkpoint_bytes": COMPACT96_DECLARED["checkpoint_bytes"],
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
        "seeds": list(SEEDS),
        "reference_seeds": list(REFERENCE_SEEDS),
        "epochs": EPOCHS,
        "feature_extraction_batch": BATCH,
        "training_minibatch_split": 64,
        "max_per_class": MAX_PER_CLASS,
        "omp_mkl_threads": CPU_THREADS,
        "latency_rounds": LATENCY_ROUNDS,
        "latency_primary_protocol": "per-seed arithmetic mean of 5 independent post-training train-mode head-only p95 rounds; each round 20 warmup + 200 timed calls, CUDA synchronize, probe dx[:1]; round 1 retained descriptively only",
        "latency_round1_policy": "descriptive comparison/disclosure only; never substituted for primary",
        "compact96_reference_latency_protocol": "same 5 rounds on the same two nodes for existing compact96 seeds181/182 checkpoints; reference latency = equal-weight mean of the two seeds' 5-round means",
        "protocol_motivation": PROTOCOL_MOTIVATION,
        "data_source_mode": "exact_compact96_derived_parquets",
        "data_source_parquets": [DATA_TRAIN_SOURCE.name, DATA_VALIDATION_SOURCE.name],
        "public_source_shard": PUBLIC_VALIDATION_SOURCE.name,
        "public_source_shard_sha256": EXPECTED_SOURCE_SHA256,
        "expected_train_sha256": EXPECTED_TRAIN_SHA256,
        "expected_validation_sha256": EXPECTED_VALIDATION_SHA256,
        "expected_data_sha256": EXPECTED_DATA_SHA256,
        "expected_rows": {"train": EXPECTED_TRAIN_ROWS, "validation": EXPECTED_VALIDATION_ROWS},
        "expected_validation_feature_sha256": EXPECTED_VALIDATION_FEATURE_SHA256,
        "model_files": model_files,
        "model_direct_upload_file_count": len(direct_model_files),
        "model_direct_upload_bytes": sum(p.stat().st_size for p in direct_model_files),
        "compact96_existing_reference": compact96,
        "prior_wave_reference": prior,
        "prior_speech_artifact_seeds": prior_speech_seeds,
        "predeclared_decision_rule": PREDECLARED_DECISION_RULE,
        "predeclared_thresholds": thresholds_pre,
        "head_script": {"relative_path": "model-training-20270101/" + SCRIPT.name, "sha256": file_sha256(SCRIPT), "bytes": SCRIPT.stat().st_size},
        "runner_script": {"relative_path": "model-training-20270101/" + RUNNER.name, "sha256": file_sha256(RUNNER), "bytes": RUNNER.stat().st_size},
        "existing_scripts_unchanged": {
            "head": {"relative_path": "model-training-20270101/" + EXISTING_HEAD.name, "sha256": file_sha256(EXISTING_HEAD), "bytes": EXISTING_HEAD.stat().st_size},
            "runner": {"relative_path": "model-training-20270101/" + EXISTING_RUNNER.name, "sha256": file_sha256(EXISTING_RUNNER), "bytes": EXISTING_RUNNER.stat().st_size},
        },
        "old_checkpoints_unchanged_verified": prior["old_checkpoints_unchanged_verified"],
        "existing_completed_seeds": sorted(existing_valid),
        "remote_scratch_constant": REMOTE_BASE,
    }
    summary_text = json.dumps(summary, ensure_ascii=False, sort_keys=True)
    assert_clean_text(summary_text, cfg, extra=[REMOTE_BASE], allow_tmp=1, label="preflight_summary")
    return {
        "cfg": cfg,
        "summary": summary,
        "thresholds_pre": thresholds_pre,
        "compact96": compact96,
        "prior": prior,
        "existing_valid": existing_valid,
        "queue_status": status,
        "model_files": model_files,
        "model_direct_files": direct_model_files,
    }


def run_node(node: dict, cfg: dict, pre: dict):
    resource = node["resource"]
    task_id = node["task_id"]
    seed = node["seed"]
    ref_seed = node["reference_seed"]
    store = QueueStore(Q)
    local_dir = ARTIFACT_DIR / f"seed{seed}"
    local_dir.mkdir(parents=True, exist_ok=True)
    out = {
        "task_id": task_id,
        "resource": resource,
        "seed": seed,
        "reference_seed": ref_seed,
        "variants": list(VARIANTS),
        "status": "failed",
        "returncode": None,
        "data_source_mode": "exact_compact96_derived_parquets",
        "missing_files": [],
        "remote_cleanup_ok": False,
        "reused_existing_result": False,
        "requeued": False,
        "reference_checkpoint_sha256": node["reference_checkpoint_sha256"],
        "reference_checkpoint_bytes": COMPACT96_DECLARED["checkpoint_bytes"],
        "reference_result_relative_path": f"{ARTIFACT_REL}/seed{seed}/compact96_reference_result.json",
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
            store.requeue(task_id, actor=OWNER, detail="reused terminal GPUHub slot for speech-commands compact16/32/48/64 prospective multi-round wave 20270103")
            out["requeued"] = True
        claim = store.claim_next(OWNER, GROUP, task_id=task_id, lease_us=LEASE_US)
        out["lease_epoch"] = claim["fence_epoch"]
        out["lease_task_id"] = claim["task_id"]
        print(f"[{resource}] lease claimed task={task_id} epoch={claim['fence_epoch']}", flush=True)

        client = connect(resource, cfg)
        remote_root = f"{REMOTE_BASE}/{resource}"
        ref_remote_rel = f"reference/compact96_seed{ref_seed}.pt"
        extra = [remote_root, REMOTE_BASE, task_id]
        prep_cmd = (
            f"rm -rf {remote_root} && mkdir -p {remote_root}/scripts {remote_root}/data {remote_root}/model {remote_root}/reference {remote_root}/out "
            f"&& test -d {remote_root}/out"
        )
        rc_prep, _so_prep, _se_prep = exec_run(client, prep_cmd, timeout=60)
        if rc_prep != 0:
            raise RuntimeError("remote workdir preparation failed")

        t_up = time.perf_counter()
        sftp = client.open_sftp()
        try:
            put_file(sftp, SCRIPT, remote_root + "/scripts/speech_commands_multiround_head.py")
            write_text_sftp(sftp, PROBE_ENV_SCRIPT, remote_root + "/scripts/probe_env.py")
            put_file(sftp, DATA_TRAIN_SOURCE, remote_root + "/data/train.parquet")
            put_file(sftp, DATA_VALIDATION_SOURCE, remote_root + "/data/validation.parquet")
            ref_local = ROOT / "artifacts" / node["reference_result_artifact"] / "result.pt"
            put_file(sftp, ref_local, remote_root + "/" + ref_remote_rel)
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
        out["uploaded_reference_checkpoint_bytes"] = ref_local.stat().st_size
        print(f"[{resource}] inputs uploaded in {out['upload_seconds']:.1f}s (model_files={model_file_count}, model_bytes={model_file_bytes})", flush=True)

        required_remote = {
            "scripts/speech_commands_multiround_head.py": file_sha256(SCRIPT),
            "data/train.parquet": EXPECTED_TRAIN_SHA256,
            "data/validation.parquet": EXPECTED_VALIDATION_SHA256,
            ref_remote_rel: node["reference_checkpoint_sha256"],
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
        out["reference_checkpoint_remote_sha256_verified"] = True
        print(f"[{resource}] remote script/data/model/reference hashes verified", flush=True)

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
            "CUDA_VISIBLE_DEVICES=0 python3 -u scripts/speech_commands_multiround_head.py "
            "--model model --train-parquet data/train.parquet --validation-parquet data/validation.parquet "
            f"--device cuda:0 --seed {seed} --epochs {EPOCHS} --batch {BATCH} --max-per-class {MAX_PER_CLASS} "
            f"--labels {LABELS} --hiddens {HIDDENS} --latency-rounds {LATENCY_ROUNDS} --out-dir out "
            f"--compact96-checkpoint {ref_remote_rel} --compact96-seed {ref_seed} "
            f"--compact96-expected-sha256 {node['reference_checkpoint_sha256']} --compact96-expected-bytes {COMPACT96_DECLARED['checkpoint_bytes']}"
        )
        t_train = time.perf_counter()
        rc, so, se = exec_run(client, train_cmd, timeout=3600)
        out["returncode"] = rc
        out["train_wall_seconds"] = time.perf_counter() - t_train
        out["stdout_bytes"] = len(so.encode("utf-8", "replace"))
        out["stdout_sha256"] = hashlib.sha256(so.encode("utf-8", "replace")).hexdigest()
        out["stdout_tail"] = sanitize(so[-4000:], cfg, extra)
        out["stderr_bytes"] = len(se.encode("utf-8", "replace"))
        out["stderr_sha256"] = hashlib.sha256(se.encode("utf-8", "replace")).hexdigest()
        out["stderr_tail"] = sanitize(se[-4000:], cfg, extra)
        if se:
            clean_se = sanitize(se, cfg, extra)
            assert_clean_text(clean_se, cfg, extra=[REMOTE_BASE], allow_tmp=0, label="remote_train_stderr")
            (local_dir / "remote_train.stderr.log").write_text(clean_se, encoding="utf-8", newline="\n")
        print(f"[{resource}] training rc={rc} wall={out['train_wall_seconds']:.1f}s stderr_bytes={out['stderr_bytes']}", flush=True)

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
            ref_dst = local_dir / "compact96_reference_result.json"
            try:
                sftp.get(remote_root + "/out/reference_result.json", str(ref_dst))
            except IOError:
                missing.append("compact96_reference_result.json")
                try:
                    ref_dst.unlink()
                except OSError:
                    pass
        finally:
            sftp.close()
        out["missing_files"] = missing
        if rc == 0 and not missing:
            try:
                validate_seed_outputs(seed)
                validate_seed_reference(seed)
            except Exception as exc:
                out["validation_error"] = sanitize(str(exc), cfg, extra)[:500]
                out["status"] = "failed"
                print(f"[{resource}] local result validation failed: {out['validation_error']}", flush=True)
            else:
                out["status"] = "done"
                print(f"[{resource}] all results downloaded and validated (including compact96 reference)", flush=True)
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
            (local_dir / "runner_result.json").write_text(text, encoding="utf-8", newline="\n")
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
                    "pgrep -f '[s]peech_commands_multiround_head.py' | wc -l"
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
        info = {"base_absent": False, "residual_training_process_count": None, "attempts": 0}
        for attempt in (1, 2):
            info["attempts"] = attempt
            client = None
            try:
                client = connect(rid, cfg)
                cmd = (
                    f"if [ -e {REMOTE_BASE} ]; then echo BASE_PRESENT; else echo BASE_ABSENT; fi; "
                    "pgrep -f '[s]peech_commands_multiround_head.py' | wc -l"
                )
                rc, so, _se = exec_run(client, cmd, timeout=60)
                lines = [x.strip() for x in so.splitlines() if x.strip()]
                absent = "BASE_ABSENT" in lines and "BASE_PRESENT" not in lines
                residual = None
                for line in reversed(lines):
                    if line.isdigit():
                        residual = int(line)
                        break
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


def evaluate_variant(mean_acc, mean_f1, mean_p95, bytes_list, thresholds, scope: str) -> dict:
    checks = {
        "mean_accuracy_ge_compact96_mean_minus_0.005": bool(mean_acc >= thresholds["mean_accuracy_min_inclusive"]),
        "mean_macro_f1_ge_compact96_mean_minus_0.005": bool(mean_f1 >= thresholds["mean_macro_f1_min_inclusive"]),
        "mean_5round_p95_le_compact96_this_wave_reference_times_1.05": bool(mean_p95 <= thresholds["mean_head_p95_ms_max_inclusive"]),
        "all_new_checkpoint_bytes_lt_308361": bool(all(int(b) < thresholds["checkpoint_bytes_max_exclusive"] for b in bytes_list)),
    }
    margins = {
        "mean_accuracy_minus_threshold": mean_acc - thresholds["mean_accuracy_min_inclusive"],
        "mean_macro_f1_minus_threshold": mean_f1 - thresholds["mean_macro_f1_min_inclusive"],
        "mean_5round_p95_ms_headroom_ms": thresholds["mean_head_p95_ms_max_inclusive"] - mean_p95,
        "min_checkpoint_bytes_below_max_exclusive": min(thresholds["checkpoint_bytes_max_exclusive"] - int(b) for b in bytes_list),
        "max_new_checkpoint_bytes": max(int(b) for b in bytes_list),
        "mean_new_checkpoint_bytes": sum(int(b) for b in bytes_list) / len(bytes_list),
    }
    passed = all(checks.values())
    return {
        "scope": scope,
        "checks": checks,
        "margins": margins,
        "all_four_conditions_passed": bool(passed),
        "status": "multi_round_footprint_advisory_candidate" if passed else "multi_round_footprint_diagnostic",
        "suggested_new_checkpoint_label": "advisory-candidate" if passed else "diagnostic",
        "rule_status_passed_string": "multi_round_footprint_advisory_candidate",
        "rule_status_failed_string": "multi_round_footprint_diagnostic",
        "note": "All four conditions are required and evaluated per variant independently; this is a recommendation for this wave's new checkpoints only.",
    }


def delta_vs_reference(acc, f1, p95, mean_bytes, ref) -> dict:
    return {
        "accuracy": acc - ref["accuracy"],
        "macro_f1": f1 - ref["macro_f1"],
        "p95_ms_head_only_5round_mean": p95 - ref["latency_ms"],
        "p95_ratio_vs_compact96_this_wave_reference": p95 / ref["latency_ms"],
        "checkpoint_bytes": mean_bytes - ref["checkpoint_bytes"],
        "checkpoint_bytes_reduction_fraction_from_compact96": (ref["checkpoint_bytes"] - mean_bytes) / ref["checkpoint_bytes"],
        "compact96_reference_values_used": {
            "accuracy": ref["accuracy"],
            "macro_f1": ref["macro_f1"],
            "latency_ms_this_wave_5round_reference": ref["latency_ms"],
            "checkpoint_bytes": ref["checkpoint_bytes"],
        },
    }


def build_compact96_reference_measurements(pre: dict, ref_by_node: dict) -> dict:
    existing = pre["compact96"]
    per_seed = {}
    for node in NODES:
        ref_seed = node["reference_seed"]
        new_seed = node["seed"]
        ref = ref_by_node[ref_seed]
        old = existing["per_seed"][str(ref_seed)]
        if old["resource"] != node["resource"]:
            raise RuntimeError("compact96 reference resource mapping mismatch")
        if ref["checkpoint_sha256"] != old["checkpoint_sha256"] or ref["checkpoint_bytes"] != old["checkpoint_bytes"]:
            raise RuntimeError("compact96 reference checkpoint identity mismatch against existing artifact")
        rounds = list(ref["p95_ms_head_only_rounds"])
        stats = round_statistics(rounds)
        if abs(stats["mean"] - float(ref["p95_ms_head_only_5round_mean"])) > 1e-12:
            raise RuntimeError("compact96 reference 5-round mean recomputation mismatch")
        per_seed[f"seed{ref_seed}"] = {
            "seed": ref_seed,
            "resource": node["resource"],
            "remeasured_on_new_seed_node": new_seed,
            "variant": "compact96",
            "hidden_units": 96,
            "checkpoint_bytes": ref["checkpoint_bytes"],
            "checkpoint_sha256": ref["checkpoint_sha256"],
            "checkpoint_loaded_strict": True,
            "checkpoint_state_dict_parameter_count": ref["checkpoint_state_dict_parameter_count"],
            "accuracy_existing_reused": old["accuracy_existing"],
            "macro_f1_existing_reused": old["macro_f1_existing"],
            "historical_reported_single_round_p95_ms": old["historical_reported_single_round_p95_ms"],
            "p95_ms_head_only_rounds": rounds,
            "p95_ms_head_only_rounds_count": len(rounds),
            "p95_ms_head_only_5round_mean": stats["mean"],
            "round_statistics": stats,
            "p95_ms_head_only_round1_single_round_descriptive_only": rounds[0],
            "round1_is_primary": False,
            "frozen_feature_validation_sha256": ref["frozen_feature_validation_sha256"],
            "reference_measurement_seconds": ref["reference_measurement_seconds"],
            "reference_result_relative_path": f"{ARTIFACT_REL}/seed{new_seed}/compact96_reference_result.json",
            "existing_result_relative_path": old["result_relative_path"],
            "existing_checkpoint_relative_path": old["checkpoint_relative_path"],
            "existing_runner_result_relative_path": old["runner_result_relative_path"],
            "role": "this-wave remeasured compact96 latency reference; existing accuracy/macro-F1/bytes reused and verified",
        }
    seed_means = [per_seed[f"seed{s}"]["p95_ms_head_only_5round_mean"] for s in REFERENCE_SEEDS]
    reference_latency = sum(seed_means) / len(seed_means)
    all_rounds = []
    for s in REFERENCE_SEEDS:
        all_rounds.extend(per_seed[f"seed{s}"]["p95_ms_head_only_rounds"])
    pooled_stats = round_statistics(all_rounds)
    if abs(pooled_stats["mean"] - reference_latency) > 1e-12:
        raise RuntimeError("compact96 pooled round mean mismatch equal-weight reference latency")
    if abs(sum(per_seed[k]["accuracy_existing_reused"] for k in per_seed) / 2 - existing["existing_accuracy_mean_reused"]) > 1e-12:
        raise RuntimeError("compact96 per-seed accuracy mean mismatch")
    if abs(sum(per_seed[k]["macro_f1_existing_reused"] for k in per_seed) / 2 - existing["existing_macro_f1_mean_reused"]) > 1e-12:
        raise RuntimeError("compact96 per-seed macro-F1 mean mismatch")
    return {
        "schema": "hyperreactor.speech-commands.compact96-reference-measurements/1",
        "reference_variant": "compact96",
        "reference_seeds": list(REFERENCE_SEEDS),
        "source_note": existing["source_note"],
        "source_evidence_relative_path": existing["source_evidence_relative_path"],
        "source_evidence_sha256": existing["source_evidence_sha256"],
        "accuracy_reference_existing_reused": {
            "value": existing["existing_accuracy_mean_reused"],
            "definition": "equal-weight arithmetic mean of existing seeds181/182 accuracies",
            "per_seed": {f"seed{k}": per_seed[f"seed{k}"]["accuracy_existing_reused"] for k in REFERENCE_SEEDS},
        },
        "macro_f1_reference_existing_reused": {
            "value": existing["existing_macro_f1_mean_reused"],
            "definition": "equal-weight arithmetic mean of existing seeds181/182 macro-F1 values",
            "per_seed": {f"seed{k}": per_seed[f"seed{k}"]["macro_f1_existing_reused"] for k in REFERENCE_SEEDS},
        },
        "checkpoint_bytes_reference": {
            "per_seed": {f"seed{k}": per_seed[f"seed{k}"]["checkpoint_bytes"] for k in REFERENCE_SEEDS},
            "exclusive_limit_for_new_checkpoints": COMPACT96_DECLARED["checkpoint_bytes"],
            "note": "each new checkpoint's serialized result.pt bytes must be strictly below 308361",
        },
        "historical_reported_single_round_p95_ms": existing["historical_reported_single_round_p95_ms"],
        "this_wave_measurements": {
            "measurement_order": "compact96 reference remeasurement ran first on each node after shared validation feature extraction and before new-variant training; reference latency is from this wave, not historical p95",
            "latency_protocol": "same 5 rounds x (20 warmup + 200 timed calls) with CUDA synchronize, probe dx[:1], post-training train mode (Dropout 0.10 active), same measure_p95_ms function and same shared feature cache as new variants",
            "per_seed": per_seed,
            "reference_latency_ms": reference_latency,
            "reference_latency_definition": "equal-weight arithmetic mean of the two seeds' 5-round arithmetic mean p95 values",
            "reference_latency_multiplier": P95_NOISE_FACTOR,
            "latency_threshold_ms": reference_latency * P95_NOISE_FACTOR,
            "pooled_all_seed_rounds_descriptive": {
                "rounds": all_rounds,
                "statistics": pooled_stats,
                "note": "descriptive only; primary reference is the equal-weight mean of the two seeds' 5-round means",
            },
            "all_rounds_retained": True,
        },
    }


def build_aggregate(cleanup_info: dict, pre: dict):
    runs_by_variant = {v: [] for v in VARIANTS}
    ref_by_node = {}
    payloads_by_seed = {}
    for node in NODES:
        seed = node["seed"]
        payloads = validate_seed_outputs(seed)
        ref = validate_seed_reference(seed)
        payloads_by_seed[seed] = payloads
        ref_by_node[node["reference_seed"]] = ref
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
                "p95_ms_head_only_5round_mean": d["p95_ms_head_only_5round_mean"],
                "p95_ms_head_only_rounds": d["p95_ms_head_only_rounds"],
                "p95_ms_head_only_rounds_count": d["p95_ms_head_only_rounds_count"],
                "p95_ms_head_only_round_statistics": d["p95_ms_head_only_round_statistics"],
                "p95_ms_head_only_round1_single_round_descriptive_only": d["p95_ms_head_only_round1_single_round_descriptive_only"],
                "checkpoint_bytes": actual_bytes,
                "checkpoint_sha256": actual_sha,
                "checkpoint_schema": d["checkpoint_schema"],
                "checkpoint_relative_path": f"{ARTIFACT_REL}/seed{seed}/{variant}/result.pt",
                "result_relative_path": f"{ARTIFACT_REL}/seed{seed}/{variant}/result.json",
                "train_seconds": d["train_seconds"],
                "shared_feature_pipeline_seconds": d["shared_feature_pipeline_seconds"],
                "reference_measurement_seconds": d["reference_measurement_seconds"],
                "total_variant_pipeline_seconds": d["total_variant_pipeline_seconds"],
                "latency_measurement_seconds": d["latency_measurement_seconds"],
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
                "head_training_mode_at_latency": d["head_training_mode_at_latency"],
                "reference_remeasured_before_this_variant": d["reference_remeasured_before_this_variant"],
                "warning": d["warning"],
                "source_shard_train": d.get("source_shard_train"),
                "source_shard_validation": d.get("source_shard_validation"),
            })

    for seed in SEEDS:
        reference = next(r for r in runs_by_variant["compact16"] if r["seed"] == seed)
        for variant in VARIANTS:
            other = next(r for r in runs_by_variant[variant] if r["seed"] == seed)
            if other["data_sha256"] != reference["data_sha256"] or other["frozen_feature_train_sha256"] != reference["frozen_feature_train_sha256"] or other["frozen_feature_validation_sha256"] != reference["frozen_feature_validation_sha256"]:
                raise RuntimeError(f"shared data/feature mismatch between variants for seed{seed}")
    feature_consistency = {}
    for variant in VARIANTS:
        runs = runs_by_variant[variant]
        if len(runs) != 2 or sorted(r["seed"] for r in runs) != list(SEEDS):
            raise RuntimeError(f"expected two runs seeds351/352 for {variant}")
        if runs[0]["data_sha256"] != runs[1]["data_sha256"] or runs[0]["frozen_feature_validation_sha256"] != runs[1]["frozen_feature_validation_sha256"]:
            raise RuntimeError(f"shared data/validation-feature mismatch across seeds for {variant}")
        if runs[0]["frozen_feature_validation_sha256"] != EXPECTED_VALIDATION_FEATURE_SHA256:
            raise RuntimeError(f"new validation feature hash mismatch expected GPUHub reference for {variant}")
        feature_consistency[variant] = {
            "validation_feature_sha256": runs[0]["frozen_feature_validation_sha256"],
            "validation_feature_identical_across_new_seeds": True,
            "matches_predeclared_gpuhub_reference": True,
            "train_feature_sha256_by_seed": {str(r["seed"]): r["frozen_feature_train_sha256"] for r in runs},
            "train_feature_identical_within_seed_across_variants": True,
            "train_feature_differs_across_seeds_note": "sample_train shuffles all retained training rows with the run seed, so the ordered train feature tensor hash changes across seeds; validation rows are not shuffled, so validation features are identical across seeds/variants and match the predeclared GPUHub batch-16 reference hash.",
        }
    validation_hashes = {fc["validation_feature_sha256"] for fc in feature_consistency.values()}
    if validation_hashes != {EXPECTED_VALIDATION_FEATURE_SHA256}:
        raise RuntimeError("validation feature hash differs across variants or from predeclared reference")
    for ref_seed, ref in ref_by_node.items():
        if ref["frozen_feature_validation_sha256"] != EXPECTED_VALIDATION_FEATURE_SHA256:
            raise RuntimeError(f"compact96 reference validation feature hash mismatch for seed{ref_seed}")

    compact96_ref_meas = build_compact96_reference_measurements(pre, ref_by_node)
    reference_latency = compact96_ref_meas["this_wave_measurements"]["reference_latency_ms"]
    thresholds = {
        "mean_accuracy_min_inclusive": MEAN_ACCURACY_MIN,
        "mean_macro_f1_min_inclusive": MEAN_MACRO_F1_MIN,
        "compact96_reference_latency_ms_this_wave": reference_latency,
        "compact96_reference_latency_multiplier": P95_NOISE_FACTOR,
        "mean_head_p95_ms_max_inclusive": reference_latency * P95_NOISE_FACTOR,
        "checkpoint_bytes_max_exclusive": CHECKPOINT_BYTES_MAX_EXCLUSIVE,
        "all_four_conditions_required": True,
        "threshold_definitions": {
            "mean_accuracy_min_inclusive": "compact96 existing mean accuracy 0.9690553745928339 - 0.005",
            "mean_macro_f1_min_inclusive": "compact96 existing mean macro-F1 0.9697768642388198 - 0.005",
            "mean_head_p95_ms_max_inclusive": "compact96 this-wave reference latency * 1.05",
            "checkpoint_bytes_max_exclusive": "compact96 checkpoint bytes 308361; every new checkpoint must be strictly less",
        },
    }
    resolved_rule = dict(PREDECLARED_DECISION_RULE)
    resolved_rule["resolved_thresholds"] = thresholds

    variants = {}
    new_vs_old_summary = {}
    decision_summary = {}
    for variant in VARIANTS:
        runs_new = sorted(runs_by_variant[variant], key=lambda x: x["seed"])
        if [r["seed"] for r in runs_new] != list(SEEDS):
            raise RuntimeError(f"new runs seed set mismatch for {variant}")
        mean_acc = sum(r["accuracy"] for r in runs_new) / len(runs_new)
        mean_f1 = sum(r["macro_f1"] for r in runs_new) / len(runs_new)
        mean_p95 = sum(r["p95_ms_head_only_5round_mean"] for r in runs_new) / len(runs_new)
        mean_round1 = sum(r["p95_ms_head_only_round1_single_round_descriptive_only"] for r in runs_new) / len(runs_new)
        mean_bytes = sum(r["checkpoint_bytes"] for r in runs_new) / len(runs_new)
        bytes_list = [r["checkpoint_bytes"] for r in runs_new]
        mean_obj = {
            "seeds": list(SEEDS),
            "accuracy": mean_acc,
            "macro_f1": mean_f1,
            "p95_ms_head_only_5round_mean": mean_p95,
            "p95_ms_head_only_round1_single_round_descriptive_only_two_seed_mean": mean_round1,
            "checkpoint_bytes": mean_bytes,
            "checkpoint_bytes_per_seed": {str(r["seed"]): r["checkpoint_bytes"] for r in runs_new},
            "checkpoint_sha256": [r["checkpoint_sha256"] for r in runs_new],
            "train_seconds": sum(r["train_seconds"] for r in runs_new) / len(runs_new),
            "shared_feature_pipeline_seconds": sum(r["shared_feature_pipeline_seconds"] for r in runs_new) / len(runs_new),
            "accuracy_definition": "arithmetic mean over new seeds351 and 352 (equal weight)",
            "macro_f1_definition": "arithmetic mean over new seeds351 and 352 (equal weight)",
            "p95_definition": "primary latency: arithmetic mean over new seeds351/352 of each seed's arithmetic mean of all 5 post-training train-mode head-only p95 rounds; no round exclusions",
            "p95_round1_descriptive_definition": "descriptive only: arithmetic mean over seeds351/352 of each seed's first single-round p95; never used in decision",
            "range_stats": {
                "accuracy": metric_stats([r["accuracy"] for r in runs_new]),
                "macro_f1": metric_stats([r["macro_f1"] for r in runs_new]),
                "p95_ms_head_only_5round_mean": metric_stats([r["p95_ms_head_only_5round_mean"] for r in runs_new]),
                "checkpoint_bytes": metric_stats([r["checkpoint_bytes"] for r in runs_new]),
            },
        }
        decision = evaluate_variant(mean_acc, mean_f1, mean_p95, bytes_list, thresholds, "new seeds351/352 two-seed mean (new checkpoints only)")
        ref_obj = {
            "accuracy": COMPACT96_DECLARED["mean_accuracy"],
            "macro_f1": COMPACT96_DECLARED["mean_macro_f1"],
            "latency_ms": reference_latency,
            "checkpoint_bytes": COMPACT96_DECLARED["checkpoint_bytes"],
        }
        delta = delta_vs_reference(mean_acc, mean_f1, mean_p95, mean_bytes, ref_obj)
        per_seed_rounds = {}
        pooled_rounds = []
        for r in runs_new:
            rounds = list(r["p95_ms_head_only_rounds"])
            stats = round_statistics(rounds)
            if abs(stats["mean"] - r["p95_ms_head_only_5round_mean"]) > 1e-12:
                raise RuntimeError(f"round mean recomputation mismatch {variant}/seed{r['seed']}")
            per_seed_rounds[f"seed{r['seed']}"] = {
                "resource": r["resource"],
                "rounds": rounds,
                "rounds_count": len(rounds),
                "mean_p95_ms": stats["mean"],
                "std_dev_sample_ms": stats["std_dev_sample"],
                "std_dev_population_ms": stats["std_dev_population"],
                "min_ms": stats["min"],
                "max_ms": stats["max"],
                "range_ms": stats["range"],
                "statistics": stats,
                "round1_single_round_descriptive_only_ms": rounds[0],
                "round1_is_primary": False,
            }
            pooled_rounds.extend(rounds)
        pooled_stats = round_statistics(pooled_rounds)
        round_summary = {
            "primary_latency_metric": "p95_ms_head_only_5round_mean",
            "primary_rule": "per-seed arithmetic mean of all 5 retained rounds; variant 2-seed primary = equal-weight mean of per-seed 5-round means",
            "per_seed": per_seed_rounds,
            "pooled_all_seed_rounds_descriptive_only": {
                "rounds": pooled_rounds,
                "statistics": pooled_stats,
                "note": "10 values (5 rounds x 2 seeds) for descriptive distribution only; the primary is still the equal-weight 2-seed mean of per-seed 5-round means",
            },
            "across_seed_5round_means_descriptive": metric_stats([r["p95_ms_head_only_5round_mean"] for r in runs_new]),
            "all_rounds_retained": True,
            "descriptive_only_note": "means, sample/population standard deviations, min/max/range are descriptive; the primary decision uses only the 5-round mean latency",
        }
        single_round_ratio = mean_round1 / reference_latency
        single_round_meets = bool(mean_round1 <= thresholds["mean_head_p95_ms_max_inclusive"])
        primary_ratio = mean_p95 / reference_latency
        primary_meets = bool(mean_p95 <= thresholds["mean_head_p95_ms_max_inclusive"])
        sensitivity = {
            "primary_5round_mean": {
                "used_in_decision": True,
                "two_seed_mean_p95_ms": mean_p95,
                "ratio_vs_compact96_this_wave_reference": primary_ratio,
                "meets_latency_threshold": primary_meets,
                "latency_threshold_ms": thresholds["mean_head_p95_ms_max_inclusive"],
                "per_seed_5round_mean_p95_ms": {str(r["seed"]): r["p95_ms_head_only_5round_mean"] for r in runs_new},
                "definition": "predeclared primary latency: equal-weight 2-seed mean of each seed's arithmetic mean of all 5 rounds",
            },
            "round1_single_round_descriptive_only": {
                "used_in_decision": False,
                "two_seed_mean_p95_ms": mean_round1,
                "ratio_vs_compact96_this_wave_reference": single_round_ratio,
                "meets_latency_threshold_descriptive_only": single_round_meets,
                "per_seed_round1_p95_ms": {str(r["seed"]): r["p95_ms_head_only_round1_single_round_descriptive_only"] for r in runs_new},
                "definition": "arithmetic mean over seeds of the first single-round p95; disclosed as descriptive only; never substituted for the 5-round mean primary",
                "note": "This single-round value is not used to decide status; the primary decision uses the 5-round mean above.",
            },
            "round_statistics": round_summary,
            "old_wave_5round_sensitivity_context": {
                "old_seeds": [349, 350],
                "old_5round_sensitivity_mean_p95_ms": pre["prior"]["variants"][variant]["old_2seed_mean"]["p95_ms_sensitivity_5round_mean"],
                "note": "retained old-wave descriptive sensitivity only; old rule failed and old status remains diagnostic",
            },
            "descriptive_only_note": "All means, standard deviations, ranges, round1 values, and old-wave comparisons are descriptive. The predeclared decision uses only the primary 5-round mean latency and the other three fixed conditions.",
        }
        old = pre["prior"]["variants"][variant]
        old_mean = old["old_2seed_mean"]
        old_comparison = {
            "old_wave_seeds": [349, 350],
            "old_wave_seed_resources": old["old_seed_resources"],
            "old_wave_source_aggregate_relative_path": PRIOR_AGG_REL,
            "old_wave_source_aggregate_sha256": PRIOR_AGG_SHA256,
            "old_wave_rule_status": "seed_replication_failed",
            "old_checkpoints_current_status_unchanged": "diagnostic",
            "old_2seed_mean": old_mean,
            "new_2seed_mean": {
                "accuracy": mean_acc,
                "macro_f1": mean_f1,
                "p95_ms_head_only_5round_mean": mean_p95,
                "p95_ms_head_only_round1_single_round_descriptive_only_two_seed_mean": mean_round1,
                "checkpoint_bytes": mean_bytes,
            },
            "delta_new_minus_old": {
                "accuracy": mean_acc - old_mean["accuracy"],
                "macro_f1": mean_f1 - old_mean["macro_f1"],
                "p95_ms_5round_mean_minus_old_5round_sensitivity_mean": mean_p95 - old_mean["p95_ms_sensitivity_5round_mean"],
                "p95_ms_5round_ratio_vs_old_5round_sensitivity_mean": mean_p95 / old_mean["p95_ms_sensitivity_5round_mean"],
                "p95_ms_round1_descriptive_minus_old_single_round_primary": mean_round1 - old_mean["p95_ms_primary_single_round"],
                "checkpoint_bytes": mean_bytes - old_mean["checkpoint_bytes"],
            },
            "latency_protocol_comparison_note": "Old wave primary p95 was a single round; old 5-round values were descriptive sensitivity only. The like-for-like 5-round comparison here is the new primary 5-round mean vs old 5-round sensitivity mean (descriptive only). Old rule remains failed and old checkpoints remain diagnostic.",
            "old_runs": old["old_runs"],
            "old_round_statistics_by_seed": old["old_round_statistics_by_seed"],
        }
        prior_status_unchanged = {
            "old_seeds349_350": {"seeds": [349, 350], "prior_wave_rule_status": "seed_replication_failed", "current_status_unchanged": "diagnostic"},
            "old_compact32_48_64_checkpoints": {"count": 6, "current_status_unchanged": "diagnostic"},
            "compact96_seeds181_182": {"current_status_unchanged": "advisory-candidate"},
            "note": "This wave changes no prior checkpoint status and does not retroactively alter the old A+B rule.",
        }
        recommendation = {
            "suggested_status_for_this_wave_new_checkpoints": decision["status"],
            "suggested_new_checkpoint_label": decision["suggested_new_checkpoint_label"],
            "scope": "recommendation only for the four new checkpoints (seeds351/352) of this variant from this wave",
            "self_applied_status_change": False,
            "prior_checkpoint_status_changes": False,
            "note": "Recommendations only; the lead performs review/publication. Old seeds349/350 remain failed/diagnostic; compact32/48/64 old checkpoints remain diagnostic; compact96 remains advisory-candidate.",
        }
        per_seed_new = {
            f"seed{r['seed']}": {
                "resource": r["resource"],
                "accuracy": r["accuracy"],
                "macro_f1": r["macro_f1"],
                "p95_ms_head_only_5round_mean": r["p95_ms_head_only_5round_mean"],
                "p95_ms_head_only_rounds": r["p95_ms_head_only_rounds"],
                "p95_ms_head_only_round1_single_round_descriptive_only": r["p95_ms_head_only_round1_single_round_descriptive_only"],
                "checkpoint_bytes": r["checkpoint_bytes"],
                "checkpoint_sha256": r["checkpoint_sha256"],
                "checkpoint_relative_path": r["checkpoint_relative_path"],
                "result_relative_path": r["result_relative_path"],
            }
            for r in runs_new
        }
        variants[variant] = {
            "hidden_units": int(variant.removeprefix("compact")),
            "new_seeds": list(SEEDS),
            "old_seeds": [349, 350],
            "new_runs": runs_new,
            "per_seed_new": per_seed_new,
            "mean": mean_obj,
            "mean_new_2seed": mean_obj,
            "decision": decision,
            "delta_vs_compact96_this_wave_reference": delta,
            "sensitivity": sensitivity,
            "round_statistics": round_summary,
            "old_seeds_349_350_comparison": old_comparison,
            "prior_status_unchanged": prior_status_unchanged,
            "recommendation": recommendation,
        }
        decision_summary[variant] = {
            "mean": {
                "accuracy": mean_acc,
                "macro_f1": mean_f1,
                "p95_ms_head_only_5round_mean": mean_p95,
                "p95_ms_head_only_round1_descriptive_only": mean_round1,
                "checkpoint_bytes": mean_bytes,
            },
            "p95_ratio_vs_compact96_this_wave_reference": primary_ratio,
            "decision_status": decision["status"],
            "suggested_new_checkpoint_label": decision["suggested_new_checkpoint_label"],
            "checks": decision["checks"],
        }
        new_vs_old_summary[variant] = {
            "old_2seed_mean": old_mean,
            "new_2seed_mean": old_comparison["new_2seed_mean"],
            "delta_new_minus_old": old_comparison["delta_new_minus_old"],
            "old_wave_rule_status": "seed_replication_failed",
            "old_checkpoints_current_status_unchanged": "diagnostic",
            "new_decision_status": decision["status"],
        }

    queue_before = queue_snapshot(pre["queue_status"])
    queue_status = QueueStore(Q).status()
    queue_after = {
        "leases": len(queue_status["leases"]),
        "leases_empty": len(queue_status["leases"]) == 0,
        "plan_revision": queue_status["plan"]["revision"],
        "digest": queue_status["digest"],
        "tasks": {n["task_id"]: next(x["state"] for x in queue_status["plan"]["tasks"] if x["id"] == n["task_id"]) for n in NODES},
    }
    if queue_after["leases"] != 0 or any(state != "done" for state in queue_after["tasks"].values()):
        raise RuntimeError(f"queue not clean/done after wave: {queue_after}")
    resources = {r["id"]: r for r in queue_status["plan"]["resources"]}
    queue_after["resources"] = {rid: {"state": resources[rid].get("state"), "capacity": resources[rid].get("capacity"), "architecture": resources[rid].get("architecture")} for rid in ("gpuhub-a", "gpuhub-b")}
    queue_after["all_slots_done"] = True

    runner_results = []
    all_runs_clean = True
    device_envs = {}
    for node in NODES:
        seed = node["seed"]
        rr = ARTIFACT_DIR / f"seed{seed}" / "runner_result.json"
        if not rr.exists():
            raise RuntimeError(f"runner_result.json missing for seed{seed}")
        r = json.loads(rr.read_text(encoding="utf-8"))
        if r.get("seed") != seed or r.get("resource") != node["resource"] or r.get("status") != "done" or not r.get("remote_cleanup_ok") or r.get("returncode") != 0:
            raise RuntimeError(f"runner_result.json invalid for seed{seed}")
        if r.get("reference_seed") != node["reference_seed"] or r.get("reference_checkpoint_sha256") != node["reference_checkpoint_sha256"]:
            raise RuntimeError(f"runner_result.json reference metadata invalid for seed{seed}")
        if "stderr_bytes" not in r or "stderr_sha256" not in r or "stderr_tail" not in r:
            raise RuntimeError(f"runner_result.json stderr record missing for seed{seed}")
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
            "reference_checkpoint_remote_sha256_verified": bool(r.get("reference_checkpoint_remote_sha256_verified")),
            "reference_checkpoint_sha256": r.get("reference_checkpoint_sha256"),
            "reference_checkpoint_bytes": r.get("reference_checkpoint_bytes"),
            "reference_result_relative_path": r.get("reference_result_relative_path"),
            "stdout_bytes": r.get("stdout_bytes"),
            "stdout_sha256": r.get("stdout_sha256"),
            "stderr_bytes": r.get("stderr_bytes"),
            "stderr_sha256": r.get("stderr_sha256"),
            "stderr_tail": r.get("stderr_tail"),
            "remote_stderr_log_written": (ARTIFACT_DIR / f"seed{seed}" / "remote_train.stderr.log").exists(),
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

    remote_clean_checks = (
        all_runs_clean
        and all(bool(info.get("base_removed")) and info.get("base_absent") is True and info.get("residual_training_process_count") == 0 for info in cleanup_info["final_base_cleanup"].values())
        and all(bool(info.get("base_absent")) and info.get("residual_training_process_count") == 0 for info in cleanup_info["independent_base_absent_check"].values())
    )
    if not remote_clean_checks:
        raise RuntimeError("remote cleanup verification failed")

    # Recompute decisions once more from aggregate values and verify old scripts/artifacts unchanged.
    for variant in VARIANTS:
        vv = variants[variant]
        m = vv["mean"]
        bl = [r["checkpoint_bytes"] for r in vv["new_runs"]]
        ev = evaluate_variant(m["accuracy"], m["macro_f1"], m["p95_ms_head_only_5round_mean"], bl, thresholds, vv["decision"]["scope"])
        if ev["status"] != vv["decision"]["status"] or ev["checks"] != vv["decision"]["checks"] or ev["all_four_conditions_passed"] != vv["decision"]["all_four_conditions_passed"]:
            raise RuntimeError(f"decision recomputation mismatch for {variant}")
    old_scripts_unchanged = file_sha256(EXISTING_HEAD) == EXISTING_HEAD_SHA256 and file_sha256(EXISTING_RUNNER) == EXISTING_RUNNER_SHA256
    if not old_scripts_unchanged:
        raise RuntimeError("existing scripts changed during wave")
    prior_recheck = load_prior_wave_reference()
    if prior_recheck["old_checkpoints_unchanged_verified"] is not True:
        raise RuntimeError("prior artifacts modified during wave")

    self_checks = {
        "all_new_results_validated": True,
        "accuracy_and_macro_f1_recomputed_from_confusion_for_all_new_checkpoints": True,
        "checkpoint_bytes_and_sha256_match_disk_for_all_new_checkpoints": True,
        "all_5_rounds_retained_for_all_new_checkpoints": True,
        "primary_5round_mean_recomputed_from_rounds_for_all_new_checkpoints": True,
        "round_statistics_sample_std_population_std_min_max_range_recomputed": True,
        "compact96_reference_5round_results_validated_for_both_seeds": True,
        "compact96_existing_accuracy_macro_f1_bytes_match_declared_values": True,
        "compact96_reference_checkpoint_bytes_sha256_match_existing_evidence": True,
        "validation_feature_hash_matches_predeclared_gpuhub_reference": True,
        "thresholds_and_decision_status_recomputed_per_variant": True,
        "all_four_variants_two_seeds_all_rounds_reported_without_selection": True,
        "old_aggregate_and_old_checkpoints_verified_unchanged_during_build": True,
        "old_scripts_verified_unchanged": True,
        "queue_clean_after_release": True,
        "remote_scratch_base_absent_and_residual_process_count_zero_both_nodes": True,
    }
    self_checks["all_self_checks_passed"] = bool(all(v for v in self_checks.values()))
    if not self_checks["all_self_checks_passed"]:
        raise RuntimeError("self checks failed")

    new_validation_feature_sha = next(iter(validation_hashes))
    old_seed_checkpoint_metas = []
    for variant in VARIANTS:
        for r in pre["prior"]["variants"][variant]["old_runs"]:
            old_seed_checkpoint_metas.append({
                "variant": variant,
                "seed": r["seed"],
                "resource": r["resource"],
                "checkpoint_bytes": r["checkpoint_bytes"],
                "checkpoint_sha256": r["checkpoint_sha256"],
                "checkpoint_relative_path": r["checkpoint_relative_path"],
                "current_status_unchanged": "diagnostic",
            })

    limitations = [
        "Head-only p95 is measured after the frozen Whisper-small encoder on one fixed precomputed validation feature row (dx[:1]) with CUDA synchronization; it excludes audio capture, feature extraction, encoder inference, streaming, and end-to-end latency.",
        "The frozen-feature head comparison trains only the small MLP head; all four new variants share one frozen-encoder feature extraction pass within each seed run, and the compact96 reference remeasurement reuses that same validation feature cache.",
        "The 5-round mean is a predeclared prospective primary protocol motivated by noisy single-round p95 observations in the prior wave; it reduces one source of noise but is not a claim of statistical significance and covers only two new seeds per variant.",
        "Round 1 single-round p95 values are retained and disclosed descriptively in result files and the aggregate, but never substitute for the 5-round mean primary in the decision.",
        "This prospective protocol is not a retroactive change to the old predeclared A+B rule: prior seeds349/350 remain failed/diagnostic, prior compact32/48/64 checkpoints remain diagnostic, and compact96 seeds181/182 remain advisory-candidate. No status changes are self-applied.",
        "Compact96 reference accuracy, macro-F1, and 308361-byte checkpoint sizes are reused from existing seeds181/182 artifacts and verified against the existing evidence; only latency is remeasured this wave. Historical compact96 single-round p95 values are retained for context and not used for the latency threshold.",
        "This wave's compact96 reference latency is remeasured first on each node after shared validation feature extraction, before new-variant training, using the same measure_p95_ms function, probe, train mode, and 5-round protocol; measurement order is disclosed and timing remains sensitive to GPU load and clock state.",
        "Validation features match the predeclared GPUHub batch-16/OMP8 reference feature SHA-256; train feature hashes differ across seeds because sample_train shuffles retained training rows using the run seed, while validation features are not shuffled.",
        "Source Speech Commands keyword labels remain separate from HyperReactor four-way policy labels; no mapping to policy labels is asserted.",
        "Raw audio, model weights, private parquet files, credentials, and local paths are excluded from aggregate/result fields; only metrics, confusion matrices, hashes, and relative paths are recorded. Remote scratch files are deleted and not retained.",
        "Advisory evidence only for lead review; not a production default, execution authority, GitHub publication, manifest change, or CI action. All four variants and both seeds are reported without selection or rule tuning.",
    ]

    agg = {
        "schema": "hyperreactor.speech-commands.compact-multiround-wave.aggregate/1",
        "wave": WAVE,
        "completed_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "owner": OWNER,
        "group": GROUP,
        "dataset": "Google Speech Commands v0.02 speaker-disjoint ten-label split derived from the public validation shard, identical to compact96/compact64/compact48/compact32/compact16",
        "model_variant": "Whisper-small frozen encoder plus compact16/compact32/compact48/compact64 MLP heads (prospective multi-round latency wave)",
        "seeds": {
            f"seed{n['seed']}": {
                "seed": n["seed"],
                "resource": n["resource"],
                "resource_queue_task_id": n["task_id"],
                "reference_seed": n["reference_seed"],
                "reference_checkpoint_sha256": n["reference_checkpoint_sha256"],
                "reference_result_relative_path": f"{ARTIFACT_REL}/seed{n['seed']}/compact96_reference_result.json",
            }
            for n in NODES
        },
        "seeds_note": "New seeds351/352 are verified unused in existing speech artifacts (observed speech artifact seeds before this wave: " + ", ".join(str(x) for x in pre["summary"]["prior_speech_artifact_seeds"]) + "). seed351 runs on gpuhub-a and seed352 on gpuhub-b concurrently, one seed per node; compact16->compact32->compact48->compact64 train sequentially within each node on shared frozen features. Existing compact96 seeds181/182 are remeasured on their corresponding nodes gpuhub-a/gpuhub-b in the same run using the same feature cache and 5-round protocol. This wave gives status recommendations only for the 8 new checkpoints.",
        "execution_route": {
            "primary_resources": ["gpuhub-a", "gpuhub-b"],
            "execution_mode": "concurrent per-node: seed351 on gpuhub-a, seed352 on gpuhub-b; one lease per node; compact96 reference remeasurement first after shared feature extraction, then compact16->compact32->compact48->compact64 sequential within each node on the same shared feature cache",
            "fallback_used": False,
        },
        "protocol_motivation": PROTOCOL_MOTIVATION,
        "predeclared_decision_rule": resolved_rule,
        "thresholds": thresholds,
        "compact96_reference_measurements": compact96_ref_meas,
        "old_seeds_349_350_reference": pre["prior"],
        "new_vs_old_seeds_comparison": new_vs_old_summary,
        "seed_prior_statuses_unchanged": {
            "old_seeds349_350": {"seeds": [349, 350], "prior_wave_rule_status": "seed_replication_failed", "current_status_unchanged": "diagnostic"},
            "old_seedrep_checkpoints": old_seed_checkpoint_metas,
            "old_compact32_48_64_checkpoints": {"count": 6, "current_status_unchanged": "diagnostic"},
            "compact96_seeds181_182": {"seeds": [181, 182], "current_status_unchanged": "advisory-candidate", "latency_remeasured_this_wave": True, "accuracy_macro_f1_bytes_reused": True},
            "prior_rule_not_retroactively_modified": True,
            "this_wave_status_recommendations_only_for_new_seeds351_352_checkpoints": True,
        },
        "training_config": {
            "labels": [int(x) for x in LABELS.split(",")],
            "label_names": EXPECTED_LABEL_NAMES,
            "max_per_class": MAX_PER_CLASS,
            "epochs": EPOCHS,
            "feature_extraction_batch": BATCH,
            "feature_extraction_batch_note": "batch 16 and OMP/MKL 8 on GPUHub, identical to compact96/compact32/16 protocol; training minibatch split remains 64",
            "training_minibatch_split": 64,
            "optimizer": "AdamW lr=0.002 weight_decay=0.02",
            "loss": "cross_entropy label_smoothing=0.01, minibatch split 64 over permuted train features",
            "head": "LayerNorm(768) -> Linear(768, hidden) -> GELU -> Dropout(0.10) -> Linear(hidden, 10)",
            "compact96_reference_head": "LayerNorm(768) -> Linear(768, 96) -> GELU -> Dropout(0.10) -> Linear(96, 10)",
            "hidden_units": {v: int(v.removeprefix("compact")) for v in VARIANTS},
            "variant_training_order": list(VARIANTS),
            "frozen_encoder": "Whisper-small encoder mean-pooled over last_hidden_state; frozen; one shared in-memory feature extraction pass per seed run",
            "seed_reset_per_variant": True,
            "preprocessing_and_extraction": "identical to speech_commands_compact96_head.py / speech_commands_compact64_48_head.py / speech_commands_compact32_16_head.py / speech_commands_compact_seedrep_head.py (mono PCM16 16 kHz WAV, WhisperFeatureExtractor, frozen WhisperModel encoder, mean pooling)",
            "omp_mkl_threads": CPU_THREADS,
            "latency_protocol": {
                "primary": "predeclared per-seed arithmetic mean of 5 independent post-training train-mode head-only p95 rounds; each round is probe dx[:1] float32 [1,768], 20 warmup calls, 200 timed calls, CUDA synchronize after the warmup calls and every timed call, sorted values[int(0.95*200)-1]/1e6, measured after each new variant checkpoint save; compact96 reference uses the same 5-round protocol after loading its existing checkpoint with head.train()",
                "primary_metric": "p95_ms_head_only_5round_mean",
                "primary_rounds": LATENCY_ROUNDS,
                "warmup_calls_per_round": WARMUP_CALLS,
                "timed_repeats_per_round": TIMED_REPEATS,
                "head_mode": "post-training train mode (Dropout 0.10 active), identical to compact96/compact64/48/compact32/16",
                "round1_single_round": "retained as p95_ms_head_only_round1_single_round_descriptive_only; descriptive disclosure only and never used in decision",
                "rounds_all_retained": True,
                "seed_aggregation": "equal-weight arithmetic mean over new seeds351 and 352",
                "reference_aggregation": "equal-weight arithmetic mean of compact96 seeds181 and 182 this-wave 5-round mean p95 values",
                "reference_measurement_order": "first after shared validation feature extraction and before new-variant training on each node; same measure_p95_ms function and shared dx[:1]",
            },
            "train_seconds_definition": "per variant: head construction, 25-epoch training, evaluation, checkpoint save, and 5-round head-only latency measurement after shared feature extraction; shared_feature_pipeline_seconds covers data read/selection, encoder load, and single frozen-feature extraction once per run; reference_measurement_seconds is separate",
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
            "note": "The exact compact96-derived train/validation parquet files (hashes 9393ac.../cf05af.../fe3315...) were uploaded to each GPUHub node's wave-scoped remote scratch directory and verified by SHA-256 before training; raw parquets and model weights are not included in artifacts.",
        },
        "feature_consistency": {
            "per_variant": feature_consistency,
            "all_variants_share_identical_validation_feature_sha256_across_new_seeds": len(validation_hashes) == 1,
            "new_validation_feature_sha256": new_validation_feature_sha,
            "matches_predeclared_gpuhub_reference": new_validation_feature_sha == EXPECTED_VALIDATION_FEATURE_SHA256,
            "compact96_reference_validation_feature_sha256_by_seed": {f"seed{k}": ref_by_node[k]["frozen_feature_validation_sha256"] for k in REFERENCE_SEEDS},
            "compact96_reference_all_match_new_validation_feature": all(ref_by_node[k]["frozen_feature_validation_sha256"] == new_validation_feature_sha for k in REFERENCE_SEEDS),
            "shared_within_new_seed_note": "Within each new seed run, all four variants and the compact96 reference remeasurement share one frozen-feature cache and therefore identical validation feature SHA-256. Across seeds, validation features are identical; train feature SHA-256 differs because sample_train shuffles rows using the run seed. Validation feature hash is verified equal to the predeclared GPUHub batch-16/OMP8 reference hash.",
        },
        "variants": variants,
        "decision_summary": decision_summary,
        "queue_before_claim": queue_before,
        "queue_after_release": queue_after,
        "runner_results": runner_results,
        "remote_temp_cleanup": {
            "all_runs_cleaned_remote_workdir": all_runs_clean,
            "final_base_cleanup": cleanup_info["final_base_cleanup"],
            "independent_base_absent_check": cleanup_info["independent_base_absent_check"],
            "all_remote_scratch_absent": bool(remote_clean_checks),
            "remote_scratch_constant": REMOTE_BASE,
            "stderr_record_policy": "Remote training stderr was captured per node as byte count, SHA-256, and sanitized tail in seed*/runner_result.json; a sanitized remote_train.stderr.log is also written only if stderr was non-empty. Empty stderr is recorded with 0 bytes and the SHA-256 of empty bytes.",
            "per_node_stderr": {f"seed{seed}": {"stderr_bytes": next(x["stderr_bytes"] for x in runner_results if x["seed"] == seed), "stderr_sha256": next(x["stderr_sha256"] for x in runner_results if x["seed"] == seed), "stderr_tail": next(x["stderr_tail"] for x in runner_results if x["seed"] == seed)} for seed in SEEDS},
            "note": "Per-run remote subdirectories were removed and verified absent before queue release; the wave-scoped remote scratch base was then removed on both nodes, checked for residual training processes (0 expected), and independently re-checked via fresh SSH connections (BASE_ABSENT and residual process count 0). Raw audio/model weights are not retained remotely or locally in artifacts.",
        },
        "compute_resource": {
            "resources": queue_after["resources"],
            "hardware": hardware,
            "queue_plan_revision_before_claim": queue_before["plan_revision"],
            "queue_plan_revision_after_release": queue_after["plan_revision"],
        },
        "hardware": hardware,
        "runtime_provenance": {
            "head_script_relative_path": "model-training-20270101/" + SCRIPT.name,
            "head_script_sha256": file_sha256(SCRIPT),
            "head_script_bytes": SCRIPT.stat().st_size,
            "runner_relative_path": "model-training-20270101/" + RUNNER.name,
            "runner_sha256": file_sha256(RUNNER),
            "runner_bytes": RUNNER.stat().st_size,
            "compact96_evidence_relative_path": COMPACT96_EVIDENCE_REL,
            "compact96_evidence_sha256": COMPACT96_EVIDENCE_SHA256,
            "prior_wave_aggregate_relative_path": PRIOR_AGG_REL,
            "prior_wave_aggregate_sha256": PRIOR_AGG_SHA256,
            "prior_checkpoints_verified_unchanged": True,
            "existing_seedrep_head": {"relative_path": "model-training-20270101/" + EXISTING_HEAD.name, "sha256": file_sha256(EXISTING_HEAD), "bytes": EXISTING_HEAD.stat().st_size, "matches_predeclared_untouched_sha256": True},
            "existing_seedrep_runner": {"relative_path": "model-training-20270101/" + EXISTING_RUNNER.name, "sha256": file_sha256(EXISTING_RUNNER), "bytes": EXISTING_RUNNER.stat().st_size, "matches_predeclared_untouched_sha256": True},
            "predeclared_constants_fixed_before_formal_run": True,
        },
        "self_checks": self_checks,
        "limitations": limitations,
    }
    return agg


def write_markdown(agg: dict):
    def f6(x):
        return f"{float(x):.6f}"
    def f10(x):
        return f"{float(x):.10f}"
    th = agg["thresholds"]
    ref = agg["compact96_reference_measurements"]
    refm = ref["this_wave_measurements"]
    lines = [
        "# Speech Commands Whisper-small compact16/32/48/64 prospective multi-round wave (seeds 351/352)",
        "",
        "Prospective wave on new seeds351 (gpuhub-a) and 352 (gpuhub-b): each node trains compact16, compact32, compact48, and compact64 sequentially on one shared in-memory frozen Whisper-small encoder feature cache, using the exact compact96 ten-label speaker-disjoint parquet split (train 3089 / validation 614, speaker overlap 0), 25 epochs / AdamW lr 0.002 / weight decay 0.02 / label smoothing 0.01 / split 64 / max_per_class 500 / batch 16. On each node the existing compact96 checkpoint seed181 (gpuhub-a) or seed182 (gpuhub-b) is remeasured using the same 5-round protocol and shared validation feature cache before new-variant training.",
        "",
        "**Protocol motivation and non-retroactivity.** " + agg["protocol_motivation"],
        "",
        "## Predeclared decision rule",
        "",
        f"- Primary latency: per-seed arithmetic mean of all 5 independent post-training train-mode head-only p95 rounds (each: 20 warmup + 200 timed calls, CUDA synchronize, probe dx[:1]); 2-seed mean latency = equal-weight mean of the two seeds' 5-round means. Round 1 single-round p95 is retained descriptively only and is never used as primary. All rounds are retained.",
        f"- Reference latency: this-wave remeasurement of compact96 seeds181/182 on the same two nodes, same protocol; equal-weight mean of the two seeds' 5-round means = {f6(refm['reference_latency_ms'])} ms.",
        f"- Fixed thresholds: mean accuracy >= {f10(th['mean_accuracy_min_inclusive'])}; mean macro-F1 >= {f10(th['mean_macro_f1_min_inclusive'])}; mean 5-round p95 <= {f6(th['mean_head_p95_ms_max_inclusive'])} ms (reference {f6(refm['reference_latency_ms'])} x 1.05); every new checkpoint bytes < {th['checkpoint_bytes_max_exclusive']}.",
        f"- All four conditions required independently per variant: pass => `{agg['predeclared_decision_rule']['pass_decision_status']}` (new checkpoints suggested advisory-candidate); otherwise => `{agg['predeclared_decision_rule']['fail_decision_status']}` (new checkpoints diagnostic).",
        "- No selection or tuning across variants, seeds, nodes, or rounds. Only this wave's new seeds351/352 checkpoints receive status suggestions; old seeds349/350 remain failed/diagnostic, old compact32/48/64 checkpoints remain diagnostic, and compact96 seeds181/182 remain advisory-candidate. No GitHub/manifest edits were made.",
        "",
        "## Compact96 reference remeasurement (this wave)",
        "",
        "Existing compact96 accuracy, macro-F1, and checkpoint bytes are reused from seeds181/182 artifacts and verified; latency is remeasured this wave with the predeclared 5-round protocol. Historical single-round p95 is shown for context only and is not used for the latency threshold.",
        "",
        "| seed | resource | existing accuracy | existing macro-F1 | bytes | checkpoint SHA-256 | 5 rounds p95 ms | 5-round mean ms | sample std ms | historical single-round p95 ms (not used) |",
        "| ---: | --- | ---: | ---: | ---: | --- | --- | ---: | ---: | ---: |",
    ]
    for s in REFERENCE_SEEDS:
        rs = refm["per_seed"][f"seed{s}"]
        rounds_txt = ", ".join(f6(x) for x in rs["p95_ms_head_only_rounds"])
        lines.append(f"| {s} | {rs['resource']} | {rs['accuracy_existing_reused']:.10f} | {rs['macro_f1_existing_reused']:.10f} | {rs['checkpoint_bytes']} | `{rs['checkpoint_sha256']}` | {rounds_txt} | {f6(rs['p95_ms_head_only_5round_mean'])} | {f6(rs['round_statistics']['std_dev_sample'])} | {f6(rs['historical_reported_single_round_p95_ms'])} |")
    lines += [
        f"| compact96 2-seed mean | gpuhub-a+b | {ref['accuracy_reference_existing_reused']['value']:.10f} | {ref['macro_f1_reference_existing_reused']['value']:.10f} | {th['checkpoint_bytes_max_exclusive']} | - | - | {f6(refm['reference_latency_ms'])} | - | {f6(ref['historical_reported_single_round_p95_ms']['mean'])} |",
        "",
        "## New per-seed results (seeds 351/352)",
        "",
        "| variant | resource | seed | accuracy | macro-F1 | primary 5-round mean p95 ms | all 5 rounds p95 ms | round1 descriptive p95 ms | sample std ms | checkpoint bytes | checkpoint SHA-256 |",
        "| --- | --- | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: | --- |",
    ]
    for variant in VARIANTS:
        for r in agg["variants"][variant]["new_runs"]:
            rounds_txt = ", ".join(f6(x) for x in r["p95_ms_head_only_rounds"])
            lines.append(f"| {variant} | {r['resource']} | {r['seed']} | {r['accuracy']:.10f} | {r['macro_f1']:.10f} | {f6(r['p95_ms_head_only_5round_mean'])} | {rounds_txt} | {f6(r['p95_ms_head_only_round1_single_round_descriptive_only'])} | {f6(r['p95_ms_head_only_round_statistics']['std_dev_sample'])} | {r['checkpoint_bytes']} | `{r['checkpoint_sha256']}` |")
    lines += [
        "",
        "## New 2-seed means and predeclared decisions",
        "",
        "| variant | mean accuracy | mean macro-F1 | mean 5-round p95 ms | ratio vs compact96 this-wave ref | latency max ms | round1 descriptive 2-seed mean ms | max new checkpoint bytes | acc / F1 / latency / bytes checks | decision status | suggested new checkpoint label |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- | --- |",
    ]
    for variant in VARIANTS:
        v = agg["variants"][variant]
        m = v["mean"]
        d = v["decision"]
        c = d["checks"]
        check_txt = "/".join("PASS" if c[k] else "FAIL" for k in ("mean_accuracy_ge_compact96_mean_minus_0.005", "mean_macro_f1_ge_compact96_mean_minus_0.005", "mean_5round_p95_le_compact96_this_wave_reference_times_1.05", "all_new_checkpoint_bytes_lt_308361"))
        lines.append(f"| {variant} | {m['accuracy']:.10f} | {m['macro_f1']:.10f} | {f6(m['p95_ms_head_only_5round_mean'])} | {m['p95_ms_head_only_5round_mean'] / refm['reference_latency_ms']:.4f}x | {f6(th['mean_head_p95_ms_max_inclusive'])} | {f6(m['p95_ms_head_only_round1_single_round_descriptive_only_two_seed_mean'])} | {max(r['checkpoint_bytes'] for r in v['new_runs'])} | {check_txt} | {d['status']} | {d['suggested_new_checkpoint_label']} |")
    lines += [
        "",
        "## Round distributions (descriptive; all 5 rounds retained)",
        "",
        "| entity | resource | seed | all 5 rounds p95 ms | mean ms | sample std ms | population std ms | min ms | max ms | range ms | round1 ms |",
        "| --- | --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for variant in VARIANTS:
        for r in agg["variants"][variant]["new_runs"]:
            st = r["p95_ms_head_only_round_statistics"]
            rounds_txt = ", ".join(f6(x) for x in r["p95_ms_head_only_rounds"])
            lines.append(f"| {variant} | {r['resource']} | {r['seed']} | {rounds_txt} | {f6(st['mean'])} | {f6(st['std_dev_sample'])} | {f6(st['std_dev_population'])} | {f6(st['min'])} | {f6(st['max'])} | {f6(st['range'])} | {f6(r['p95_ms_head_only_round1_single_round_descriptive_only'])} |")
    for s in REFERENCE_SEEDS:
        rs = refm["per_seed"][f"seed{s}"]
        st = rs["round_statistics"]
        rounds_txt = ", ".join(f6(x) for x in rs["p95_ms_head_only_rounds"])
        lines.append(f"| compact96 ref | {rs['resource']} | {s} | {rounds_txt} | {f6(st['mean'])} | {f6(st['std_dev_sample'])} | {f6(st['std_dev_population'])} | {f6(st['min'])} | {f6(st['max'])} | {f6(st['range'])} | {f6(rs['p95_ms_head_only_round1_single_round_descriptive_only'])} |")
    lines += [
        "",
        "Descriptive pooled statistics across all 10 values (5 rounds x 2 seeds) for each new variant and for the compact96 reference are recorded in `aggregate.json` under each variant's `round_statistics` and under `compact96_reference_measurements.this_wave_measurements.pooled_all_seed_rounds_descriptive`. Primary decisions use only the 5-round mean latency per seed and its 2-seed mean; round1 values are not used.",
        "",
        "## Delta vs compact96 this-wave reference",
        "",
        "| variant | accuracy delta | macro-F1 delta | 5-round mean p95 delta ms | 5-round mean p95 ratio | mean bytes delta | bytes reduction fraction |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for variant in VARIANTS:
        d = agg["variants"][variant]["delta_vs_compact96_this_wave_reference"]
        lines.append(f"| {variant} | {d['accuracy']:+.10f} | {d['macro_f1']:+.10f} | {d['p95_ms_head_only_5round_mean']:+.6f} | {d['p95_ratio_vs_compact96_this_wave_reference']:.4f}x | {d['checkpoint_bytes']:+.0f} | {d['checkpoint_bytes_reduction_fraction_from_compact96']:.4f} |")
    lines += [
        "",
        "## Comparison with prior seeds 349/350 (descriptive; old states unchanged)",
        "",
        "Prior seeds349/350 failed the old predeclared A+B rule on the single-round primary latency; their 5-round values were descriptive sensitivity only and their checkpoints remain diagnostic. This table compares the new prospective 5-round primary against that prior evidence without changing the old result.",
        "",
        "| variant | old mean accuracy | old mean macro-F1 | old primary single-round mean p95 ms | old 5-round sensitivity mean p95 ms | new mean accuracy | new mean macro-F1 | new primary 5-round mean p95 ms | delta acc new-old | delta F1 new-old | new-old 5-round mean p95 delta ms | old rule status | old current status |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |",
    ]
    for variant in VARIANTS:
        o = agg["new_vs_old_seeds_comparison"][variant]
        om = o["old_2seed_mean"]
        nm = o["new_2seed_mean"]
        dd = o["delta_new_minus_old"]
        lines.append(f"| {variant} | {om['accuracy']:.10f} | {om['macro_f1']:.10f} | {f6(om['p95_ms_primary_single_round'])} | {f6(om['p95_ms_sensitivity_5round_mean'])} | {nm['accuracy']:.10f} | {nm['macro_f1']:.10f} | {f6(nm['p95_ms_head_only_5round_mean'])} | {dd['accuracy']:+.10f} | {dd['macro_f1']:+.10f} | {dd['p95_ms_5round_mean_minus_old_5round_sensitivity_mean']:+.6f} | seed_replication_failed | diagnostic (unchanged) |")
    feat = agg["feature_consistency"]
    lines += [
        "",
        "## Feature hashes and data provenance",
        "",
        f"Train parquet SHA-256: `{agg['data_provenance']['derived_train_sha256']}` ({agg['data_provenance']['derived_train_rows']} rows). Validation parquet SHA-256: `{agg['data_provenance']['derived_validation_sha256']}` ({agg['data_provenance']['derived_validation_rows']} rows). Combined data SHA-256: `{agg['data_provenance']['derived_data_sha256']}`. Speaker overlap: {agg['data_provenance']['speaker_overlap_count']}. Public source shard SHA-256: `{agg['data_provenance']['source_shard_sha256']}`.",
        "",
        f"New-wave validation feature SHA-256 (identical across seeds351/352, all four variants, and both compact96 reference remeasurements): `{feat['new_validation_feature_sha256']}`; matches predeclared GPUHub reference: {feat['matches_predeclared_gpuhub_reference']}.",
        "",
        "New-wave train feature SHA-256 by seed/variant (identical across the four variants within a seed; differs across seeds because `sample_train` shuffles retained training rows with the run seed):",
        "",
    ]
    for variant in VARIANTS:
        fc = feat["per_variant"][variant]
        by_seed = ", ".join(f"seed{k}: `{val}`" for k, val in fc["train_feature_sha256_by_seed"].items())
        lines.append(f"- {variant}: {by_seed}")
    queue_before = agg["queue_before_claim"]
    queue_after = agg["queue_after_release"]
    cleanup = agg["remote_temp_cleanup"]
    lines += [
        "",
        "## Queue and cleanup",
        "",
        f"Queue before claim: leases={queue_before['leases']}, plan_revision={queue_before['plan_revision']}, digest=`{queue_before['digest']}`. Queue after release: leases={queue_after['leases']}, tasks={queue_after['tasks']}, plan_revision={queue_after['plan_revision']}, digest=`{queue_after['digest']}`.",
        "",
        f"Remote cleanup: per-run remote workdirs cleaned={cleanup['all_runs_cleaned_remote_workdir']}; wave-scoped remote scratch base absent after final cleanup and independent fresh-SSH re-check={cleanup['all_remote_scratch_absent']}; residual training processes reported: gpuhub-a={cleanup['final_base_cleanup']['gpuhub-a']['residual_training_process_count']}, gpuhub-b={cleanup['final_base_cleanup']['gpuhub-b']['residual_training_process_count']}; independent residual check: gpuhub-a={cleanup['independent_base_absent_check']['gpuhub-a']['residual_training_process_count']}, gpuhub-b={cleanup['independent_base_absent_check']['gpuhub-b']['residual_training_process_count']}. Remote training stderr bytes: seed351={cleanup['per_node_stderr']['seed351']['stderr_bytes']}, seed352={cleanup['per_node_stderr']['seed352']['stderr_bytes']} (SHA-256 and sanitized tails recorded in `aggregate.json`).",
        "",
        "## Scripts, evidence, and self-check",
        "",
        f"Head script SHA-256: `{agg['runtime_provenance']['head_script_sha256']}` ({agg['runtime_provenance']['head_script_bytes']} bytes). Runner SHA-256: `{agg['runtime_provenance']['runner_sha256']}` ({agg['runtime_provenance']['runner_bytes']} bytes). Existing seedrep head and runner remain untouched (SHA-256 `{agg['runtime_provenance']['existing_seedrep_head']['sha256']}` and `{agg['runtime_provenance']['existing_seedrep_runner']['sha256']}`).",
        "",
        f"Compact96 evidence source SHA-256: `{agg['runtime_provenance']['compact96_evidence_sha256']}`. Prior seedrep aggregate SHA-256: `{agg['runtime_provenance']['prior_wave_aggregate_sha256']}` (all eight prior checkpoints verified unchanged on disk). `self_check.json` records post-write disk re-validation checks and the aggregate JSON/Markdown disk SHA-256 values; full confusion matrices, per-round records, thresholds, queue snapshots, and provenance are in `aggregate.json`.",
        "",
        "## Limitations",
        "",
    ]
    for item in agg["limitations"]:
        lines.append(f"- {item}")
    lines.append("")
    return "\n".join(lines)

def post_write_self_check(agg: dict, cfg: dict) -> dict:
    checks = {}
    agg_path = ARTIFACT_DIR / "aggregate.json"
    md_path = ARTIFACT_DIR / "aggregate.md"
    agg_text = agg_path.read_text(encoding="utf-8")
    md_text = md_path.read_text(encoding="utf-8")
    parsed = json.loads(agg_text)
    checks["aggregate_json_parses_from_disk"] = True
    required_top = [
        "predeclared_decision_rule", "thresholds", "compact96_reference_measurements", "variants",
        "queue_before_claim", "queue_after_release", "remote_temp_cleanup", "limitations", "self_checks",
    ]
    if not all(k in parsed for k in required_top):
        raise RuntimeError("aggregate missing required top-level key")
    checks["required_top_level_keys_present"] = True
    if sorted(parsed["variants"]) != sorted(VARIANTS):
        raise RuntimeError("aggregate variants set mismatch")
    checks["all_four_variants_present"] = True
    if file_sha256(SCRIPT) != parsed["runtime_provenance"]["head_script_sha256"]:
        raise RuntimeError("head script changed after aggregate write")
    if file_sha256(RUNNER) != parsed["runtime_provenance"]["runner_sha256"]:
        raise RuntimeError("runner script changed after aggregate write")
    checks["head_script_hash_matches_disk"] = True
    checks["runner_script_hash_matches_disk"] = True
    if file_sha256(EXISTING_HEAD) != EXISTING_HEAD_SHA256 or file_sha256(EXISTING_RUNNER) != EXISTING_RUNNER_SHA256:
        raise RuntimeError("existing scripts changed during wave")
    checks["existing_scripts_match_predeclared_sha256"] = True
    prior = load_prior_wave_reference()
    if prior["old_checkpoints_unchanged_verified"] is not True:
        raise RuntimeError("prior artifacts changed")
    checks["old_artifacts_unchanged_after_write"] = True
    for node in NODES:
        seed = node["seed"]
        payloads = validate_seed_outputs(seed)
        validate_seed_reference(seed)
        for variant in VARIANTS:
            pt = ARTIFACT_DIR / f"seed{seed}" / variant / "result.pt"
            if file_sha256(pt) != payloads[variant]["checkpoint_sha256"] or pt.stat().st_size != payloads[variant]["checkpoint_bytes"]:
                raise RuntimeError(f"post-write checkpoint hash/bytes mismatch seed{seed}/{variant}")
    checks["all_new_outputs_and_reference_results_revalidate_from_disk"] = True
    refm = parsed["compact96_reference_measurements"]["this_wave_measurements"]
    seed_means = [refm["per_seed"][f"seed{s}"]["p95_ms_head_only_5round_mean"] for s in REFERENCE_SEEDS]
    if abs(refm["reference_latency_ms"] - sum(seed_means) / 2) > 1e-12:
        raise RuntimeError("post-write reference latency recomputation mismatch")
    checks["compact96_reference_latency_recomputed_from_seed_5round_means"] = True
    if abs(parsed["thresholds"]["mean_head_p95_ms_max_inclusive"] - refm["reference_latency_ms"] * P95_NOISE_FACTOR) > 1e-12:
        raise RuntimeError("post-write threshold recomputation mismatch")
    checks["latency_threshold_recomputed_from_reference_times_1_05"] = True
    for variant in VARIANTS:
        vv = parsed["variants"][variant]
        m = vv["mean"]
        bl = [r["checkpoint_bytes"] for r in vv["new_runs"]]
        ev = evaluate_variant(m["accuracy"], m["macro_f1"], m["p95_ms_head_only_5round_mean"], bl, parsed["thresholds"], vv["decision"]["scope"])
        if ev["status"] != vv["decision"]["status"] or ev["checks"] != vv["decision"]["checks"]:
            raise RuntimeError(f"post-write decision recomputation mismatch for {variant}")
        for r in vv["new_runs"]:
            rounds = r["p95_ms_head_only_rounds"]
            if len(rounds) != LATENCY_ROUNDS or r["p95_ms_head_only_rounds_count"] != LATENCY_ROUNDS:
                raise RuntimeError(f"post-write rounds count mismatch {variant}/seed{r['seed']}")
            if abs(sum(rounds) / len(rounds) - r["p95_ms_head_only_5round_mean"]) > 1e-12:
                raise RuntimeError(f"post-write 5-round mean mismatch {variant}/seed{r['seed']}")
    checks["all_variant_decisions_recomputed_from_aggregate_means"] = True
    checks["new_primary_means_recomputed_from_retained_rounds"] = True
    round_sets = []
    for variant in VARIANTS:
        for r in parsed["variants"][variant]["new_runs"]:
            round_sets.append(r["p95_ms_head_only_rounds"])
    for s in REFERENCE_SEEDS:
        round_sets.append(refm["per_seed"][f"seed{s}"]["p95_ms_head_only_rounds"])
    if len(round_sets) != 10 or not all(len(x) == LATENCY_ROUNDS for x in round_sets):
        raise RuntimeError("post-write retained round set mismatch")
    checks["all_10_round_sets_new_and_reference_have_5_retained_rounds"] = True
    if not all(parsed["variants"][v]["prior_status_unchanged"]["old_seeds349_350"]["current_status_unchanged"] == "diagnostic" for v in VARIANTS):
        raise RuntimeError("old seeds status not recorded unchanged")
    checks["prior_old_seed_statuses_recorded_diagnostic_unchanged"] = True
    old_metas = parsed["seed_prior_statuses_unchanged"]["old_seedrep_checkpoints"]
    if len(old_metas) != 8 or not all(x["current_status_unchanged"] == "diagnostic" for x in old_metas):
        raise RuntimeError("old checkpoints status record mismatch")
    checks["all_8_prior_seedrep_checkpoints_recorded_diagnostic_unchanged"] = True
    if parsed["seed_prior_statuses_unchanged"]["compact96_seeds181_182"]["current_status_unchanged"] != "advisory-candidate":
        raise RuntimeError("compact96 status not recorded unchanged")
    checks["compact96_status_recorded_advisory_candidate_unchanged"] = True
    assert_clean_text(agg_text, cfg, extra=[REMOTE_BASE], allow_tmp=1, label="aggregate")
    assert_clean_text(md_text, cfg, extra=[REMOTE_BASE], allow_tmp=0, label="aggregate_markdown")
    checks["aggregate_and_markdown_clean_text"] = True
    tree_files = [p for p in ARTIFACT_DIR.rglob("*") if p.is_file()]
    if not all(p.suffix.lower() in (".json", ".pt", ".md", ".log") for p in tree_files):
        raise RuntimeError("unexpected artifact file type in artifact tree")
    checks["artifact_tree_contains_only_result_checkpoints_metadata_and_markdown"] = True
    if not all(checks.values()):
        raise RuntimeError("post-write self check failed")
    checks["all_post_write_checks_passed"] = True
    info = {
        "schema": "hyperreactor.speech-commands.compact-multiround-wave.self-check/1",
        "wave": WAVE,
        "aggregate_relative_path": ARTIFACT_REL + "/aggregate.json",
        "aggregate_sha256": file_sha256(agg_path),
        "aggregate_bytes": agg_path.stat().st_size,
        "aggregate_markdown_relative_path": ARTIFACT_REL + "/aggregate.md",
        "aggregate_markdown_sha256": file_sha256(md_path),
        "aggregate_markdown_bytes": md_path.stat().st_size,
        "head_script_relative_path": "model-training-20270101/" + SCRIPT.name,
        "head_script_sha256": file_sha256(SCRIPT),
        "head_script_bytes": SCRIPT.stat().st_size,
        "runner_relative_path": "model-training-20270101/" + RUNNER.name,
        "runner_sha256": file_sha256(RUNNER),
        "runner_bytes": RUNNER.stat().st_size,
        "old_artifacts_unchanged": True,
        "checks": checks,
        "all_checks_passed": True,
    }
    text = json.dumps(info, ensure_ascii=False, indent=2, allow_nan=False) + "\n"
    assert_clean_text(text, cfg, extra=[REMOTE_BASE], allow_tmp=0, label="self_check")
    (ARTIFACT_DIR / "self_check.json").write_text(text, encoding="utf-8", newline="\n")
    return info


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true", help="validate scripts, paths, references, queue state, probe freshness, and predeclared rule without modifying queue or remote hosts")
    parser.add_argument("--resume", action="store_true", help="reuse already validated completed seed artifacts instead of refusing a non-empty artifact directory")
    args = parser.parse_args()
    pre = preflight(args.dry_run, args.resume)
    if args.dry_run:
        print(json.dumps(pre["summary"], ensure_ascii=False, sort_keys=True, allow_nan=False))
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
        cleanup_fail = final_remote_cleanup(cfg)
        confirmation_fail = verify_remote_base_absent(cfg)
        print(json.dumps({"status": "failed", "runner_results": results, "final_base_cleanup": cleanup_fail, "independent_base_absent_check": confirmation_fail}, ensure_ascii=False, sort_keys=True, default=str))
        raise SystemExit(1)

    cleanup_final = final_remote_cleanup(cfg)
    confirmation = verify_remote_base_absent(cfg)
    all_clean_runs = all(bool(r.get("remote_cleanup_ok")) for r in results)
    final_ok = all(bool(info.get("base_removed")) and bool(info.get("base_absent")) and info.get("residual_training_process_count") == 0 for info in cleanup_final.values())
    independent_ok = all(bool(v.get("base_absent")) and v.get("residual_training_process_count") == 0 for v in confirmation.values())
    cleanup_info = {
        "final_base_cleanup": cleanup_final,
        "independent_base_absent_check": confirmation,
        "all_remote_scratch_absent": bool(final_ok and independent_ok),
    }
    if not all_clean_runs or not cleanup_info["all_remote_scratch_absent"]:
        print(json.dumps({"status": "failed", "reason": "remote_cleanup_or_independent_absence_or_residual_process_check_failed", "runner_results": results, "final_base_cleanup": cleanup_final, "independent_base_absent_check": confirmation}, ensure_ascii=False, sort_keys=True, default=str))
        raise SystemExit(1)

    agg = build_aggregate(cleanup_info, pre)
    ARTIFACT_DIR.mkdir(parents=True, exist_ok=True)
    agg_text = json.dumps(agg, ensure_ascii=False, indent=2, allow_nan=False) + "\n"
    assert_clean_text(agg_text, cfg, extra=[REMOTE_BASE], allow_tmp=1, label="aggregate")
    (ARTIFACT_DIR / "aggregate.json").write_text(agg_text, encoding="utf-8", newline="\n")
    md_text = write_markdown(agg)
    assert_clean_text(md_text, cfg, extra=[REMOTE_BASE], allow_tmp=0, label="aggregate_markdown")
    (ARTIFACT_DIR / "aggregate.md").write_text(md_text, encoding="utf-8", newline="\n")
    self_info = post_write_self_check(agg, cfg)
    summary = {
        "status": "ok",
        "wave": WAVE,
        "aggregate_relative_path": ARTIFACT_REL + "/aggregate.json",
        "aggregate_sha256": self_info["aggregate_sha256"],
        "aggregate_bytes": self_info["aggregate_bytes"],
        "aggregate_markdown_relative_path": ARTIFACT_REL + "/aggregate.md",
        "aggregate_markdown_sha256": self_info["aggregate_markdown_sha256"],
        "aggregate_markdown_bytes": self_info["aggregate_markdown_bytes"],
        "self_check_relative_path": ARTIFACT_REL + "/self_check.json",
        "self_check_sha256": file_sha256(ARTIFACT_DIR / "self_check.json"),
        "self_check_all_passed": self_info["all_checks_passed"],
        "decision_summary": agg["decision_summary"],
        "compact96_reference_latency_ms_this_wave": agg["compact96_reference_measurements"]["this_wave_measurements"]["reference_latency_ms"],
        "thresholds": agg["thresholds"],
        "queue_before_claim": {"leases": agg["queue_before_claim"]["leases"], "plan_revision": agg["queue_before_claim"]["plan_revision"], "digest": agg["queue_before_claim"]["digest"]},
        "queue_after_release": {"leases": agg["queue_after_release"]["leases"], "tasks": agg["queue_after_release"]["tasks"], "plan_revision": agg["queue_after_release"]["plan_revision"], "digest": agg["queue_after_release"]["digest"], "all_slots_done": agg["queue_after_release"]["all_slots_done"]},
        "remote_temp_cleanup": {
            "all_runs_cleaned_remote_workdir": agg["remote_temp_cleanup"]["all_runs_cleaned_remote_workdir"],
            "final_base_cleanup": agg["remote_temp_cleanup"]["final_base_cleanup"],
            "independent_base_absent_check": agg["remote_temp_cleanup"]["independent_base_absent_check"],
            "all_remote_scratch_absent": agg["remote_temp_cleanup"]["all_remote_scratch_absent"],
            "per_node_stderr": agg["remote_temp_cleanup"]["per_node_stderr"],
        },
        "head_script_sha256": agg["runtime_provenance"]["head_script_sha256"],
        "head_script_bytes": agg["runtime_provenance"]["head_script_bytes"],
        "runner_sha256": agg["runtime_provenance"]["runner_sha256"],
        "runner_bytes": agg["runtime_provenance"]["runner_bytes"],
        "note": "All four variants and both seeds reported; status recommendations apply only to this wave's new seeds351/352 checkpoints; no GitHub or manifest edits performed.",
    }
    summary_text = json.dumps(summary, ensure_ascii=False, sort_keys=True, allow_nan=False)
    assert_clean_text(summary_text, cfg, extra=[REMOTE_BASE], allow_tmp=0, label="final_summary")
    print(summary_text)


if __name__ == "__main__":
    main()
