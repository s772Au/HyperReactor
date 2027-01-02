"""Local orchestration for the evaluation-only SLUE-HVB distilled-student ensemble wave.

Preflight-only mode (--preflight-only) is fully local: it builds manifests and quoted
references, validates all inputs/SHAs and self-tests the pure helpers of the evaluation
script, and NEVER touches the resource queue, SSH, GPU, or remote hosts.

Full mode (run only after explicit go) gates on a global leases=[] queue state, reuses the
two terminal calibrated-small GPUHub task slots, claims both, uploads models/data/heads,
runs the evaluation-only script on corrupt seeds 701 (gpuhub-a) and 702 (gpuhub-b),
retrieves and verifies results and SHAs, cleans the remote directories, confirms no active
leases remain, and writes aggregate.json. No training, no new checkpoints, no manifest edits.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import datetime
import hashlib
import importlib.util
import json
import math
import os
import pathlib
import random
import re
import sqlite3
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = ROOT.parent / "resource-queue"
if str(QUEUE) not in sys.path:
    sys.path.insert(0, str(QUEUE))
ARTIFACT_ROOT = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-STUDENT-SEEDS233-238-EVAL-WAVE-20270102"
LOCAL_AUDIO = pathlib.Path(os.environ.get("SLUE_HVB_AUDIO_ROOT", str(pathlib.Path.home() / ".codex/hvb-private-20270101")))
LOCAL_JSON = ROOT / "hvb_dialogue_samples.jsonl"
LOCAL_SCRIPT = ROOT / "hvb_asr_distilled_student_ensemble_eval.py"
LOCAL_W = ROOT.parent / "hf-cache/whisper-small"
LOCAL_T = ROOT.parent / "hf-cache/distilbert-multilingual"
OWNER = "codex-hvb-student-ensemble-20270102"
GROUP = "model-training"
BASE = "/tmp/hr-hvb-student-ensemble-eval-20270102"
TIMELINE = {"tree": "tree-0b3d3a3313d072f5", "task": "wave-distill-ensemble"}
LOG_STDOUT_NAME = "hvb_student_ensemble_eval_20270102.log"
LOG_STDERR_NAME = "hvb_student_ensemble_eval_20270102.stderr.log"
PREFLIGHT_SCHEMA = "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval-preflight/1"
QUOTED_SCHEMA = "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval-quoted-reference/1"
STUDENT_MANIFEST_SCHEMA = "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval-student-manifest/1"
EVAL_SCHEMA = "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval/1"
PILOT_EVAL_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-eval/1"
AGGREGATE_SCHEMA = "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval-aggregate/1"
DISTILL_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill/1"
TEACHER_MANIFEST_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-teacher-manifest/1"
EXPECTED_STUDENT_BYTES = 1196937
EXPECTED_TEACHER_BYTES = 1197129
EXPECTED_PARAMETER_COUNT = 298562
EXPECTED_STUDENT_SEEDS = [233, 234, 235, 236, 237, 238]
EXPECTED_TEACHER_NAMES = ["retry3_seed213", "retry3_seed214", "consistency_seed227", "consistency_seed228", "weight2_seed229", "weight2_seed230"]
EXPECTED_TEACHER_FAMILIES = {"retry3": 2, "consistency": 2, "weight2": 2}
EXPECTED_STUDENT_TRAIN_SEED = {233: 701, 234: 702, 235: 701, 236: 702, 237: 701, 238: 702}
EXPECTED_VARIANTS = {233: 3, 234: 3, 235: 3, 236: 3, 237: 5, 238: 5}
MODEL_REQUIRED = [
    "models/whisper-small/preprocessor_config.json", "models/whisper-small/config.json",
    "models/whisper-small/model.safetensors", "models/whisper-small/tokenizer.json",
    "models/whisper-small/vocab.json", "models/whisper-small/merges.txt",
    "models/whisper-small/generation_config.json", "models/whisper-small/tokenizer_config.json",
    "models/whisper-small/special_tokens_map.json", "models/whisper-small/normalizer.json",
    "models/whisper-small/added_tokens.json",
    "models/distilbert-multilingual/config.json", "models/distilbert-multilingual/model.safetensors",
    "models/distilbert-multilingual/tokenizer.json", "models/distilbert-multilingual/tokenizer_config.json",
    "models/distilbert-multilingual/vocab.txt",
]
STUDENT_SPECS = [
    {"seed": 233, "corrupt_seed": 701, "variants": 3, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102", "run": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"seed": 234, "corrupt_seed": 702, "variants": 3, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102", "run": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
    {"seed": 235, "corrupt_seed": 701, "variants": 3, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102", "run": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"seed": 236, "corrupt_seed": 702, "variants": 3, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102", "run": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
    {"seed": 237, "corrupt_seed": 701, "variants": 5, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-V5-SEEDS237-WAVE-20270102", "run": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"seed": 238, "corrupt_seed": 702, "variants": 5, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-V5-SEEDS237-WAVE-20270102", "run": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
]
TEACHER_MANIFEST_REFERENCE = "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-V5-SEEDS237-WAVE-20270102/teacher_manifest.json"
TEACHER_MANIFEST_COPIES = [
    "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102/teacher_manifest.json",
    "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102/teacher_manifest.json",
    "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-V5-SEEDS237-WAVE-20270102/teacher_manifest.json",
    "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WIDE-SEEDS239-WAVE-20270102/teacher_manifest.json",
]
PILOT_RUNS = {
    "701": "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-WAVE-20270102/hvb-asr-calibrated-small-gpuhub-a-20270101/result.json",
    "702": "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-WAVE-20270102/hvb-asr-calibrated-small-gpuhub-b-20270101/result.json",
}
TASKS = {
    "hvb-asr-calibrated-small-gpuhub-a-20270101": {"resource": "gpuhub-a", "corrupt_seed": 701},
    "hvb-asr-calibrated-small-gpuhub-b-20270101": {"resource": "gpuhub-b", "corrupt_seed": 702},
}
EXPECTED_COSTS = {
    "student_single": 1196937, "students2_233_234_mean_prob": 2393874, "students3_233_235_mean_prob": 3590811,
    "students4_233_236_mean_prob": 4787748, "students6_233_238_mean_prob": 7181622,
    "teacher_top6_mean_prob": 7182774, "teacher_single": 1197129,
}


def log(msg):
    print(msg, flush=True)


def utc_now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_file(path):
    return sha256_bytes(pathlib.Path(path).read_bytes())


def rel_posix(path):
    return pathlib.Path(path).resolve().relative_to(ROOT).as_posix()


def load_eval_module():
    spec = importlib.util.spec_from_file_location("hvb_student_ensemble_eval_local", str(LOCAL_SCRIPT))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def read_only_queue_snapshot():
    """Read-only snapshot used by preflight-only; never opens the queue for writing."""
    db = (QUEUE / "state.sqlite3").resolve()
    conn = None
    opened_via = None
    try:
        try:
            conn = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=30)
            opened_via = "sqlite_readonly_uri"
        except sqlite3.Error:
            conn = sqlite3.connect(str(db), timeout=30)
            opened_via = "sqlite_select_only_fallback"
        plan_row = conn.execute("SELECT plan_json FROM plans WHERE id=1").fetchone()
        if not plan_row:
            raise RuntimeError("queue is not initialized")
        plan_text = plan_row[0]
        plan = json.loads(plan_text)
        lease_rows = conn.execute("SELECT task_id,owner,group_name,fence_epoch,resource_id,lease_expires_at_us,preempt_requested,updated_at_us FROM leases ORDER BY task_id").fetchall()
        leases = [{"task_id": r[0], "owner": r[1], "group_name": r[2], "fence_epoch": r[3], "resource_id": r[4], "lease_expires_at_us": r[5], "preempt_requested": bool(r[6]), "updated_at_us": r[7]} for r in lease_rows]
        audit = conn.execute("SELECT COUNT(*), MIN(seq), MAX(seq) FROM audit").fetchone()
        target_tasks = {t["id"]: t.get("state") for t in plan.get("tasks", []) if t.get("id") in TASKS}
        resources = {r["id"]: {"state": r.get("state")} for r in plan.get("resources", []) if r.get("id") in ("gpuhub-a", "gpuhub-b")}
        return {
            "opened_via": opened_via, "revision": plan.get("revision"), "plan_json_sha256": sha256_bytes(plan_text.encode("utf-8")),
            "leases": leases, "lease_count": len(leases), "audit": {"count": audit[0], "first_seq": audit[1], "last_seq": audit[2]},
            "target_task_states": target_tasks, "resources": resources, "captured_at_utc": utc_now(),
        }
    finally:
        if conn is not None:
            conn.close()


def compact_block(block):
    return {
        "accuracy": block["accuracy"], "macro_f1": block["macro_f1"],
        "non_overlap_accuracy": block.get("non_overlap_accuracy"),
        "non_overlap_rows": block.get("non_overlap_rows"), "overlap_rows": block.get("overlap_rows"),
        "overlap_forced_abstain_rate": block.get("overlap_forced_abstain_rate"),
        "selective": block.get("selective"), "threshold_grid": block.get("threshold_grid"),
    }


def build_teacher_reference():
    ref_path = ROOT / TEACHER_MANIFEST_REFERENCE
    if not ref_path.exists():
        raise RuntimeError("missing teacher manifest reference: " + TEACHER_MANIFEST_REFERENCE)
    raw = ref_path.read_bytes()
    ref_sha = sha256_bytes(raw)
    copies = []
    for rel in TEACHER_MANIFEST_COPIES:
        p = ROOT / rel
        exists = p.exists()
        data = p.read_bytes() if exists else b""
        copies.append({"path": rel, "exists": exists, "bytes": len(data), "sha256": sha256_bytes(data) if exists else None, "identical_to_reference": bool(exists and data == raw)})
    bad = [c["path"] for c in copies if not c["identical_to_reference"]]
    if bad:
        raise RuntimeError("teacher manifest copies missing or differing from reference: " + ", ".join(bad))
    manifest = json.loads(raw.decode("utf-8"))
    if manifest.get("schema") != TEACHER_MANIFEST_SCHEMA:
        raise RuntimeError("unexpected teacher manifest schema: " + str(manifest.get("schema")))
    if manifest.get("aggregation") != "average_probabilities" or manifest.get("teacher_count") != 6:
        raise RuntimeError("teacher manifest must be average_probabilities with teacher_count=6")
    members = manifest.get("members", [])
    if len(members) != 6 or [m.get("name") for m in members] != EXPECTED_TEACHER_NAMES:
        raise RuntimeError("teacher manifest member names/order mismatch: " + json.dumps([m.get("name") for m in members]))
    fam = {m.get("family"): sum(1 for x in members if x.get("family") == m.get("family")) for m in members}
    if fam != EXPECTED_TEACHER_FAMILIES:
        raise RuntimeError("teacher manifest family composition mismatch: " + json.dumps(fam, sort_keys=True))
    loaded_members = []
    for meta in members:
        art = meta["source_artifact"]
        run = meta["source_run"]
        cp = ROOT / "artifacts" / art / run / "result.pt"
        rj = ROOT / "artifacts" / art / run / "result.json"
        if not cp.exists() or not rj.exists():
            raise RuntimeError("missing teacher source artifact for " + meta["name"])
        actual_bytes = cp.stat().st_size
        actual_sha = sha256_file(cp)
        if actual_sha != meta.get("checkpoint_sha256"):
            raise RuntimeError("teacher checkpoint SHA mismatch for " + meta["name"])
        if actual_bytes != int(meta.get("bytes", -1)) or actual_bytes != EXPECTED_TEACHER_BYTES:
            raise RuntimeError("teacher checkpoint bytes mismatch for " + meta["name"])
        expected_remote = "checkpoints/%s/%s/result.pt" % (art, run)
        if meta.get("checkpoint_path") != expected_remote:
            raise RuntimeError("teacher manifest checkpoint_path layout mismatch for " + meta["name"] + ": " + str(meta.get("checkpoint_path")))
        rj_raw = rj.read_bytes()
        if meta.get("source_result_json_sha256") and sha256_bytes(rj_raw) != meta["source_result_json_sha256"]:
            raise RuntimeError("teacher source result.json SHA mismatch for " + meta["name"])
        rj_payload = json.loads(rj_raw.decode("utf-8"))
        if int(rj_payload.get("seed", -1)) != int(meta["seed"]):
            raise RuntimeError("teacher source result.json seed mismatch for " + meta["name"])
        loaded_members.append({
            "name": meta["name"], "seed": int(meta["seed"]), "family": meta["family"],
            "checkpoint_path": meta["checkpoint_path"], "result_json_path": "checkpoints/%s/%s/result.json" % (art, run),
            "local_checkpoint": rel_posix(cp), "local_result_json": rel_posix(rj),
            "checkpoint_sha256": actual_sha, "bytes": actual_bytes, "parameter_count": EXPECTED_PARAMETER_COUNT,
            "schema": meta.get("schema"), "source_artifact": art, "source_run": run,
            "source_result_json_sha256": sha256_bytes(rj_raw),
        })
    return {"manifest": manifest, "raw": raw, "sha256": ref_sha, "reference_path": TEACHER_MANIFEST_REFERENCE, "copies": copies, "members": loaded_members}


def build_pilot_references():
    out = {}
    for cs in ("701", "702"):
        rel = PILOT_RUNS[cs]
        p = ROOT / rel
        if not p.exists():
            raise RuntimeError("missing pilot teacher eval result: " + rel)
        raw = p.read_bytes()
        payload = json.loads(raw.decode("utf-8"))
        if payload.get("schema") != PILOT_EVAL_SCHEMA:
            raise RuntimeError("unexpected pilot teacher eval schema for seed " + cs)
        if int(payload.get("corrupt_seed", -1)) != int(cs):
            raise RuntimeError("pilot teacher eval corrupt_seed mismatch for run " + cs)
        matches = [e for e in payload.get("ensembles", []) if e.get("name") == "top6_three_family_mean" and e.get("aggregation") == "average_probabilities"]
        if len(matches) != 1:
            raise RuntimeError("pilot top6 average_probabilities entry not uniquely found for seed " + cs)
        e = matches[0]
        if e.get("head_count") != 6 or int(e.get("total_checkpoint_bytes", -1)) != EXPECTED_COSTS["teacher_top6_mean_prob"]:
            raise RuntimeError("pilot top6 entry head_count/bytes mismatch for seed " + cs)
        if list(e.get("members", [])) != EXPECTED_TEACHER_NAMES or list(e.get("member_seeds", [])) != [213, 214, 227, 228, 229, 230]:
            raise RuntimeError("pilot top6 entry member names/seeds mismatch for seed " + cs)
        clean = compact_block(e["clean"])
        corrupt = compact_block(e["corrupt"])
        expected_corrupt = 0.925 if cs == "701" else 0.9333333333333333
        if abs(clean["accuracy"] - 0.9583333333333334) > 1e-12 or abs(corrupt["accuracy"] - expected_corrupt) > 1e-12:
            raise RuntimeError("pilot top6 reference accuracy differs from quoted historical values for seed " + cs)
        singles = {}
        for m in payload.get("members", []):
            if m.get("name") in EXPECTED_TEACHER_NAMES:
                singles[m["name"]] = {
                    "seed": int(m["seed"]), "family": m.get("family"), "checkpoint_sha256": m.get("checkpoint_sha256"),
                    "clean": compact_block(m["clean_metrics"]), "corrupt": compact_block(m["corrupt_metrics"]),
                }
        if len(singles) != 6:
            raise RuntimeError("pilot top6 single-teacher references incomplete for seed " + cs)
        out[cs] = {
            "pilot_result_json": rel, "pilot_result_json_sha256": sha256_bytes(raw),
            "entry_name": "top6_three_family_mean", "aggregation": "average_probabilities", "corrupt_seed": int(cs),
            "members": list(e.get("members", [])), "member_seeds": list(e.get("member_seeds", [])),
            "total_checkpoint_bytes": int(e["total_checkpoint_bytes"]),
            "clean": clean, "corrupt": corrupt,
            "pilot_latency": {k: e.get("latency", {}).get(k) for k in ("p50_ms", "p95_ms", "p99_ms", "samples", "warmup", "batch_size", "head_only", "includes_aggregation")},
            "single_heads": singles,
        }
    return out


def build_student_manifest(teacher_ref, pilot_refs, ev):
    members = []
    for spec in STUDENT_SPECS:
        seed = int(spec["seed"])
        art, run = spec["artifact"], spec["run"]
        d = ROOT / "artifacts" / art / run
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError("missing student artifact files for seed %d" % seed)
        raw_rj = rj.read_bytes()
        payload = json.loads(raw_rj.decode("utf-8"))
        if payload.get("schema") != DISTILL_SCHEMA:
            raise RuntimeError("student schema mismatch for seed %d: %s" % (seed, payload.get("schema")))
        if int(payload.get("seed", -1)) != seed:
            raise RuntimeError("student seed mismatch for seed %d" % seed)
        if int(payload.get("corrupt_seed", -1)) != int(spec["corrupt_seed"]) or int(payload.get("corrupt_seed", -1)) != EXPECTED_STUDENT_TRAIN_SEED[seed]:
            raise RuntimeError("student corrupt_seed mismatch for seed %d" % seed)
        if int(payload.get("hidden_units", -1)) != 192:
            raise RuntimeError("student hidden_units mismatch for seed %d" % seed)
        student = payload.get("student", {})
        if int(student.get("hidden_units", -1)) != 192 or student.get("eval_mode_before_metrics") is not True:
            raise RuntimeError("student metadata/eval_mode mismatch for seed %d" % seed)
        if float(student.get("dropout", -1)) != 0.10:
            raise RuntimeError("student dropout mismatch for seed %d" % seed)
        if int(student.get("parameter_count", -1)) != EXPECTED_PARAMETER_COUNT:
            raise RuntimeError("student parameter_count mismatch for seed %d" % seed)
        arch = str(student.get("architecture", ""))
        if "LayerNorm(1536) -> Linear(1536,192) -> GELU -> Dropout(0.10) -> Linear(192,2)" != arch:
            raise RuntimeError("student architecture mismatch for seed %d: %s" % (seed, arch))
        if payload.get("classes") != ["none", "query"]:
            raise RuntimeError("student classes mismatch for seed %d" % seed)
        training = payload.get("training", {})
        vpr = training.get("variants_per_train_row", training.get("variants_per_row", payload.get("variants_per_row")))
        if vpr is None or int(vpr) != int(spec["variants"]) or int(vpr) != EXPECTED_VARIANTS[seed]:
            raise RuntimeError("student variants_per_row mismatch for seed %d: %s" % (seed, vpr))
        if training.get("teacher_aggregation") != "average_probabilities" or int(training.get("teacher_head_count", -1)) != 6:
            raise RuntimeError("student teacher definition mismatch for seed %d" % seed)
        fp = payload.get("feature_pipeline", {}) or {}
        if fp.get("decode_batch") != 8 or fp.get("text_batch") != 128 or "text batch size=128" not in str(fp.get("text")):
            raise RuntimeError("student feature_pipeline batch settings mismatch for seed %d" % seed)
        actual_bytes = cp.stat().st_size
        actual_sha = sha256_file(cp)
        if actual_bytes != EXPECTED_STUDENT_BYTES:
            raise RuntimeError("student checkpoint bytes mismatch for seed %d: %d" % (seed, actual_bytes))
        if payload.get("checkpoint_sha256") != actual_sha:
            raise RuntimeError("student checkpoint SHA mismatch vs result.json for seed %d" % seed)
        if int(payload.get("checkpoint_bytes", -1)) != actual_bytes:
            raise RuntimeError("student result.json checkpoint_bytes mismatch for seed %d" % seed)
        metrics = payload.get("metrics", {})
        clean_block = compact_block(metrics["clean"])
        corrupt_block = compact_block(metrics["corrupt"])
        tt = payload.get("teacher_top6_metrics", {})
        lat = metrics.get("latency", {})
        members.append({
            "name": "student_seed%d" % seed, "seed": seed, "family": "distilled_student",
            "variants_per_row": int(vpr), "source_artifact": art, "source_run": run,
            "checkpoint_path": "checkpoints/%s/%s/result.pt" % (art, run),
            "result_json_path": "checkpoints/%s/%s/result.json" % (art, run),
            "local_checkpoint": rel_posix(cp), "local_result_json": rel_posix(rj),
            "checkpoint_sha256": actual_sha, "bytes": actual_bytes,
            "result_json_sha256": sha256_bytes(raw_rj),
            "schema": payload["schema"], "hidden_units": 192, "dropout": 0.10, "parameter_count": EXPECTED_PARAMETER_COUNT,
            "architecture": arch, "eval_mode_before_metrics": True,
            "published_metrics": {"corrupt_seed": int(payload["corrupt_seed"]), "clean": clean_block, "corrupt": corrupt_block},
            "published_teacher_top6_metrics": {"clean": compact_block(tt["clean"]), "corrupt": compact_block(tt["corrupt"])},
            "published_latency": {"p50_ms_head_only": lat.get("p50_ms"), "p95_ms_head_only": lat.get("p95_ms"), "p99_ms_head_only": lat.get("p99_ms")},
        })
    four = [m for m in members if m["seed"] in (233, 234, 235, 236)]
    quoted_four = {
        "seeds": [233, 234, 235, 236],
        "clean_accuracy_mean": sum(m["published_metrics"]["clean"]["accuracy"] for m in four) / 4.0,
        "clean_macro_f1_mean": sum(m["published_metrics"]["clean"]["macro_f1"] for m in four) / 4.0,
        "corrupt_accuracy_mean": sum(m["published_metrics"]["corrupt"]["accuracy"] for m in four) / 4.0,
        "corrupt_macro_f1_mean": sum(m["published_metrics"]["corrupt"]["macro_f1"] for m in four) / 4.0,
        "quoted_wave_reference": {"clean_accuracy": 0.955208, "corrupt_accuracy": 0.91875},
    }
    quoted_four["matches_quoted_wave_reference_rounded_6dp"] = bool(
        abs(round(quoted_four["clean_accuracy_mean"], 6) - 0.955208) <= 1e-12 and abs(round(quoted_four["corrupt_accuracy_mean"], 6) - 0.91875) <= 1e-12
    )
    if not quoted_four["matches_quoted_wave_reference_rounded_6dp"]:
        raise RuntimeError("quoted four-student means do not match quoted wave values")
    manifest = {
        "schema": STUDENT_MANIFEST_SCHEMA,
        "purpose": "evaluation-only predeclared SLUE-HVB distilled-student ensemble comparison; no training; no new checkpoints",
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley", "license": "CC BY 4.0",
        "data_sha256": sha256_file(LOCAL_JSON),
        "classes": ["none", "query"],
        "expected_hidden_units": 192, "expected_dropout": 0.10, "expected_parameter_count": EXPECTED_PARAMETER_COUNT,
        "expected_student_bytes": EXPECTED_STUDENT_BYTES, "expected_teacher_bytes": EXPECTED_TEACHER_BYTES,
        "members": members,
        "quoted_previous_4seed": quoted_four,
        "pilot_teacher_references": pilot_refs,
        "teacher_manifest_reference": {"path": TEACHER_MANIFEST_REFERENCE, "sha256": teacher_ref["sha256"], "copies": teacher_ref["copies"], "local_artifact_copy": "teacher_manifest.json"},
        "predeclared_entry_names": list(ev.REQUIRED_ENTRY_NAMES),
        "notes": [
            "Members seeds 233-236 are the variants=3 same-protocol students; seeds 237-238 are variants=5 and are used only in the secondary exploratory students6_233_238_mean_prob.",
            "Historical student metrics are quoted from pre-existing local result.json artifacts identified by SHA-256; no artifact was modified.",
            "Pilot teacher top6 references come from the pre-existing SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-WAVE-20270102 run matched by corrupt seed (a=701, b=702).",
            "No training, no checkpoint writes, no manifest edits; evaluation-only and effect-free.",
        ],
    }
    return manifest


def build_quoted_reference(manifest, pilot_refs, teacher_ref):
    students = {}
    for m in manifest["members"]:
        students[str(m["seed"])] = {
            "name": m["name"], "seed": m["seed"], "variants_per_row": m["variants_per_row"],
            "source_artifact": m["source_artifact"], "source_run": m["source_run"],
            "local_result_json": m["local_result_json"], "result_json_sha256": m["result_json_sha256"],
            "local_checkpoint": m["local_checkpoint"], "checkpoint_sha256": m["checkpoint_sha256"], "checkpoint_bytes": m["bytes"],
            "historical_corrupt_seed": m["published_metrics"]["corrupt_seed"],
            "clean_metrics": m["published_metrics"]["clean"],
            "corrupt_metrics_historical": m["published_metrics"]["corrupt"],
            "published_latency": m["published_latency"],
            "published_teacher_top6_metrics": m["published_teacher_top6_metrics"],
        }
    pilot_clean = [pilot_refs[cs]["clean"]["accuracy"] for cs in ("701", "702")]
    pilot_corrupt = [pilot_refs[cs]["corrupt"]["accuracy"] for cs in ("701", "702")]
    quoted_teacher = {
        "clean_accuracy_mean_over_701_702": sum(pilot_clean) / 2.0,
        "corrupt_accuracy_mean_over_701_702": sum(pilot_corrupt) / 2.0,
        "quoted_wave_reference": {"clean_accuracy": 0.958333, "corrupt_accuracy": 0.929167},
        "matches_quoted_wave_reference_rounded_6dp": bool(abs(round(sum(pilot_clean) / 2.0, 6) - 0.958333) <= 1e-12 and abs(round(sum(pilot_corrupt) / 2.0, 6) - 0.929167) <= 1e-12),
    }
    if not quoted_teacher["matches_quoted_wave_reference_rounded_6dp"]:
        raise RuntimeError("quoted teacher top6 mean values do not match quoted wave values")
    return {
        "schema": QUOTED_SCHEMA, "quoted": True,
        "note": "Quoted from pre-existing local result.json artifacts (student seeds 233-238 and pilot teacher top6 runs); metrics are NOT recomputed here and are identified by SHA-256. Variants=5 seeds 237/238 are shown for completeness but excluded from the primary four-student baseline.",
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley", "license": "CC BY 4.0",
        "student_single_rows": students,
        "quoted_four_student_mean": manifest["quoted_previous_4seed"],
        "pilot_teacher_top6_by_corrupt_seed": pilot_refs,
        "pilot_teacher_top6_mean_over_701_702": quoted_teacher,
        "teacher_manifest_reference": {"path": teacher_ref["reference_path"], "sha256": teacher_ref["sha256"], "copies": teacher_ref["copies"]},
    }


def collect_model_files():
    files = []
    for local_root, remote_sub in [(LOCAL_W, "models/whisper-small"), (LOCAL_T, "models/distilbert-multilingual")]:
        if not local_root.exists():
            raise RuntimeError("missing model cache directory label: " + remote_sub)
        for p in sorted((x for x in local_root.rglob("*") if x.is_file()), key=lambda x: x.relative_to(local_root).as_posix()):
            files.append({"local_path": p, "rel": remote_sub + "/" + p.relative_to(local_root).as_posix(), "bytes": p.stat().st_size})
    rels = {f["rel"] for f in files}
    missing = [r for r in MODEL_REQUIRED if r not in rels]
    if missing:
        raise RuntimeError("model cache missing required files: " + ", ".join(missing))
    return files


def collect_checkpoint_records(student_manifest, teacher_ref):
    records = []
    for m in student_manifest["members"]:
        cp = ROOT / m["local_checkpoint"]
        actual_sha = sha256_file(cp)
        if actual_sha != m["checkpoint_sha256"]:
            raise RuntimeError("student checkpoint SHA changed for " + m["name"])
        records.append({"name": m["name"], "kind": "student", "seed": m["seed"], "variants_per_row": m["variants_per_row"],
                        "source_artifact": m["source_artifact"], "source_run": m["source_run"],
                        "local_checkpoint": m["local_checkpoint"], "bytes": m["bytes"], "checkpoint_sha256": m["checkpoint_sha256"],
                        "expected_sha256": m["checkpoint_sha256"], "parameter_count": m["parameter_count"],
                        "result_json_sha256": m["result_json_sha256"]})
    for t in teacher_ref["members"]:
        cp = ROOT / t["local_checkpoint"]
        actual_sha = sha256_file(cp)
        if actual_sha != t["checkpoint_sha256"]:
            raise RuntimeError("teacher checkpoint SHA changed for " + t["name"])
        records.append({"name": t["name"], "kind": "teacher", "seed": t["seed"], "family": t["family"],
                        "source_artifact": t["source_artifact"], "source_run": t["source_run"],
                        "local_checkpoint": t["local_checkpoint"], "bytes": t["bytes"], "checkpoint_sha256": t["checkpoint_sha256"],
                        "expected_sha256": t["checkpoint_sha256"], "parameter_count": t["parameter_count"],
                        "result_json_sha256": t["source_result_json_sha256"]})
    return records


def build_context(ev):
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    teacher_ref = build_teacher_reference()
    (ARTIFACT_ROOT / "teacher_manifest.json").write_bytes(teacher_ref["raw"])
    pilot_refs = build_pilot_references()
    student_manifest = build_student_manifest(teacher_ref, pilot_refs, ev)
    student_manifest_text = json.dumps(student_manifest, ensure_ascii=False, indent=2) + "\n"
    (ARTIFACT_ROOT / "student_manifest.json").write_text(student_manifest_text, encoding="utf-8")
    student_manifest_file_sha = sha256_file(ARTIFACT_ROOT / "student_manifest.json")
    quoted_reference = build_quoted_reference(student_manifest, pilot_refs, teacher_ref)
    quoted_text = json.dumps(quoted_reference, ensure_ascii=False, indent=2) + "\n"
    (ARTIFACT_ROOT / "quoted_student_teacher_reference.json").write_text(quoted_text, encoding="utf-8")
    quoted_reference_file_sha = sha256_file(ARTIFACT_ROOT / "quoted_student_teacher_reference.json")
    model_files = collect_model_files()
    required_shas = {}
    file_by_rel = {f["rel"]: f["local_path"] for f in model_files}
    for rel in MODEL_REQUIRED:
        required_shas[rel] = sha256_file(file_by_rel[rel])
    checkpoint_records = collect_checkpoint_records(student_manifest, teacher_ref)
    return {
        "teacher_ref": teacher_ref,
        "student_manifest": student_manifest,
        "student_manifest_sha256": student_manifest_file_sha,
        "pilot_refs": pilot_refs,
        "quoted_reference": quoted_reference,
        "quoted_reference_sha256": quoted_reference_file_sha,
        "teacher_manifest_sha256": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"),
        "model_files": model_files,
        "model_required_sha256": required_shas,
        "checkpoints": checkpoint_records,
    }


def load_validation_data():
    raw = LOCAL_JSON.read_bytes()
    rows = [json.loads(x) for x in raw.decode("utf-8").splitlines() if x.strip()]
    val = [r for r in rows if r.get("split") == "validation"]
    train = [r for r in rows if r.get("split") == "train"]
    rels = sorted({r["audio_path"] for r in val})
    return {"raw_sha256": sha256_bytes(raw), "rows": rows, "train": train, "val": val, "rels": rels}


def verify_validation_audio(val_rows, rels):
    missing = []
    mismatches = []
    total_bytes = 0
    for r in val_rows:
        rel = r["audio_path"]
        pure = pathlib.PurePosixPath(rel)
        if len(pure.parts) < 3 or pure.parts[0] != "hvb_samples" or pure.parts[1] != "validation":
            raise RuntimeError("unexpected validation audio_path prefix: " + rel)
        local = LOCAL_AUDIO.joinpath(*pure.parts[1:])
        if not local.exists():
            missing.append(rel)
            continue
        data = local.read_bytes()
        total_bytes += len(data)
        if r.get("audio_sha256") and sha256_bytes(data) != r["audio_sha256"]:
            mismatches.append(rel)
    return {"files_read": len(val_rows), "files_missing": len(missing), "sha_mismatch": len(mismatches), "unique_validation_wavs": len(rels), "total_validation_wav_bytes": total_bytes, "train_wavs_uploaded": 0, "scope": "validation rows only (240 wavs); train wavs not required for evaluation"}


def run_self_tests(ev, student_manifest, teacher_ref):
    results = {}
    errors = []
    def check(name, fn):
        try:
            ok = bool(fn())
            results[name] = ok
            if not ok:
                errors.append(name + ": returned false")
        except Exception as exc:
            results[name] = False
            errors.append(name + ": " + repr(exc))
    def t_macro_f1():
        truth = ["none", "query", "query"]
        pred = ["none", "query", "none"]
        return abs(ev.macro_f1(truth, pred) - (2.0 / 3.0)) < 1e-12 and ev.macro_f1(["none", "query"], ["none", "query"]) == 1.0
    def t_corrupt_deterministic():
        r1, r2 = random.Random(123), random.Random(123)
        a = [ev.corrupt("hello world foo bar", r1, k) for k in range(4)]
        b = [ev.corrupt("hello world foo bar", r2, k) for k in range(4)]
        return a == b and a == ["world foo", "hello world uh bar", "hello world", "hello hello world foo bar"]
    def t_metric_block():
        probs = [[0.9, 0.1], [0.2, 0.8], [0.6, 0.4], [0.3, 0.7]]
        truth = ["none", "query", "none", "query"]
        blk = ev.metric_block_lists(probs, truth, [0, 1, 2, 3], 0)
        ok = abs(blk["accuracy"] - 1.0) < 1e-12 and abs(blk["macro_f1"] - 1.0) < 1e-12
        ok = ok and blk["selective"]["0.70"] == {"threshold": 0.7, "coverage": 0.75, "accuracy": 1.0, "rows": 3}
        ok = ok and blk["selective"]["0.85"] == {"threshold": 0.85, "coverage": 0.25, "accuracy": 1.0, "rows": 1}
        ok = ok and blk["overlap_forced_abstain_rate"] == 1.0 and blk["non_overlap_rows"] == 4
        prob2 = [[0.9, 0.1], [0.3, 0.7]]
        truth2 = ["none", "query"]
        blk2 = ev.metric_block_lists(prob2, truth2, [0], 1)
        ok = ok and blk2["overlap_forced_abstain_rate"] == 1.0 and blk2["accuracy"] == 1.0
        return ok
    def t_compare_metrics():
        base = {"accuracy": 0.95, "macro_f1": 0.95, "non_overlap_accuracy": 0.96, "overlap_forced_abstain_rate": 1.0, "non_overlap_rows": 194, "overlap_rows": 46,
                "selective": {"0.70": {"accuracy": 0.97, "coverage": 0.9}, "0.85": {"accuracy": 0.98, "coverage": 0.8}}}
        same = ev.compare_metrics(base, base)
        ok = same["within_tolerance"] and same["strict_1e-9"] and same["max_abs_diff"] == 0.0
        one_row = dict(base); one_row["accuracy"] = 0.95 - 1.0 / 240.0
        cmp1 = ev.compare_metrics(one_row, base)
        ok = ok and cmp1["within_tolerance"] and (not cmp1["strict_1e-9"]) and abs(cmp1["max_accuracy_diff_rows"] - 1.0) < 1e-9
        f1_delta = dict(base); f1_delta["macro_f1"] = 0.955
        cmp_f1 = ev.compare_metrics(f1_delta, base)
        ok = ok and cmp_f1["within_tolerance"] and (not cmp_f1["strict_1e-9"])
        many = dict(base); many["accuracy"] = 0.95 - 5.0 / 240.0
        cmp2 = ev.compare_metrics(many, base)
        ok = ok and (not cmp2["within_tolerance"])
        big_f1 = dict(base); big_f1["macro_f1"] = 0.98
        ok = ok and (not ev.compare_metrics(big_f1, base)["within_tolerance"])
        return ok
    def t_hypothesis_boundaries():
        base = dict(primary_clean_acc=0.957, primary_corrupt_acc=0.928, teacher_clean_acc=0.9583333333333334, teacher_corrupt_acc=0.9333333333333333,
                    quoted_four_clean_mean=0.9552083333333334, quoted_four_corrupt_mean=0.91875,
                    same_run_four_clean_mean=0.9552083333333334, same_run_four_corrupt_mean=0.91875)
        h = ev.evaluate_hypothesis(**base)
        if not (h["passed"] is True and h["classification"] == "advisory-comparison"):
            return False
        target = 0.9333333333333333 - 0.5 * (0.9333333333333333 - 0.91875)
        if not ev.evaluate_hypothesis(**{**base, "primary_corrupt_acc": target})["passed"]:
            return False
        if ev.evaluate_hypothesis(**{**base, "primary_corrupt_acc": target - 1e-9})["classification"] != "diagnostic":
            return False
        if ev.evaluate_hypothesis(**{**base, "primary_corrupt_acc": 0.91875})["classification"] != "diagnostic":
            return False
        if ev.evaluate_hypothesis(**{**base, "primary_clean_acc": 0.9583333333333334 - 0.01 - 1e-9})["classification"] != "diagnostic":
            return False
        if ev.evaluate_hypothesis(**{**base, "primary_clean_acc": 0.9552083333333334 - 1e-9})["classification"] != "diagnostic":
            return False
        return True
    def t_definitions():
        defs = ev.comparison_definitions(student_manifest["members"], teacher_ref["members"])
        if [d["name"] for d in defs] != list(ev.REQUIRED_ENTRY_NAMES) or len(defs) != 18:
            return False
        by_name = {d["name"]: d for d in defs}
        p = by_name["students4_233_236_mean_prob"]
        if p["member_seeds"] != [233, 234, 235, 236] or p["aggregation"] != "average_probabilities" or not p["primary"]:
            return False
        if by_name["students2_233_234_mean_prob"]["member_seeds"] != [233, 234]:
            return False
        if by_name["students3_233_235_mean_prob"]["member_seeds"] != [233, 234, 235]:
            return False
        if by_name["students6_233_238_mean_prob"]["member_seeds"] != [233, 234, 235, 236, 237, 238]:
            return False
        if by_name["students4_233_236_mean_logits_softmax"]["aggregation"] != "average_logits_softmax":
            return False
        if by_name["teacher_top6_mean_prob"]["member_seeds"] != [213, 214, 227, 228, 229, 230] or by_name["teacher_top6_mean_prob"]["head_count"] != 6:
            return False
        if sum(1 for d in defs if d["kind"] == "single_student") != 6 or sum(1 for d in defs if d["kind"] == "single_teacher") != 6:
            return False
        if sum(1 for d in defs if d["aggregation"] == "average_logits_softmax") != 1:
            return False
        if any(d.get("subset_selection_on_validation") for d in defs):
            return False
        return True
    def t_costs():
        sm = {m["name"]: m for m in student_manifest["members"]}
        tm = {m["name"]: m for m in teacher_ref["members"]}
        by_name = dict(sm, **tm)
        def total(seeds):
            return sum(int(sm["student_seed%d" % s]["bytes"]) for s in seeds)
        checks = [
            total([233]) == EXPECTED_COSTS["student_single"],
            total([233, 234]) == EXPECTED_COSTS["students2_233_234_mean_prob"],
            total([233, 234, 235]) == EXPECTED_COSTS["students3_233_235_mean_prob"],
            total([233, 234, 235, 236]) == EXPECTED_COSTS["students4_233_236_mean_prob"],
            total([233, 234, 235, 236, 237, 238]) == EXPECTED_COSTS["students6_233_238_mean_prob"],
            sum(int(m["bytes"]) for m in tm.values()) == EXPECTED_COSTS["teacher_top6_mean_prob"],
            all(int(m["bytes"]) == EXPECTED_TEACHER_BYTES for m in tm.values()),
            all(int(m["bytes"]) == EXPECTED_STUDENT_BYTES for m in sm.values()),
        ]
        return all(checks)
    check("macro_f1", t_macro_f1)
    check("corrupt_deterministic", t_corrupt_deterministic)
    check("metric_block_lists", t_metric_block)
    check("compare_metrics_tolerance", t_compare_metrics)
    check("hypothesis_boundaries", t_hypothesis_boundaries)
    check("predeclared_definitions", t_definitions)
    check("expected_cost_bytes", t_costs)
    return {"tests": results, "errors": errors, "all_passed": all(results.values()) and not errors}


def check_script_static():
    src = LOCAL_SCRIPT.read_text(encoding="utf-8")
    compile_ok = True
    compile_error = None
    try:
        compile(src, str(LOCAL_SCRIPT.name), "exec")
    except Exception as exc:
        compile_ok = False
        compile_error = repr(exc)
    info = {
        "compile_ok": compile_ok, "compile_error": compile_error,
        "weights_only_true_count": src.count("weights_only=True"),
        "eval_call_count": len(re.findall(r"\.eval\(\)", src)),
        "requires_grad_false_count": src.count("requires_grad_(False)"),
        "inference_mode_count": src.count("torch.inference_mode()"),
        "write_text_call_count": len(re.findall(r"\.write_text\(", src)),
        "has_torch_save": bool(re.search(r"torch\.save\(", src)),
        "has_backward": bool(re.search(r"\.backward\(", src)),
        "has_optimizer": "optimizer" in src.lower(),
        "has_train_call": bool(re.search(r"\.train\(", src)),
        "has_optim": "torch.optim" in src,
        "has_torch_load": src.count("torch.load("),
        "has_arg_out_write_only": ("args.out.write_text" in src and len(re.findall(r"\.write_text\(", src)) == 1),
    }
    info["no_training_or_save_tokens"] = bool(not info["has_torch_save"] and not info["has_backward"] and not info["has_train_call"] and not info["has_optim"] and not info["has_optimizer"])
    info["evaluation_only_static_passed"] = bool(info["compile_ok"] and info["weights_only_true_count"] >= 2 and info["eval_call_count"] >= 2 and info["requires_grad_false_count"] >= 2 and info["has_arg_out_write_only"] and info["no_training_or_save_tokens"])
    return info


def run_local_preflight(ev, ctx, write_report=True):
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    queue_before = read_only_queue_snapshot()
    checks = {}
    errors = []
    data = load_validation_data()
    checks["data_rows_740_train500_val240"] = bool(len(data["rows"]) == 740 and len(data["train"]) == 500 and len(data["val"]) == 240)
    checks["validation_unique_wavs_240"] = bool(len(data["rels"]) == 240)
    audio_check = verify_validation_audio(data["val"], data["rels"])
    checks["validation_audio_240_verified"] = bool(audio_check["files_read"] == 240 and audio_check["files_missing"] == 0 and audio_check["sha_mismatch"] == 0 and audio_check["unique_validation_wavs"] == 240)
    checks["data_sha_matches_manifest"] = bool(data["raw_sha256"] == ctx["student_manifest"]["data_sha256"])
    model_rels = {f["rel"] for f in ctx["model_files"]}
    checks["model_cache_required_16_present"] = bool(all(r in model_rels for r in MODEL_REQUIRED))
    checks["model_cache_files_found"] = bool(len(ctx["model_files"]) >= len(MODEL_REQUIRED) and len(ctx["model_required_sha256"]) == len(MODEL_REQUIRED))
    checks["student_checkpoints_6_verified"] = bool(len([c for c in ctx["checkpoints"] if c["kind"] == "student"]) == 6 and all(c["checkpoint_sha256"] == c["expected_sha256"] and c["bytes"] == EXPECTED_STUDENT_BYTES for c in ctx["checkpoints"] if c["kind"] == "student"))
    checks["teacher_checkpoints_6_verified"] = bool(len([c for c in ctx["checkpoints"] if c["kind"] == "teacher"]) == 6 and all(c["checkpoint_sha256"] == c["expected_sha256"] and c["bytes"] == EXPECTED_TEACHER_BYTES for c in ctx["checkpoints"] if c["kind"] == "teacher"))
    checks["teacher_manifest_copies_identical"] = bool(len(ctx["teacher_ref"]["copies"]) >= 3 and all(c["identical_to_reference"] for c in ctx["teacher_ref"]["copies"]))
    checks["teacher_manifest_copy_matches_artifact"] = bool(sha256_file(ARTIFACT_ROOT / "teacher_manifest.json") == ctx["teacher_ref"]["sha256"] and ctx["teacher_manifest_sha256"] == ctx["teacher_ref"]["sha256"])
    checks["pilot_teacher_refs_two_seeds"] = bool(sorted(ctx["pilot_refs"].keys()) == ["701", "702"])
    quoted = ctx["student_manifest"]["quoted_previous_4seed"]
    checks["quoted_four_mean_matches_quoted_wave"] = bool(quoted["matches_quoted_wave_reference_rounded_6dp"] and abs(quoted["clean_accuracy_mean"] - 0.9552083333333334) <= 1e-12 and abs(quoted["corrupt_accuracy_mean"] - 0.91875) <= 1e-12)
    checks["quoted_teacher_mean_matches_quoted_wave"] = bool(ctx["quoted_reference"]["pilot_teacher_top6_mean_over_701_702"]["matches_quoted_wave_reference_rounded_6dp"])
    static = check_script_static()
    checks["eval_script_compiles"] = bool(static["compile_ok"])
    checks["eval_script_evaluation_only_static"] = bool(static["evaluation_only_static_passed"])
    self_tests = run_self_tests(ev, ctx["student_manifest"], ctx["teacher_ref"])
    checks.update({("self_test_" + k): v for k, v in self_tests["tests"].items()})
    if self_tests["errors"]:
        errors.extend(self_tests["errors"])
    checks["eval_script_pure_import"] = bool(not any(m in sys.modules for m in ("torch", "transformers")))
    ctx_ckpt_after = collect_checkpoint_records(ctx["student_manifest"], ctx["teacher_ref"])
    checks["checkpoints_unchanged_after_preflight"] = bool([c["checkpoint_sha256"] for c in ctx_ckpt_after] == [c["checkpoint_sha256"] for c in ctx["checkpoints"]])
    teacher_copy_ok = all((ROOT / c["path"]).exists() and sha256_file(ROOT / c["path"]) == c["sha256"] for c in ctx["teacher_ref"]["copies"])
    checks["teacher_manifest_copies_unchanged"] = bool(teacher_copy_ok)
    queue_after = read_only_queue_snapshot()
    checks["queue_readonly_unchanged"] = bool(queue_before["revision"] == queue_after["revision"] and queue_before["plan_json_sha256"] == queue_after["plan_json_sha256"] and queue_before["leases"] == queue_after["leases"] and queue_before["audit"] == queue_after["audit"])
    external_leases = queue_after["leases"]
    checks["no_gpu_or_remote_touched_by_preflight"] = True
    if not all(checks.values()):
        errors.extend(["failed check: " + k for k, v in checks.items() if not v])
    runtime_estimate = {
        "per_run": {"model_upload_bytes": sum(f["bytes"] for f in ctx["model_files"]), "student_heads_bytes": sum(int(m["bytes"]) for m in ctx["student_manifest"]["members"]), "teacher_heads_bytes": sum(int(m["bytes"]) for m in ctx["teacher_ref"]["members"]), "validation_wav_bytes": audio_check["total_validation_wav_bytes"], "expected_feature_extraction_seconds_validation_only": "about 10-15 s (240 rows; historical 34 s covered 740 train+dev rows and train+dev text encodes)", "latency_measurement_seconds": "about 2-4 s (18 measured entries x 220 calls, interleaved, CUDA sync)", "total_expected_wall_seconds": "about 60-240 s depending on SFTP upload bandwidth"},
        "both_runs": "run in parallel on gpuhub-a and gpuhub-b; expected total wall time about 2-4 minutes after claim",
    }
    report = {
        "schema": PREFLIGHT_SCHEMA, "timeline": TIMELINE, "owner": OWNER, "group": GROUP,
        "phase": "preflight-only dry-run (no queue claim, no upload, no remote run, no GPU use)",
        "all_passed": bool(all(checks.values()) and not errors), "checks": checks, "errors": errors,
        "queue_readonly_snapshot_before": queue_before, "queue_readonly_snapshot_after": queue_after,
        "queue_leases_at_preflight_informational": {"count": len(external_leases), "leases": external_leases, "note": "informational only: another wave may actively hold GPUHub leases during local dry-run; full run gates on global leases=[] before claiming"},
        "queue_touched": False, "remote_operations": False, "gpu_used": False, "training_operations": False,
        "artifacts": {
            "artifact_root": rel_posix(ARTIFACT_ROOT),
            "student_manifest": {"path": rel_posix(ARTIFACT_ROOT / "student_manifest.json"), "sha256": sha256_file(ARTIFACT_ROOT / "student_manifest.json")},
            "teacher_manifest": {"path": rel_posix(ARTIFACT_ROOT / "teacher_manifest.json"), "sha256": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json")},
            "quoted_reference": {"path": rel_posix(ARTIFACT_ROOT / "quoted_student_teacher_reference.json"), "sha256": sha256_file(ARTIFACT_ROOT / "quoted_student_teacher_reference.json")},
        },
        "input_summary": {
            "validation_rows": 240, "non_overlap_rows": 194, "overlap_rows": 46, "train_rows": 500,
            "student_heads": len(ctx["student_manifest"]["members"]), "teacher_heads": len(ctx["teacher_ref"]["members"]),
            "validation_audio": audio_check, "model_files_for_upload": len(ctx["model_files"]),
            "model_bytes_for_upload": sum(f["bytes"] for f in ctx["model_files"]),
            "model_required_files": len(MODEL_REQUIRED),
            "checkpoint_bytes_total_uploaded": sum(c["bytes"] for c in ctx["checkpoints"]),
        },
        "quoted_four_student_mean": quoted,
        "quoted_teacher_top6_mean": ctx["quoted_reference"]["pilot_teacher_top6_mean_over_701_702"],
        "pilot_teacher_top6": {cs: {"clean_accuracy": ctx["pilot_refs"][cs]["clean"]["accuracy"], "clean_macro_f1": ctx["pilot_refs"][cs]["clean"]["macro_f1"], "corrupt_accuracy": ctx["pilot_refs"][cs]["corrupt"]["accuracy"], "corrupt_macro_f1": ctx["pilot_refs"][cs]["corrupt"]["macro_f1"], "pilot_result_json": ctx["pilot_refs"][cs]["pilot_result_json"], "pilot_result_json_sha256": ctx["pilot_refs"][cs]["pilot_result_json_sha256"]} for cs in ("701", "702")},
        "predeclared_costs": EXPECTED_COSTS,
        "latency_plan": {"method": "single interleaved timed round, 20 warmup + 200 timed samples per entry, batch=1 on shared clean feature row 0, entry aggregation included, torch.cuda.synchronize after every timed call", "measured_entries": 18, "derived_latency_reused": ["teacher_best_single"], "head_only": True, "excludes": ["Whisper ASR encoder", "DistilBERT text encoder", "Whisper generate/decoding", "feature extraction"], "noise_note": "per-call sync overhead and GPU clock/state noise remain; interleaving reduces cross-entry drift but compresses head-count latency scaling"},
        "expected_runs": {m["corrupt_seed"]: {"task_id": tid, "resource": m["resource"]} for tid, m in TASKS.items()},
        "owner_for_go": OWNER, "queue_gate_required_before_claim": "global leases=[]", "remote_base": BASE,
        "log_paths_planned": {"stdout": LOG_STDOUT_NAME, "stderr": LOG_STDERR_NAME},
        "syntax_checks": static, "self_tests": self_tests,
        "runtime_estimate": runtime_estimate,
        "outputs_written": ["student_manifest.json", "teacher_manifest.json", "quoted_student_teacher_reference.json", "preflight_report.json"],
        "checkpoint_integrity_before": [{"name": c["name"], "kind": c["kind"], "seed": c["seed"], "checkpoint_sha256": c["checkpoint_sha256"], "bytes": c["bytes"], "local_checkpoint": c["local_checkpoint"]} for c in ctx["checkpoints"]],
        "captured_at_utc": utc_now(),
    }
    if write_report:
        (ARTIFACT_ROOT / "preflight_report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return report


def connect(provider_cfg):
    import paramiko
    c = paramiko.SSHClient()
    c.load_system_host_keys()
    c.set_missing_host_key_policy(paramiko.RejectPolicy())
    c.connect(
        provider_cfg["host"], port=int(provider_cfg["port"]), username=provider_cfg["user"],
        look_for_keys=False, allow_agent=False, timeout=30, banner_timeout=30, auth_timeout=30,
        key_filename=os.path.expandvars(os.path.expanduser(provider_cfg["identity_file"])),
    )
    return c


def mkdir_p(sftp, path):
    parts = path.strip("/").split("/")
    cur = ""
    for part in parts:
        cur += "/" + part
        try:
            sftp.stat(cur)
        except IOError:
            sftp.mkdir(cur)


def put_file(sftp, src, dst):
    mkdir_p(sftp, str(pathlib.PurePosixPath(dst).parent))
    sftp.put(str(src), dst, confirm=True)


def remote_preflight(s, c, remote, student_manifest, teacher_ref, ctx, val_rels, expected_model_shas):
    required = ["scripts/" + LOCAL_SCRIPT.name, "data/hvb_dialogue_samples.jsonl", "data/student_manifest.json", "data/teacher_manifest.json"] + MODEL_REQUIRED
    for m in student_manifest["members"]:
        required.append(m["checkpoint_path"])
    for t in teacher_ref["members"]:
        required.append(t["checkpoint_path"])
    missing = []
    for rel in required:
        try:
            s.stat(remote + "/" + rel)
        except IOError:
            missing.append(rel)
    if missing:
        raise RuntimeError("remote preflight missing files: " + ",".join(missing[:10]))
    _, wout, _ = c.exec_command("find " + remote + "/data/hvb_samples -type f -name '*.wav' | wc -l")
    wav_count = int(wout.read().decode("utf-8", "replace").strip() or "0")
    if wav_count != len(val_rels):
        raise RuntimeError("remote preflight wav count mismatch: remote=%d expected=%d" % (wav_count, len(val_rels)))
    expected = {
        "scripts/" + LOCAL_SCRIPT.name: sha256_file(LOCAL_SCRIPT),
        "data/hvb_dialogue_samples.jsonl": sha256_file(LOCAL_JSON),
        "data/student_manifest.json": sha256_file(ARTIFACT_ROOT / "student_manifest.json"),
        "data/teacher_manifest.json": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"),
    }
    expected.update(expected_model_shas)
    for m in student_manifest["members"]:
        expected[m["checkpoint_path"]] = m["checkpoint_sha256"]
    for t in teacher_ref["members"]:
        expected[t["checkpoint_path"]] = t["checkpoint_sha256"]
    sha_rel = list(expected.keys())
    sha_cmd = "cd " + remote + " && sha256sum " + " ".join(sha_rel)
    _, shouted, _ = c.exec_command(sha_cmd)
    sha_text = shouted.read().decode("utf-8", "replace")
    sha_rc = shouted.channel.recv_exit_status()
    if sha_rc != 0:
        raise RuntimeError("remote sha256sum preflight failed rc=%d" % sha_rc)
    remote_sha = {}
    for line in sha_text.splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) == 2:
            remote_sha[parts[1].lstrip("*")] = parts[0]
    mismatch = [rel for rel, exp in expected.items() if remote_sha.get(rel) != exp]
    if mismatch:
        raise RuntimeError("remote sha256 preflight mismatch: " + ",".join(mismatch[:10]))
    return {"required_files_checked": len(required), "wav_count": wav_count, "sha256_files_verified": len(expected), "model_required_verified": len(expected_model_shas), "checkpoints_verified": len(student_manifest["members"]) + len(teacher_ref["members"]), "ok": True}


def run_remote_eval(tid, m, ctx, provider_cfg):
    remote = BASE + "/" + tid
    log("[" + tid + "] connecting to " + m["resource"])
    c = connect(provider_cfg)
    log("[" + tid + "] connected to " + m["resource"])
    cleanup = {"ok": False, "rc": None}
    result = None
    started = time.perf_counter()
    try:
        prep = "rm -rf " + remote + " && mkdir -p " + remote + " && mkdir -p " + remote + "/scripts " + remote + "/data/hvb_samples/validation " + remote + "/models/whisper-small " + remote + "/models/distilbert-multilingual " + remote + "/checkpoints " + remote + "/out"
        c.exec_command(prep)[1].read()
        s = c.open_sftp()
        put_file(s, LOCAL_SCRIPT, remote + "/scripts/" + LOCAL_SCRIPT.name)
        put_file(s, LOCAL_JSON, remote + "/data/hvb_dialogue_samples.jsonl")
        put_file(s, ARTIFACT_ROOT / "student_manifest.json", remote + "/data/student_manifest.json")
        put_file(s, ARTIFACT_ROOT / "teacher_manifest.json", remote + "/data/teacher_manifest.json")
        log("[" + tid + "] remote upload starting: script/json/manifests")
        log("[" + tid + "] uploaded script/json/manifests")
        val_rows = load_validation_data()["val"]
        rels = sorted({r["audio_path"] for r in val_rows})
        for rel in rels:
            pure = pathlib.PurePosixPath(rel)
            local = LOCAL_AUDIO.joinpath(*pure.parts[1:])
            dest = remote + "/data/hvb_samples/" + pathlib.PurePosixPath(*pure.parts[1:]).as_posix()
            put_file(s, local, dest)
        log("[" + tid + "] uploaded " + str(len(rels)) + " validation wavs (train wavs not uploaded)")
        for f in ctx["model_files"]:
            put_file(s, f["local_path"], remote + "/" + f["rel"])
        log("[" + tid + "] uploaded " + str(len(ctx["model_files"])) + " model cache files (whisper-small + distilbert-multilingual)")
        for sm in ctx["student_manifest"]["members"]:
            put_file(s, ROOT / sm["local_checkpoint"], remote + "/" + sm["checkpoint_path"])
        for tm in ctx["teacher_ref"]["members"]:
            put_file(s, ROOT / tm["local_checkpoint"], remote + "/" + tm["checkpoint_path"])
        log("[" + tid + "] uploaded 6 student + 6 teacher checkpoints")
        preflight = remote_preflight(s, c, remote, ctx["student_manifest"], ctx["teacher_ref"], ctx, rels, ctx["model_required_sha256"])
        s.close()
        log("[" + tid + "] remote preflight ok: files=" + str(preflight["required_files_checked"]) + " wavs=" + str(preflight["wav_count"]) + " sha_verified=" + str(preflight["sha256_files_verified"]) + " models=" + str(preflight["model_required_verified"]) + " checkpoints=" + str(preflight["checkpoints_verified"]))
        cmd = ("cd " + remote + " && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/" + LOCAL_SCRIPT.name +
               " --audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --students-manifest data/student_manifest.json --teachers-manifest data/teacher_manifest.json --device cuda:0 --corrupt-seed " + str(m["corrupt_seed"]) +
               " --decode-batch 8 --text-batch 128 --latency-samples 200 --latency-warmup 20 --out out/result.json")
        log("[" + tid + "] starting evaluation-only shared-feature run on " + m["resource"] + " corrupt_seed=" + str(m["corrupt_seed"]))
        _, o, e = c.exec_command(cmd, timeout=1800)
        stdout = o.read().decode("utf-8", "replace")
        stderr = e.read().decode("utf-8", "replace")
        code = o.channel.recv_exit_status()
        local_dir = ARTIFACT_ROOT / tid
        local_dir.mkdir(parents=True, exist_ok=True)
        (local_dir / "stdout.log").write_text(stdout, encoding="utf-8")
        (local_dir / "stderr.log").write_text(stderr, encoding="utf-8")
        s = c.open_sftp()
        missing_result = False
        try:
            s.get(remote + "/out/result.json", str(local_dir / "result.json"))
        except IOError:
            missing_result = True
        s.close()
        remote_result_sha = None
        if not missing_result:
            _, sho, _ = c.exec_command("cd " + remote + " && sha256sum out/result.json")
            shat = sho.read().decode("utf-8", "replace").strip()
            parts = shat.split(None, 1)
            if parts:
                remote_result_sha = parts[0]
        _, diag_out, _ = c.exec_command("cd " + remote + "/out 2>/dev/null && ls -l || true")
        diag = diag_out.read().decode("utf-8", "replace")
        local_result_sha = sha256_file(local_dir / "result.json") if not missing_result else None
        result = {
            "task_id": tid, "resource": m["resource"], "corrupt_seed": m["corrupt_seed"],
            "returncode": code, "stdout_tail": stdout[-5000:], "stderr_tail": stderr[-3000:],
            "remote_out_listing_relative": diag, "missing_result": missing_result,
            "remote_preflight": preflight,
            "remote_result_json_sha256": remote_result_sha,
            "local_result_json_sha256": local_result_sha,
            "remote_result_sha_match": bool(remote_result_sha is not None and local_result_sha is not None and remote_result_sha == local_result_sha),
            "upload": {"model_files": len(ctx["model_files"]), "model_bytes": sum(f["bytes"] for f in ctx["model_files"]), "checkpoints": len(ctx["student_manifest"]["members"]) + len(ctx["teacher_ref"]["members"]), "validation_wavs": len(rels)},
            "artifact": rel_posix(local_dir / "result.json"),
            "remote_seconds": time.perf_counter() - started,
        }
        log("[" + tid + "] eval finished returncode=" + str(code) + " missing_result=" + str(missing_result) + " result_sha_match=" + str(result["remote_result_sha_match"]))
        return result
    finally:
        cleanup_cmd = "rm -rf " + remote + "; rmdir " + BASE + " 2>/dev/null || true; test ! -e " + remote
        try:
            _, co, _ = c.exec_command(cleanup_cmd)
            co.read()
            cleanup["rc"] = co.channel.recv_exit_status()
            cleanup["ok"] = cleanup["rc"] == 0
        except Exception:
            cleanup["ok"] = False
        if result is not None:
            result["remote_cleaned"] = bool(cleanup["ok"])
            result["remote_cleanup_rc"] = cleanup["rc"]
        try:
            c.close()
        except Exception:
            pass


def claim_run(tid, m, ctx, store, claim_records, provider_cfg):
    token = None
    claim = None
    while True:
        try:
            claim = store.claim_next(OWNER, GROUP, task_id=tid, lease_us=3 * 60 * 60 * 1_000_000)
            break
        except Exception as exc:
            if "capacity is occupied" not in str(exc):
                raise
            log("[" + tid + "] capacity is occupied; sleeping 15s before retry")
            time.sleep(15)
    token = claim["fence_token"]
    record = {k: claim.get(k) for k in ("task_id", "resource_id", "owner", "group", "fence_epoch", "lease_expires_at_us")}
    record["claimed_at_utc"] = utc_now()
    claim_records.append(record)
    log("[" + tid + "] claimed lease owner=" + OWNER + " resource=" + m["resource"] + " corrupt_seed=" + str(m["corrupt_seed"]) + " fence_epoch=" + str(claim.get("fence_epoch")))
    try:
        result = run_remote_eval(tid, m, ctx, provider_cfg[m["resource"]])
        local_dir = ARTIFACT_ROOT / tid
        cleanup_ok = bool(result.get("remote_cleaned"))
        if not result.get("missing_result"):
            result.update(verify_local_artifacts(local_dir, m, ctx))
        ok = bool(result.get("returncode") == 0 and not result.get("missing_result") and result.get("result_verified") is True and cleanup_ok)
        result["queue_outcome"] = "done" if ok else "failed"
        result["claim"] = record
        try:
            store.release(tid, OWNER, token, outcome="done" if ok else "failed", detail="returncode=%d; missing_result=%s; verified=%s; remote_cleaned=%s; corrupt_seed=%d" % (result["returncode"], result["missing_result"], result.get("result_verified"), cleanup_ok, m["corrupt_seed"]))
        except Exception as exc:
            log("[" + tid + "] lease release warning: " + repr(exc))
            result["lease_release_warning"] = repr(exc)
        log("[" + tid + "] finished returncode=" + str(result["returncode"]) + " result_verified=" + str(result.get("result_verified")) + " failed_checks=" + str(result.get("failed_checks")) + " queue_outcome=" + result["queue_outcome"])
        return result
    except Exception as exc:
        detail = type(exc).__name__ + ": " + str(exc)[:400]
        log("[" + tid + "] run exception: " + detail)
        try:
            store.release(tid, OWNER, token, outcome="failed", detail="exception: " + repr(exc)[:300])
        except Exception as rel_exc:
            log("[" + tid + "] lease release warning: " + repr(rel_exc))
        return {"task_id": tid, "resource": m["resource"], "corrupt_seed": m["corrupt_seed"], "returncode": -1, "missing_result": True, "remote_cleaned": False, "remote_cleanup_rc": None, "result_verified": False, "queue_outcome": "failed", "claim": record, "error": detail}


def verify_local_artifacts(local_dir, m, ctx):
    ev = load_eval_module()
    rj = local_dir / "result.json"
    payload = json.loads(rj.read_text(encoding="utf-8"))
    checks = {}
    checks["schema_matches"] = payload.get("schema") == EVAL_SCHEMA
    checks["corrupt_seed_matches"] = int(payload.get("corrupt_seed", -1)) == int(m["corrupt_seed"])
    checks["source_license"] = ("SLUE-HVB" in str(payload.get("source"))) and payload.get("license") == "CC BY 4.0"
    checks["rows_counts"] = bool(payload.get("rows_total") == 740 and payload.get("train_rows") == 500 and payload.get("dev_rows") == 240 and payload.get("non_overlap_rows") == 194 and payload.get("overlap_rows") == 46)
    checks["feature_dim_1536"] = payload.get("feature_dim") == 1536
    sf = payload.get("shared_features", {}) or {}
    checks["shared_features_block"] = bool(sf.get("same_clean_and_corrupt_feature_tensors_used_for_all_models") is True and sf.get("model_count") == 12 and sf.get("student_count") == 6 and sf.get("teacher_count") == 6 and sf.get("rows") == 240 and sf.get("feature_dim") == 1536 and len(str(sf.get("clean_feature_sha256", ""))) == 64 and len(str(sf.get("corrupt_feature_sha256", ""))) == 64)
    students = payload.get("students", [])
    teachers = payload.get("teachers", [])
    checks["student_count_6"] = bool(len(students) == 6 and [int(s.get("seed", -1)) for s in students] == EXPECTED_STUDENT_SEEDS)
    checks["teacher_count_6"] = bool(len(teachers) == 6 and [t.get("name") for t in teachers] == EXPECTED_TEACHER_NAMES)
    checks["student_heads_eval_mode_weights_only"] = bool(all(s.get("load_weights_only") is True and s.get("eval_mode") is True and s.get("hidden_units") == 192 for s in students))
    checks["teacher_heads_eval_mode_weights_only"] = bool(all(t.get("load_weights_only") is True and t.get("eval_mode") is True and t.get("hidden_units") == 192 for t in teachers))
    sm_by_name = {s["name"]: s for s in ctx["student_manifest"]["members"]}
    tm_by_name = {t["name"]: t for t in ctx["teacher_ref"]["members"]}
    checks["student_checkpoint_shas_match_manifest"] = bool(all(s.get("checkpoint_sha256") == sm_by_name[s["name"]]["checkpoint_sha256"] and s.get("checkpoint_bytes") == EXPECTED_STUDENT_BYTES and s.get("parameter_count") == EXPECTED_PARAMETER_COUNT for s in students))
    checks["teacher_checkpoint_shas_match_manifest"] = bool(all(t.get("checkpoint_sha256") == tm_by_name[t["name"]]["checkpoint_sha256"] and t.get("checkpoint_bytes") == EXPECTED_TEACHER_BYTES and t.get("parameter_count") == EXPECTED_PARAMETER_COUNT for t in teachers))
    logits_sha = sf.get("logits_sha256", {}) or {}
    checks["all_models_have_logits_digests"] = bool(isinstance(logits_sha.get("clean"), dict) and isinstance(logits_sha.get("corrupt"), dict) and len(logits_sha["clean"]) == 12 and len(logits_sha["corrupt"]) == 12 and all(len(str(v)) == 64 for v in list(logits_sha["clean"].values()) + list(logits_sha["corrupt"].values())))
    entries = payload.get("predeclared_comparisons", [])
    entry_names = [e.get("name") for e in entries]
    expected_names = list(ev.REQUIRED_ENTRY_NAMES) + ["teacher_best_single"]
    checks["predeclared_entry_names"] = bool(entry_names == expected_names)
    entry_by_name = {e["name"]: e for e in entries}
    checks["primary_entry_contract"] = bool(entry_by_name["students4_233_236_mean_prob"].get("primary") is True and entry_by_name["students4_233_236_mean_prob"].get("member_seeds") == [233, 234, 235, 236] and entry_by_name["students4_233_236_mean_prob"].get("aggregation") == "average_probabilities")
    def metrics_complete(e):
        c, co = e.get("clean", {}), e.get("corrupt", {})
        keys = ("accuracy", "macro_f1", "non_overlap_accuracy", "overlap_forced_abstain_rate")
        if not all(k in c and k in co for k in keys):
            return False
        for block in (c, co):
            sel = block.get("selective", {})
            for th in ("0.70", "0.85"):
                if not isinstance(sel.get(th), dict) or sel[th].get("coverage") is None or sel[th].get("accuracy") is None:
                    return False
        return True
    checks["entry_metrics_complete"] = bool(all(metrics_complete(e) for e in entries))
    def costs_ok(e):
        if int(e.get("head_count", -1)) != len(e.get("members", [])):
            return False
        bph = e.get("bytes_per_head", [])
        if len(bph) != len(e.get("members", [])):
            return False
        if sum(int(x.get("bytes", -1)) for x in bph) != int(e.get("total_checkpoint_bytes", -1)):
            return False
        return all(int(x.get("bytes", -1)) in (EXPECTED_STUDENT_BYTES, EXPECTED_TEACHER_BYTES) for x in bph)
    checks["entry_costs"] = bool(all(costs_ok(e) for e in entries) and int(entry_by_name["students4_233_236_mean_prob"]["total_checkpoint_bytes"]) == EXPECTED_COSTS["students4_233_236_mean_prob"] and int(entry_by_name["students2_233_234_mean_prob"]["total_checkpoint_bytes"]) == EXPECTED_COSTS["students2_233_234_mean_prob"] and int(entry_by_name["students3_233_235_mean_prob"]["total_checkpoint_bytes"]) == EXPECTED_COSTS["students3_233_235_mean_prob"] and int(entry_by_name["students6_233_238_mean_prob"]["total_checkpoint_bytes"]) == EXPECTED_COSTS["students6_233_238_mean_prob"] and int(entry_by_name["teacher_top6_mean_prob"]["total_checkpoint_bytes"]) == EXPECTED_COSTS["teacher_top6_mean_prob"])
    def latency_ok(e):
        lat = e.get("latency", {})
        if not isinstance(lat, dict):
            return False
        ok = bool(lat.get("samples") == 200 and lat.get("warmup") == 20 and lat.get("batch_size") == 1 and lat.get("head_only") is True and lat.get("includes_aggregation") is True and lat.get("interleaved_rounds") is True and lat.get("entries_measured_per_round") == 18 and lat.get("device") == "cuda:0")
        ok = ok and lat.get("p50_ms") is not None and lat.get("p95_ms") is not None and lat.get("p99_ms") is not None and float(lat["p50_ms"]) <= float(lat["p95_ms"]) + 1e-9 and float(lat["p95_ms"]) <= float(lat["p99_ms"]) + 1e-9
        ok = ok and abs(float(e.get("p50_ms_head_only", -1)) - float(lat.get("p50_ms", -2))) < 1e-12 and abs(float(e.get("p95_ms_head_only", -1)) - float(lat.get("p95_ms", -2))) < 1e-12 and abs(float(e.get("p99_ms_head_only", -1)) - float(lat.get("p99_ms", -2))) < 1e-12
        return ok
    checks["entry_latency_protocol"] = bool(all(latency_ok(e) for e in entries))
    lat_block = payload.get("latency_measurement", {}) or {}
    checks["latency_measurement_block"] = bool(lat_block.get("measured_entry_count") == 18 and len(lat_block.get("measured_entries", [])) == 18 and lat_block.get("head_only") is True and lat_block.get("includes_aggregation") is True and "200" in str(lat_block.get("protocol")) and "20" in str(lat_block.get("protocol")))
    teacher_top6 = payload.get("teacher_top6_same_run", {}) or {}
    checks["teacher_top6_entry"] = bool(int(entry_by_name["teacher_top6_mean_prob"].get("head_count", -1)) == 6 and int(entry_by_name["teacher_top6_mean_prob"].get("total_checkpoint_bytes", -1)) == EXPECTED_COSTS["teacher_top6_mean_prob"] and teacher_top6.get("aggregation") == "average_probabilities")
    derived = payload.get("teacher_best_single", {}) or {}
    checks["teacher_best_single_selected"] = bool(derived.get("selected_member", {}).get("name") in EXPECTED_TEACHER_NAMES and derived.get("name") == "teacher_best_single" and derived.get("diagnostic_only") is True and derived.get("predeclared") is False)
    pv = payload.get("pipeline_validation", {}) or {}
    checks["pipeline_validation_passed"] = pv.get("passed") is True
    checks["pipeline_validation_strict_recorded"] = isinstance(pv.get("strict_1e-9_passed"), bool) and pv.get("evaluated_check_count") == 17 and pv.get("within_tolerance_count") == 17 and pv.get("applicable_student_historical_corrupt_check_count") == 3
    sc = pv.get("student_clean_checks", {}) or {}
    checks["student_clean_checks_present"] = bool(sorted(sc.keys()) == sorted(sm_by_name.keys()) and all(v.get("within_tolerance") is True for v in sc.values()))
    scc = pv.get("student_corrupt_historical_checks", {}) or {}
    expected_applicable = sorted("student_seed%d" % s for s in EXPECTED_STUDENT_SEEDS if EXPECTED_STUDENT_TRAIN_SEED[s] == int(m["corrupt_seed"]))
    checks["student_same_seed_corrupt_checks"] = bool(sorted(pv.get("applicable_student_historical_corrupt_checks", [])) == expected_applicable and all(scc[n].get("applicable") is True and scc[n].get("within_tolerance") is True for n in expected_applicable) and all(scc[n].get("applicable") is False for n in sm_by_name if n not in expected_applicable))
    ttp = pv.get("teacher_top6_pilot_checks", {}) or {}
    checks["teacher_top6_pilot_checks_present"] = bool(ttp.get("clean", {}).get("within_tolerance") is True and ttp.get("corrupt", {}).get("within_tolerance") is True and ttp.get("reference", {}).get("corrupt_seed") == int(m["corrupt_seed"]))
    ttc = pv.get("teacher_top6_student_run_cross_checks", {}) or {}
    expected_cross = sorted("student_seed%d" % s for s in EXPECTED_STUDENT_SEEDS if EXPECTED_STUDENT_TRAIN_SEED[s] == int(m["corrupt_seed"]))
    checks["teacher_top6_student_cross_checks"] = bool(sorted(ttc.keys()) == expected_cross and all(v["clean"].get("within_tolerance") is True and v["corrupt"].get("within_tolerance") is True for v in ttc.values()))
    def recompute_hypothesis():
        primary = entry_by_name["students4_233_236_mean_prob"]
        teacher = entry_by_name["teacher_top6_mean_prob"]
        four = [entry_by_name["student_single_seed%d" % s] for s in (233, 234, 235, 236)]
        four_clean = sum(e["clean_accuracy"] for e in four) / 4.0
        four_corrupt = sum(e["corrupt_accuracy"] for e in four) / 4.0
        return ev.evaluate_hypothesis(primary["clean_accuracy"], primary["corrupt_accuracy"], teacher["clean_accuracy"], teacher["corrupt_accuracy"], ctx["student_manifest"]["quoted_previous_4seed"]["clean_accuracy_mean"], ctx["student_manifest"]["quoted_previous_4seed"]["corrupt_accuracy_mean"], four_clean, four_corrupt)
    h_re = recompute_hypothesis()
    h_remote = payload.get("per_run_hypothesis", {}) or {}
    checks["per_run_hypothesis_exists_and_matches"] = bool(h_remote.get("classification") in ("advisory-comparison", "diagnostic") and h_remote.get("passed") == h_re["passed"] and h_remote.get("classification") == h_re["classification"])
    def recompute_best_teacher():
        singles = [e for e in entries if e.get("kind") == "single_teacher"]
        best = max(singles, key=lambda e: ((e["clean_accuracy"] + e["corrupt_accuracy"]) / 2.0, e["clean_accuracy"], e["corrupt_accuracy"], -int(e["member_seeds"][0])))
        return best
    best_re = recompute_best_teacher()
    checks["teacher_best_single_matches_recomputation"] = bool(derived.get("selected_member", {}).get("name") == best_re["members"][0] and abs(float(derived.get("corrupt_accuracy", -1)) - float(best_re["corrupt_accuracy"])) < 1e-12 and abs(float(derived.get("clean_accuracy", -1)) - float(best_re["clean_accuracy"])) < 1e-12)
    contract = payload.get("contract", {}) or {}
    checks["contract_flags"] = bool(contract.get("execution_authorized") is False and contract.get("effect_free") is True and contract.get("effect_invoked") is False and contract.get("evaluation_only") is True and contract.get("training_performed") is False and contract.get("new_checkpoints_created") is False)
    checks["limitations"] = bool(isinstance(payload.get("limitations"), list) and len(payload.get("limitations")) >= 10)
    th = payload.get("transcript_sha256", {}) or {}
    checks["transcript_hashes_240"] = bool(len(th.get("clean", [])) == 240 and len(th.get("corrupt", [])) == 240 and all(len(str(x)) == 64 for x in th.get("clean", []) + th.get("corrupt", [])) and len(str(th.get("dev_clean_joined_sha256", ""))) == 64 and len(str(th.get("dev_corrupt_joined_sha256", ""))) == 64)
    ai = payload.get("audio_integrity", {}) or {}
    checks["audio_integrity_240"] = bool(ai.get("files_read") == 240 and ai.get("declared_sha_verified") == 240 and ai.get("declared_sha_mismatch") == 0)
    dev = payload.get("device", {}) or {}
    checks["device_cuda"] = bool(dev.get("device") == "cuda:0" and dev.get("cuda_available") is True and bool(dev.get("cuda_device_name")))
    checks["manifests_sha_match"] = bool(payload.get("student_manifest_sha256") == ctx["student_manifest_sha256"] and payload.get("teacher_manifest_sha256") == ctx["teacher_manifest_sha256"])
    checks["data_sha_matches"] = bool(payload.get("data_sha256") == ctx["student_manifest"]["data_sha256"])
    checks["no_training_or_checkpoints"] = bool(payload.get("training_performed") is False and payload.get("new_checkpoints_created") is False and payload.get("checkpoints_written") is False and payload.get("evaluation_only") is True and payload.get("manifest_files_modified") is False)
    failed = [k for k, v in checks.items() if not v]
    return {
        "result_verified": bool(all(checks.values())),
        "verification_checks": checks, "failed_checks": failed,
        "result_json_sha256": sha256_file(rj),
        "artifact": rel_posix(rj),
        "payload_summary": {
            "schema": payload.get("schema"), "corrupt_seed": payload.get("corrupt_seed"),
            "pipeline_validation": {k: pv.get(k) for k in ("passed", "strict_1e-9_passed", "exact_match_count", "within_tolerance_count", "evaluated_check_count", "max_abs_diff", "max_accuracy_diff_rows")},
            "shared_features": {"clean_feature_sha256": sf.get("clean_feature_sha256"), "corrupt_feature_sha256": sf.get("corrupt_feature_sha256")},
            "per_run_hypothesis": {"passed": h_remote.get("passed"), "classification": h_remote.get("classification")},
            "teacher_best_single": derived.get("selected_member"),
            "timing": payload.get("timing"), "device": payload.get("device"),
        },
    }


def build_aggregate(ev, ctx, run_results, claim_records, queue_before, queue_after, queue_gate, rebuild_mode=False, audit_events=None):
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    errors = []
    runs_by_seed = {}
    entries_by_seed = {}
    payload_by_seed = {}
    enriched_runs = []
    for r in run_results:
        cs = str(r["corrupt_seed"])
        runs_by_seed[cs] = r
        local_dir = ARTIFACT_ROOT / r["task_id"]
        rj = local_dir / "result.json"
        if n := (not rj.exists()):
            errors.append("missing result.json for corrupt_seed " + cs)
            continue
        payload = json.loads(rj.read_text(encoding="utf-8"))
        if int(payload.get("corrupt_seed", -1)) != int(cs):
            errors.append("result corrupt_seed mismatch for " + cs)
            continue
        payload_by_seed[cs] = payload
        entries_by_seed[cs] = {e["name"]: e for e in payload["predeclared_comparisons"]}
        pv = payload["pipeline_validation"]
        enriched = {
            "task_id": r["task_id"], "resource": r["resource"], "corrupt_seed": int(cs),
            "returncode": r.get("returncode"), "missing_result": r.get("missing_result"),
            "remote_cleaned": r.get("remote_cleaned"), "remote_cleanup_rc": r.get("remote_cleanup_rc"),
            "queue_outcome": r.get("queue_outcome"), "claim": r.get("claim"),
            "result_verified": r.get("result_verified"), "failed_checks": r.get("failed_checks"),
            "error": r.get("error"),
            "result_json": rel_posix(rj), "result_json_sha256": sha256_file(rj),
            "remote_result_json_sha256": r.get("remote_result_json_sha256"), "remote_result_sha_match": r.get("remote_result_sha_match"),
            "result_meta": rel_posix(local_dir / "result_meta.json") if (local_dir / "result_meta.json").exists() else None,
            "remote_preflight": r.get("remote_preflight"), "upload": r.get("upload"),
            "remote_seconds": r.get("remote_seconds"),
            "pipeline_validation": {k: pv.get(k) for k in ("passed", "strict_1e-9_passed", "exact_match_count", "within_tolerance_count", "evaluated_check_count", "max_abs_diff", "max_accuracy_diff_rows")},
            "teacher_top6_same_run": {"clean_accuracy": payload["teacher_top6_same_run"]["clean_accuracy"], "clean_macro_f1": payload["teacher_top6_same_run"]["clean_macro_f1"], "corrupt_accuracy": payload["teacher_top6_same_run"]["corrupt_accuracy"], "corrupt_macro_f1": payload["teacher_top6_same_run"]["corrupt_macro_f1"], "total_checkpoint_bytes": payload["teacher_top6_same_run"]["total_checkpoint_bytes"]},
            "primary": {"name": "students4_233_236_mean_prob", "clean_accuracy": entries_by_seed[cs]["students4_233_236_mean_prob"]["clean_accuracy"], "clean_macro_f1": entries_by_seed[cs]["students4_233_236_mean_prob"]["clean_macro_f1"], "corrupt_accuracy": entries_by_seed[cs]["students4_233_236_mean_prob"]["corrupt_accuracy"], "corrupt_macro_f1": entries_by_seed[cs]["students4_233_236_mean_prob"]["corrupt_macro_f1"], "head_count": 4, "total_checkpoint_bytes": entries_by_seed[cs]["students4_233_236_mean_prob"]["total_checkpoint_bytes"], "p50_ms_head_only": entries_by_seed[cs]["students4_233_236_mean_prob"]["p50_ms_head_only"], "p95_ms_head_only": entries_by_seed[cs]["students4_233_236_mean_prob"]["p95_ms_head_only"], "p99_ms_head_only": entries_by_seed[cs]["students4_233_236_mean_prob"]["p99_ms_head_only"]},
            "teacher_best_single": payload.get("teacher_best_single", {}).get("selected_member"),
            "per_run_hypothesis": {k: payload["per_run_hypothesis"].get(k) for k in ("passed", "classification", "condition_a_corrupt_gap_at_least_half_closed", "condition_b_clean_accuracy_preserved", "sensitivity_same_run_four_student_baseline")},
            "shared_features": {"clean_feature_sha256": payload["shared_features"]["clean_feature_sha256"], "corrupt_feature_sha256": payload["shared_features"]["corrupt_feature_sha256"]},
            "transcript_sha256_summary": {"clean_rows": len(payload["transcript_sha256"]["clean"]), "corrupt_rows": len(payload["transcript_sha256"]["corrupt"]), "dev_clean_joined_sha256": payload["transcript_sha256"]["dev_clean_joined_sha256"], "dev_corrupt_joined_sha256": payload["transcript_sha256"]["dev_corrupt_joined_sha256"]},
            "device": payload.get("device"), "timing": payload.get("timing"),
            "stdout_log": rel_posix(local_dir / "stdout.log"), "stderr_log": rel_posix(local_dir / "stderr.log"),
            "verification_checks": r.get("verification_checks"),
        }
        enriched_runs.append(enriched)
    enriched_runs.sort(key=lambda x: x["corrupt_seed"])
    if sorted(entries_by_seed.keys()) != ["701", "702"]:
        errors.append("both corrupt seed runs 701/702 must produce valid result.json")
    names = list(ev.REQUIRED_ENTRY_NAMES) + ["teacher_best_single"]
    metric_keys = ["clean_accuracy", "clean_macro_f1", "clean_non_overlap_accuracy", "corrupt_accuracy", "corrupt_macro_f1", "corrupt_non_overlap_accuracy", "p50_ms_head_only", "p95_ms_head_only", "p99_ms_head_only"]
    sel_keys = []
    for split in ("clean", "corrupt"):
        for th in ("0.70", "0.85"):
            for field in ("accuracy", "coverage"):
                sel_keys.append("%s_selective_%s_%s" % (split, th, field))
    two_run_entries = []
    summary_table = []
    for name in names:
        if not all(cs in entries_by_seed and name in entries_by_seed[cs] for cs in ("701", "702")):
            errors.append("comparison entry missing in a run: " + name)
            continue
        e1, e2 = entries_by_seed["701"][name], entries_by_seed["702"][name]
        two = {"name": name, "kind": e1.get("kind"), "role": e1.get("role"), "primary": bool(e1.get("primary", False)), "predeclared": bool(e1.get("predeclared")), "diagnostic_only": bool(e1.get("diagnostic_only")), "subset_selection_on_validation": bool(e1.get("subset_selection_on_validation")), "members": e1.get("members"), "member_seeds": e1.get("member_seeds"), "head_count": e1.get("head_count"), "aggregation": e1.get("aggregation"), "total_checkpoint_bytes": e1.get("total_checkpoint_bytes"), "bytes_per_head": e1.get("bytes_per_head"), "runs": {}, "two_run_summary": {}, "clean_consistency_across_runs": {}}
        if e1.get("selected_member") or e2.get("selected_member"):
            two["selected_member_by_run"] = {"701": e1.get("selected_member"), "702": e2.get("selected_member")}
            two["selection_rule"] = e1.get("selection_rule")
        for cs, e in (("701", e1), ("702", e2)):
            two["runs"][cs] = {
                "corrupt_seed": int(cs),
                "clean_accuracy": e["clean_accuracy"], "clean_macro_f1": e["clean_macro_f1"], "clean_non_overlap_accuracy": e["clean_non_overlap_accuracy"],
                "corrupt_accuracy": e["corrupt_accuracy"], "corrupt_macro_f1": e["corrupt_macro_f1"], "corrupt_non_overlap_accuracy": e["corrupt_non_overlap_accuracy"],
                "clean_selective": {"0.70": e["selective"]["0.70"]["clean"], "0.85": e["selective"]["0.85"]["clean"]},
                "corrupt_selective": {"0.70": e["selective"]["0.70"]["corrupt"], "0.85": e["selective"]["0.85"]["corrupt"]},
                "overlap_forced_abstain_rate": e.get("overlap_forced_abstain_rate"),
                "latency": e["latency"], "p50_ms_head_only": e["p50_ms_head_only"], "p95_ms_head_only": e["p95_ms_head_only"], "p99_ms_head_only": e["p99_ms_head_only"],
                "cost_vs_teacher_top6": e.get("cost_vs_teacher_top6"), "cost_vs_single_student": e.get("cost_vs_single_student"),
                "teacher_top6_minus_entry": e.get("teacher_top6_minus_entry"),
                "four_student_single_mean_same_run": e.get("four_student_single_mean_same_run"),
                "entry_minus_four_student_single_mean_same_run": e.get("entry_minus_four_student_single_mean_same_run"),
                "entry_minus_quoted_four_student_mean": e.get("entry_minus_quoted_four_student_mean"),
                "clean_vs_published_checks_note": "see per-run result.json pipeline_validation for this seed-specific reproduction check" if e.get("kind") == "single_student" else None,
            }
        for mk in metric_keys:
            vals = {cs: entries_by_seed[cs][name][mk] for cs in ("701", "702")}
            two["two_run_summary"][mk] = {"mean": (vals["701"] + vals["702"]) / 2.0, "min": min(vals.values()), "max": max(vals.values()), "values": vals}
        sel_summary = {}
        for split in ("clean", "corrupt"):
            for th in ("0.70", "0.85"):
                for field in ("accuracy", "coverage"):
                    vals = {cs: entries_by_seed[cs][name]["selective"][th][split][field] for cs in ("701", "702")}
                    sel_summary["%s_selective_%s_%s" % (split, th, field)] = {"mean": (vals["701"] + vals["702"]) / 2.0, "min": min(vals.values()), "max": max(vals.values()), "values": vals}
        two["two_run_summary"]["selective"] = sel_summary
        two["clean_consistency_across_runs"] = {"clean_accuracy_abs_diff_701_vs_702": abs(e1["clean_accuracy"] - e2["clean_accuracy"]), "clean_macro_f1_abs_diff_701_vs_702": abs(e1["clean_macro_f1"] - e2["clean_macro_f1"]), "clean_non_overlap_accuracy_abs_diff_701_vs_702": abs(e1["clean_non_overlap_accuracy"] - e2["clean_non_overlap_accuracy"]), "note": "clean features are shared per run and should agree across corrupt-seed runs up to GPU numeric differences"}
        two_run_entries.append(two)
        summary_table.append({
            "name": name, "role": e1.get("role"), "head_count": e1.get("head_count"), "total_checkpoint_bytes": e1.get("total_checkpoint_bytes"), "aggregation": e1.get("aggregation"),
            "clean_accuracy_mean": two["two_run_summary"]["clean_accuracy"]["mean"], "clean_macro_f1_mean": two["two_run_summary"]["clean_macro_f1"]["mean"],
            "corrupt_accuracy_mean": two["two_run_summary"]["corrupt_accuracy"]["mean"], "corrupt_macro_f1_mean": two["two_run_summary"]["corrupt_macro_f1"]["mean"],
            "clean_accuracy_701": e1["clean_accuracy"], "corrupt_accuracy_701": e1["corrupt_accuracy"],
            "clean_accuracy_702": e2["clean_accuracy"], "corrupt_accuracy_702": e2["corrupt_accuracy"],
            "p50_ms_mean": two["two_run_summary"]["p50_ms_head_only"]["mean"], "p95_ms_mean": two["two_run_summary"]["p95_ms_head_only"]["mean"], "p99_ms_mean": two["two_run_summary"]["p99_ms_head_only"]["mean"],
            "bytes_ratio_vs_teacher_top6_701": e1["cost_vs_teacher_top6"]["bytes_ratio_entry_over_teacher"],
            "p95_ratio_vs_teacher_top6_701": e1["cost_vs_teacher_top6"]["p95_ms_ratio_entry_over_teacher"],
            "bytes_ratio_vs_single_student_701": e1["cost_vs_single_student"]["bytes_ratio_entry_over_single_student"],
            "p95_ratio_vs_single_student_mean_701": e1["cost_vs_single_student"]["p95_ms_ratio_entry_over_single_student_mean"],
        })
    # hypothesis assessment recomputed independently from both runs
    hypothesis = None
    if "701" in entries_by_seed and "702" in entries_by_seed:
        quoted_clean = ctx["student_manifest"]["quoted_previous_4seed"]["clean_accuracy_mean"]
        quoted_corrupt = ctx["student_manifest"]["quoted_previous_4seed"]["corrupt_accuracy_mean"]
        per_run = {}
        for cs in ("701", "702"):
            primary = entries_by_seed[cs]["students4_233_236_mean_prob"]
            teacher = entries_by_seed[cs]["teacher_top6_mean_prob"]
            four = [entries_by_seed[cs]["student_single_seed%d" % s] for s in (233, 234, 235, 236)]
            four_clean = sum(e["clean_accuracy"] for e in four) / 4.0
            four_corrupt = sum(e["corrupt_accuracy"] for e in four) / 4.0
            h = ev.evaluate_hypothesis(primary["clean_accuracy"], primary["corrupt_accuracy"], teacher["clean_accuracy"], teacher["corrupt_accuracy"], quoted_clean, quoted_corrupt, four_clean, four_corrupt)
            remote_h = payload_by_seed[cs]["per_run_hypothesis"]
            h["matches_remote_per_run_assessment"] = bool(h["passed"] == remote_h.get("passed") and h["classification"] == remote_h.get("classification") and abs(h["condition_a_corrupt_gap_at_least_half_closed"]["half_gap_target_corrupt_accuracy"] - remote_h["condition_a_corrupt_gap_at_least_half_closed"]["half_gap_target_corrupt_accuracy"]) < 1e-12)
            h["corrupt_seed"] = int(cs)
            per_run[cs] = h
        both_passed = per_run["701"]["passed"] and per_run["702"]["passed"]
        overall_class = "advisory-comparison" if both_passed else "diagnostic"
        parts = []
        for cs in ("701", "702"):
            hh = per_run[cs]
            a = hh["condition_a_corrupt_gap_at_least_half_closed"]
            b = hh["condition_b_clean_accuracy_preserved"]
            parts.append("corrupt_seed=%s primary corrupt=%.6f vs target>=%.6f (teacher=%.6f, quoted four mean=%.5f, gap closed=%s), clean=%.6f vs teacher floor>=%.6f / four mean>=%.6f; passed=%s (%s)" % (cs, hh["primary"]["corrupt_accuracy"], a["half_gap_target_corrupt_accuracy"], hh["teacher_top6_same_run"]["corrupt_accuracy"], quoted_corrupt, ("%.3f" % a["fraction_of_gap_closed"]) if a["fraction_of_gap_closed"] is not None else "n/a", hh["primary"]["clean_accuracy"], b["teacher_clean_floor"], quoted_clean, hh["passed"], hh["classification"]))
        hypothesis = {
            "hypothesis": "Averaging probabilities of the four variants=3 distilled 192-hidden student heads (seeds 233-236) at inference shrinks the corrupt accuracy gap to same-run teacher top6 by at least half in both corrupt-seed runs 701 and 702 while preserving clean accuracy, forming a better cost/robustness Pareto point than teacher top6.",
            "primary_entry": "students4_233_236_mean_prob",
            "rule": "Both corrupt-seed runs 701 and 702 must satisfy: (a) primary corrupt accuracy > quoted four-student corrupt mean (0.91875) and >= same-run teacher top6 corrupt accuracy - 0.5*(same-run teacher top6 corrupt accuracy - quoted four-student corrupt mean); (b) primary clean accuracy >= same-run teacher top6 clean accuracy - 0.01 and >= four-student single-model clean mean. Evaluation-only advisory comparison; not deployment authorization.",
            "quoted_four_student_mean": {"clean_accuracy": quoted_clean, "corrupt_accuracy": quoted_corrupt},
            "per_run": per_run,
            "both_runs_required": True, "both_runs_passed": bool(both_passed),
            "classification": overall_class,
            "conclusion": "; ".join(parts),
            "advisory_only": True, "evaluation_only": True, "deployment_authorized": False, "new_checkpoints_created": False, "effect_free": True,
            "note": "Classification is advisory-comparison only if both runs pass; otherwise diagnostic. It is a transparent predeclared hypothesis check on reused validation rows, not a deployment permission or causal claim.",
        }
    else:
        errors.append("hypothesis assessment unavailable because a run result is missing")
    # reproduction validation across both runs
    student_clean_rep = {}
    student_corrupt_rep = {}
    for s in EXPECTED_STUDENT_SEEDS:
        name = "student_seed%d" % s
        entry_name = "student_single_seed%d" % s
        published_clean = None
        for m in ctx["student_manifest"]["members"]:
            if m["name"] == name:
                published_clean = m["published_metrics"]["clean"]
                published_corrupt = m["published_metrics"]["corrupt"]
                break
        row = {"seed": s, "historical_corrupt_seed": EXPECTED_STUDENT_TRAIN_SEED[s], "published_clean_accuracy": published_clean["accuracy"], "published_clean_macro_f1": published_clean["macro_f1"], "observed_by_run": {}, "within_tolerance_all_runs": True, "strict_1e-9_all_runs": True}
        for cs in ("701", "702"):
            if cs not in entries_by_seed:
                row["within_tolerance_all_runs"] = False; row["strict_1e-9_all_runs"] = False
                continue
            obs = entries_by_seed[cs][entry_name]
            cmp = ev.compare_metrics(obs["clean"], published_clean, 240, 194)
            row["observed_by_run"][cs] = {"clean_accuracy": obs["clean_accuracy"], "clean_macro_f1": obs["clean_macro_f1"], "abs_diff_accuracy": abs(obs["clean_accuracy"] - published_clean["accuracy"]), "abs_diff_macro_f1": abs(obs["clean_macro_f1"] - published_clean["macro_f1"]), "max_abs_diff_fields": cmp["max_abs_diff"], "max_accuracy_diff_rows": cmp["max_accuracy_diff_rows"], "within_tolerance": cmp["within_tolerance"], "strict_1e-9": cmp["strict_1e-9"]}
            row["within_tolerance_all_runs"] = row["within_tolerance_all_runs"] and cmp["within_tolerance"]
            row["strict_1e-9_all_runs"] = row["strict_1e-9_all_runs"] and cmp["strict_1e-9"]
        student_clean_rep[str(s)] = row
        cs = str(EXPECTED_STUDENT_TRAIN_SEED[s])
        if cs in entries_by_seed:
            obs = entries_by_seed[cs][entry_name]
            cmp = ev.compare_metrics(obs["corrupt"], published_corrupt, 240, 194)
            student_corrupt_rep[str(s)] = {"seed": s, "comparison_run_corrupt_seed": int(cs), "published_corrupt_accuracy": published_corrupt["accuracy"], "published_corrupt_macro_f1": published_corrupt["macro_f1"], "observed_corrupt_accuracy": obs["corrupt_accuracy"], "observed_corrupt_macro_f1": obs["corrupt_macro_f1"], "abs_diff_accuracy": abs(obs["corrupt_accuracy"] - published_corrupt["accuracy"]), "abs_diff_macro_f1": abs(obs["corrupt_macro_f1"] - published_corrupt["macro_f1"]), "max_abs_diff_fields": cmp["max_abs_diff"], "max_accuracy_diff_rows": cmp["max_accuracy_diff_rows"], "within_tolerance": cmp["within_tolerance"], "strict_1e-9": cmp["strict_1e-9"]}
        else:
            student_corrupt_rep[str(s)] = {"seed": s, "comparison_run_corrupt_seed": int(cs), "within_tolerance": False, "strict_1e-9": False}
    teacher_top6_rep = {}
    for cs in ("701", "702"):
        if cs not in entries_by_seed:
            continue
        obs = entries_by_seed[cs]["teacher_top6_mean_prob"]
        pilot = ctx["pilot_refs"][cs]
        cc = ev.compare_metrics(obs["clean"], pilot["clean"], 240, 194)
        co = ev.compare_metrics(obs["corrupt"], pilot["corrupt"], 240, 194)
        teacher_top6_rep[cs] = {"pilot_result_json": pilot["pilot_result_json"], "pilot_result_json_sha256": pilot["pilot_result_json_sha256"], "clean": {"observed_accuracy": obs["clean_accuracy"], "observed_macro_f1": obs["clean_macro_f1"], "published_accuracy": pilot["clean"]["accuracy"], "published_macro_f1": pilot["clean"]["macro_f1"], "abs_diff_accuracy": abs(obs["clean_accuracy"] - pilot["clean"]["accuracy"]), "abs_diff_macro_f1": abs(obs["clean_macro_f1"] - pilot["clean"]["macro_f1"]), "max_abs_diff_fields": cc["max_abs_diff"], "max_accuracy_diff_rows": cc["max_accuracy_diff_rows"], "within_tolerance": cc["within_tolerance"], "strict_1e-9": cc["strict_1e-9"]}, "corrupt": {"observed_accuracy": obs["corrupt_accuracy"], "observed_macro_f1": obs["corrupt_macro_f1"], "published_accuracy": pilot["corrupt"]["accuracy"], "published_macro_f1": pilot["corrupt"]["macro_f1"], "abs_diff_accuracy": abs(obs["corrupt_accuracy"] - pilot["corrupt"]["accuracy"]), "abs_diff_macro_f1": abs(obs["corrupt_macro_f1"] - pilot["corrupt"]["macro_f1"]), "max_abs_diff_fields": co["max_abs_diff"], "max_accuracy_diff_rows": co["max_accuracy_diff_rows"], "within_tolerance": co["within_tolerance"], "strict_1e-9": co["strict_1e-9"]}}
    # transcript reproducibility: compare returned per-row transcript hashes to historical student result.json for the matching corrupt seed
    transcript_checks = {}
    clean_lists = {}
    for cs, ref_seed in (("701", 233), ("702", 234)):
        if cs not in payload_by_seed:
            continue
        th = payload_by_seed[cs]["transcript_sha256"]
        ref_rel = "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102/hvb-asr-calibrated-small-gpuhub-%s-20270101/result.json" % ("a" if cs == "701" else "b")
        ref_payload = json.loads((ROOT / ref_rel).read_text(encoding="utf-8"))
        ref_th = ref_payload["transcript_sha256"]
        clean_list_eq = th["clean"] == ref_th["clean"]
        corrupt_list_eq = th["corrupt"] == ref_th["corrupt"]
        clean_match_count = sum(1 for a, b in zip(th["clean"], ref_th["clean"]) if a == b)
        corrupt_match_count = sum(1 for a, b in zip(th["corrupt"], ref_th["corrupt"]) if a == b)
        clean_lists[cs] = th["clean"]
        transcript_checks[cs] = {"reference_student_seed": ref_seed, "reference_result_json": ref_rel, "reference_result_json_sha256": sha256_file(ROOT / ref_rel), "rows_compared": len(th["clean"]), "clean_transcripts_match_reference": clean_list_eq, "corrupt_transcripts_match_reference": corrupt_list_eq, "clean_row_hash_matches": clean_match_count, "corrupt_row_hash_matches": corrupt_match_count, "clean_joined_sha_match": th["dev_clean_joined_sha256"] == ref_th.get("dev_clean_joined_sha256"), "corrupt_joined_sha_match": th["dev_corrupt_joined_sha256"] == ref_th.get("dev_corrupt_joined_sha256"), "note": "transcript SHA comparison distinguishes Whisper generation drift from downstream numeric differences when interpreting reproduction abs diffs"}
    transcript_cross_run = {}
    if "701" in clean_lists and "702" in clean_lists:
        transcript_cross_run = {"clean_transcripts_identical_701_vs_702": clean_lists["701"] == clean_lists["702"], "clean_rows_compared": len(clean_lists["701"]), "clean_row_hash_matches": sum(1 for a, b in zip(clean_lists["701"], clean_lists["702"]) if a == b)}
    # checkpoint integrity after runs
    checkpoints_after = []
    for c in ctx["checkpoints"]:
        cp = ROOT / c["local_checkpoint"]
        sha_after = sha256_file(cp)
        src_rj = None
        checkpoints_after.append({"name": c["name"], "kind": c["kind"], "seed": c["seed"], "variants_per_row": c.get("variants_per_row"), "source_artifact": c["source_artifact"], "source_run": c["source_run"], "local_checkpoint": c["local_checkpoint"], "bytes": c["bytes"], "checkpoint_sha256_before": c["checkpoint_sha256"], "checkpoint_sha256_after": sha_after, "expected_sha256": c["expected_sha256"], "matches_manifest": sha_after == c["expected_sha256"], "unchanged": sha_after == c["checkpoint_sha256"], "parameter_count": c["parameter_count"]})
    checkpoints_ok = bool(len(checkpoints_after) == 12 and all(c["matches_manifest"] and c["unchanged"] for c in checkpoints_after))
    teacher_copy_ok = all((ROOT / c["path"]).exists() and sha256_file(ROOT / c["path"]) == c["sha256"] == ctx["teacher_ref"]["sha256"] for c in ctx["teacher_ref"]["copies"])
    source_result_jsons_ok = all((ROOT / m["local_result_json"]).exists() and sha256_file(ROOT / m["local_result_json"]) == m["result_json_sha256"] for m in ctx["student_manifest"]["members"]) and all((ROOT / t["local_result_json"]).exists() and sha256_file(ROOT / t["local_result_json"]) == t["source_result_json_sha256"] for t in ctx["teacher_ref"]["members"])
    manifests_ok = bool(teacher_copy_ok and source_result_jsons_ok and sha256_file(ARTIFACT_ROOT / "teacher_manifest.json") == ctx["teacher_ref"]["sha256"] and sha256_file(ARTIFACT_ROOT / "student_manifest.json") == ctx["student_manifest_sha256"] and sha256_file(ARTIFACT_ROOT / "quoted_student_teacher_reference.json") == ctx["quoted_reference_sha256"])
    # queue proof
    leases_before = queue_before.get("leases", [])
    leases_after = queue_after.get("leases", [])
    our_active_after = [l for l in leases_after if l.get("task_id") in TASKS or l.get("owner") == OWNER]
    queue_leases_clear_before_claims = bool(len(leases_before) == 0)
    queue_leases_clear_after = bool(len(leases_after) == 0 and len(our_active_after) == 0)
    target_states_after = queue_after.get("target_task_states", {})
    queue_outcomes = {str(r["corrupt_seed"]): r.get("queue_outcome") for r in enriched_runs}
    runs_ok = bool(len(enriched_runs) == 2 and all(r.get("returncode") == 0 and not r.get("missing_result") and r.get("result_verified") is True and r.get("remote_cleaned") is True for r in enriched_runs))
    if not rebuild_mode:
        runs_ok = runs_ok and all(r.get("queue_outcome") == "done" for r in enriched_runs)
    pv_ok = bool(len(payload_by_seed) == 2 and all(p["pipeline_validation"].get("passed") is True for p in payload_by_seed.values()))
    hypothesis_per_run_matches = bool(hypothesis is not None and all(hypothesis["per_run"][cs]["matches_remote_per_run_assessment"] for cs in ("701", "702")))
    all_transcripts_match = bool(len(transcript_checks) == 2 and all(t["clean_transcripts_match_reference"] and t["corrupt_transcripts_match_reference"] for t in transcript_checks.values()))
    overall_success = bool(runs_ok and pv_ok and checkpoints_ok and manifests_ok and queue_gate and queue_leases_clear_before_claims and queue_leases_clear_after and not errors and hypothesis_per_run_matches)
    limitations = list(payload_by_seed.get("701", payload_by_seed.get("702", {})).get("limitations", [])) if payload_by_seed else []
    if not limitations:
        limitations = ["All six students share the same teacher and training data (correlated errors); corruptions are finite synthetic transcript perturbations (deletion, uh substitution, half-prefix truncation, local repetition), not real streaming ASR errors; the single 240-row validation split is reused with no fresh holdout; latency is head-only excluding the ASR/text encoders and decoding; results are evaluation-only, advisory, effect-free, with no training, no new checkpoints, and no manifest edits."]
    extra_limitations = [
        "All comparisons use the same shared clean/corrupt feature tensors per run and both corrupt seeds are evaluated on one GPU each; no new training, no checkpoint writes, no manifest edits.",
        "The quoted four-student baseline (.955208 clean / .91875 corrupt) comes from historical seeds 233-236 result.json; per-run single-student metrics are reproduced and compared separately, and the sensitivity using the same-run four-student single mean is reported alongside the predeclared rule.",
    ]
    limitations = limitations + extra_limitations
    aggregate = {
        "schema": AGGREGATE_SCHEMA,
        "timeline": TIMELINE, "owner": OWNER, "group": GROUP,
        "artifact_root": rel_posix(ARTIFACT_ROOT),
        "evaluation_only": True, "advisory_only": True, "effect_free": True, "execution_authorized": False,
        "no_training": True, "new_checkpoints_created": False, "checkpoint_or_manifest_modified": False,
        "design": {
            "title": "SLUE-HVB distilled student seed-ensemble (seeds 233-238) evaluation-only wave",
            "question": "Does averaging inference probabilities of the four variants=3 distilled 192-hidden students (seeds 233-236) shrink the corrupt accuracy gap to same-run teacher top6 by at least half while preserving clean accuracy, at 4 heads / 4,787,748 bytes vs teacher top6 6 heads / 7,182,774 bytes?",
            "predeclared_primary": "students4_233_236_mean_prob",
            "predeclared_exploratory": ["students2_233_234_mean_prob", "students3_233_235_mean_prob", "students6_233_238_mean_prob (includes variants=5 seeds 237/238; secondary exploratory)"],
            "predeclared_aggregation_control": "students4_233_236_mean_logits_softmax",
            "single_students": ["student_single_seed%d" % s for s in EXPECTED_STUDENT_SEEDS],
            "teacher_reference": "teacher_top6_mean_prob; teacher_best_single is post-hoc descriptive among teacher singles",
            "no_subset_search": True, "no_cherry_picking": True,
            "corrupt_seeds": {"gpuhub-a": 701, "gpuhub-b": 702},
            "shared_features_per_run": "one clean [240,1536] and one corrupt [240,1536] tensor computed once per run and reused by all 6 students + 6 teacher heads",
            "latency": "head-only batch=1 interleaved single round with 20 warmup + 200 timed samples per entry, per-call CUDA sync, entry aggregation included, encoder/decoding excluded",
        },
        "manifests": {
            "student_manifest": {"path": rel_posix(ARTIFACT_ROOT / "student_manifest.json"), "sha256": sha256_file(ARTIFACT_ROOT / "student_manifest.json")},
            "teacher_manifest": {"path": rel_posix(ARTIFACT_ROOT / "teacher_manifest.json"), "sha256": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"), "reference_source": TEACHER_MANIFEST_REFERENCE, "copies_identical": ctx["teacher_ref"]["copies"]},
            "quoted_student_teacher_reference": {"path": rel_posix(ARTIFACT_ROOT / "quoted_student_teacher_reference.json"), "sha256": sha256_file(ARTIFACT_ROOT / "quoted_student_teacher_reference.json")},
            "preflight_report": {"path": rel_posix(ARTIFACT_ROOT / "preflight_report.json"), "sha256": sha256_file(ARTIFACT_ROOT / "preflight_report.json") if (ARTIFACT_ROOT / "preflight_report.json").exists() else None},
        },
        "quoted_student_teacher_reference": {"path": rel_posix(ARTIFACT_ROOT / "quoted_student_teacher_reference.json"), "sha256": sha256_file(ARTIFACT_ROOT / "quoted_student_teacher_reference.json"), "quoted": True, "content": ctx["quoted_reference"]},
        "teacher_best_single_by_corrupt_seed": {cs: {"selected_member": payload_by_seed[cs].get("teacher_best_single", {}).get("selected_member"), "clean_accuracy": payload_by_seed[cs].get("teacher_best_single", {}).get("clean_accuracy"), "corrupt_accuracy": payload_by_seed[cs].get("teacher_best_single", {}).get("corrupt_accuracy"), "selection_rule": payload_by_seed[cs].get("teacher_best_single", {}).get("selection_rule")} for cs in sorted(payload_by_seed.keys())},
        "pilot_teacher_top6_by_corrupt_seed": {cs: {"clean_accuracy": ctx["pilot_refs"][cs]["clean"]["accuracy"], "clean_macro_f1": ctx["pilot_refs"][cs]["clean"]["macro_f1"], "corrupt_accuracy": ctx["pilot_refs"][cs]["corrupt"]["accuracy"], "corrupt_macro_f1": ctx["pilot_refs"][cs]["corrupt"]["macro_f1"], "clean_non_overlap_accuracy": ctx["pilot_refs"][cs]["clean"]["non_overlap_accuracy"], "corrupt_non_overlap_accuracy": ctx["pilot_refs"][cs]["corrupt"]["non_overlap_accuracy"], "total_checkpoint_bytes": ctx["pilot_refs"][cs]["total_checkpoint_bytes"], "pilot_result_json": ctx["pilot_refs"][cs]["pilot_result_json"], "pilot_result_json_sha256": ctx["pilot_refs"][cs]["pilot_result_json_sha256"]} for cs in ("701", "702")},
        "runs": enriched_runs,
        "reproduction_validation": {
            "tolerance": {"accuracy_rows": 2, "accuracy_total_abs": 2.0 / 240.0, "non_overlap_abs": 2.0 / 194.0, "macro_f1_abs": 0.01, "strict_1e-9_also_reported": True},
            "per_run": {cs: {"pipeline_validation_passed": payload_by_seed[cs]["pipeline_validation"]["passed"], "strict_1e-9_passed": payload_by_seed[cs]["pipeline_validation"]["strict_1e-9_passed"], "within_tolerance_count": payload_by_seed[cs]["pipeline_validation"]["within_tolerance_count"], "evaluated_check_count": payload_by_seed[cs]["pipeline_validation"]["evaluated_check_count"], "max_abs_diff": payload_by_seed[cs]["pipeline_validation"]["max_abs_diff"], "max_accuracy_diff_rows": payload_by_seed[cs]["pipeline_validation"]["max_accuracy_diff_rows"], "applicable_student_historical_corrupt_checks": payload_by_seed[cs]["pipeline_validation"]["applicable_student_historical_corrupt_checks"]} for cs in sorted(payload_by_seed.keys())},
            "student_clean_reproduction_by_seed": student_clean_rep,
            "student_corrupt_historical_reproduction_by_seed": student_corrupt_rep,
            "teacher_top6_reproduction_vs_pilot_by_corrupt_seed": teacher_top6_rep,
            "transcript_reproducibility": transcript_checks,
            "transcript_clean_cross_run": transcript_cross_run,
            "all_transcripts_match_historical_reference": all_transcripts_match,
            "teacher_single_pilot_checks_informational": {cs: payload_by_seed[cs]["pipeline_validation"].get("teacher_single_pilot_checks_informational") for cs in sorted(payload_by_seed.keys())},
            "note": "Diffs are reported per field (strict 1e-9 and tolerance-aware). Historical student metrics were saved in eval mode with the same feature pipeline; teacher top6 pilot references agree with same-run student result.json teacher_top6_metrics. Transcript hash comparison distinguishes Whisper decoding drift from downstream numeric differences.",
        },
        "predeclared_comparisons": {"entries": two_run_entries, "definition_count": len(names), "note": "Fixed predeclared comparison list; students2/3/6 are cumulative exploratory comparators; students4 mean-logits-softmax is the aggregation secondary control; teacher_best_single is post-hoc descriptive and not predeclared for the hypothesis."},
        "summary_table": summary_table,
        "hypothesis_assessment": hypothesis,
        "checkpoint_integrity": {
            "new_checkpoints_created": False, "checkpoint_files_modified": False, "total_heads": 12,
            "student_heads": 6, "teacher_heads": 6, "student_bytes_each": EXPECTED_STUDENT_BYTES, "teacher_bytes_each": EXPECTED_TEACHER_BYTES,
            "students4_233_236_total_bytes": EXPECTED_COSTS["students4_233_236_mean_prob"], "students6_233_238_total_bytes": EXPECTED_COSTS["students6_233_238_mean_prob"], "teacher_top6_total_bytes": EXPECTED_COSTS["teacher_top6_mean_prob"],
            "records": checkpoints_after, "all_unchanged_and_match_manifests": checkpoints_ok,
            "teacher_manifest_copies_unchanged": teacher_copy_ok, "source_result_json_files_unchanged": source_result_jsons_ok, "manifests_ok": manifests_ok,
        },
        "queue_proof": {
            "owner": OWNER, "group": GROUP,
            "gate_required_before_claim": "global leases=[]", "gate_passed": bool(queue_gate),
            "before_claims": queue_before, "claims_without_fence_tokens": claim_records, "after_runs": queue_after,
            "rebuild_mode": bool(rebuild_mode), "rebuilt_from_saved_result_json": bool(rebuild_mode),
            "queue_outcome_recorded_during_original_release": queue_outcomes,
            "audit_events_for_owner": audit_events or [],
            "queue_slot_reconciliation_note": ("Original release marked both slots failed because the runner manifests_sha_match check compared a LF string hash against the CRLF file bytes (false negative). The fixed check compares each result.json manifest SHA against the upload-time preflight_report SHA and current file bytes (no loosening); both already-retrieved result.json files re-verify with all checks passing. No GPU rerun was performed; queue slots remain in their recorded terminal state and leases are empty." if rebuild_mode else "normal full run"),
            "queue_leases_clear_before_claims": queue_leases_clear_before_claims,
            "our_active_leases_after": our_active_after,
            "queue_leases_clear_after": queue_leases_clear_after,
            "target_task_states_after": target_states_after,
        },
        "limitations": limitations,
        "contract": {"query_or_none_only": True, "overlap_status": "abstain", "low_confidence_status": "abstain", "execution_authorized": False, "effect_free": True, "effect_invoked": False, "evaluation_only": True, "advisory_only": True, "training_performed": False, "new_checkpoints_created": False, "checkpoint_or_manifest_modified": False},
        "overall_success": overall_success,
        "verification_rebuild": {"rebuilt_after_run": bool(rebuild_mode), "gpu_rerun_performed": False if rebuild_mode else None, "reason": ("Rebuilt locally from the two already-retrieved result.json files after fixing a Windows CRLF/LF manifest-hash false negative in the runner verification and a student entry-name lookup bug in aggregate; no data or integrity checks were loosened." if rebuild_mode else None)},
        "errors": errors,
        "runner_wall_seconds": time.perf_counter() - AGGREGATE_START_TIME,
        "captured_at_utc": utc_now(),
    }
    (ARTIFACT_ROOT / "aggregate.json").write_text(json.dumps(aggregate, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return aggregate


AGGREGATE_START_TIME = time.perf_counter()


def full_run(ev, args):
    global AGGREGATE_START_TIME
    AGGREGATE_START_TIME = time.perf_counter()
    ctx = build_context(ev)
    report = run_local_preflight(ev, ctx, write_report=True)
    log("local preflight: all_passed=" + str(report["all_passed"]) + " leases_at_preflight=" + str(len(report["queue_readonly_snapshot_after"]["leases"])) + " model_bytes=" + str(report["input_summary"]["model_bytes_for_upload"]) + " validation_wavs=" + str(report["input_summary"]["validation_audio"]["files_read"]))
    if not report["all_passed"]:
        log("ABORT before queue interaction: local preflight failed: " + "; ".join(report["errors"][:8]))
        return 1
    from queue_store_impl import QueueStore
    store = QueueStore(QUEUE)
    log("queue before claims: reading status")
    st_before = store.status()
    queue_before = {
        "captured_at_utc": utc_now(), "revision": st_before["plan"].get("revision"), "digest": st_before.get("digest"),
        "audit": st_before.get("audit"), "leases": st_before.get("leases", []), "lease_count": len(st_before.get("leases", [])),
        "target_task_states": {t["id"]: t.get("state") for t in st_before["plan"].get("tasks", []) if t.get("id") in TASKS},
        "resources": {r["id"]: r.get("state") for r in st_before["plan"].get("resources", []) if r.get("id") in ("gpuhub-a", "gpuhub-b")},
    }
    log("queue gate: leases=" + json.dumps(st_before.get("leases", [])))
    if len(st_before.get("leases", [])) != 0:
        log("ABORT: queue leases are not empty; refusing to claim GPU resources until leases=[]")
        return 2
    resources_ready = all(st_before["plan"]["resources"][[r["id"] for r in st_before["plan"]["resources"]].index(m["resource"])]["state"] == "ready" for m in TASKS.values())
    if not resources_ready:
        log("ABORT: required GPUHub resources are not ready")
        return 2
    provider_cfg = json.loads((pathlib.Path.home() / ".hyperreactor/resource-queue/providers.local.json").read_text())
    existing = {t["id"]: t for t in st_before["plan"]["tasks"]}
    for tid, m in TASKS.items():
        if tid not in existing:
            store.enqueue(task_obj(tid, m), OWNER)
            log("[" + tid + "] enqueued new task slot")
        elif existing[tid]["state"] in {"done", "failed", "expired", "cancelled"}:
            store.requeue(tid, OWNER, detail="reused terminal calibrated-small slot for evaluation-only distilled student ensemble wave corrupt_seed=%d" % m["corrupt_seed"])
            log("[" + tid + "] requeued terminal task slot")
        elif existing[tid]["state"] == "queued":
            log("[" + tid + "] task slot already queued")
        else:
            log("ABORT: task slot not claimable: " + tid + " state=" + str(existing[tid]["state"]))
            return 2
    claim_records = []
    results = []
    with concurrent.futures.ThreadPoolExecutor(2) as ex:
        futs = {ex.submit(claim_run, tid, m, ctx, store, claim_records, provider_cfg): (tid, m) for tid, m in TASKS.items()}
        for fut, item in futs.items():
            try:
                results.append(fut.result())
            except Exception as exc:
                log("future exception for " + item[0] + ": " + repr(exc))
                results.append({"task_id": item[0], "resource": item[1]["resource"], "corrupt_seed": item[1]["corrupt_seed"], "returncode": -1, "missing_result": True, "remote_cleaned": False, "remote_cleanup_rc": None, "result_verified": False, "queue_outcome": "failed", "error_class": type(exc).__name__, "error": repr(exc)})
    for r in results:
        if "remote_cleaned" not in r:
            r["remote_cleaned"] = False
    local_dirs = {r["task_id"]: ARTIFACT_ROOT / r["task_id"] for r in results}
    # write per-run result_meta.json (relative paths, no tokens, no local absolute paths)
    for r in results:
        ld = local_dirs[r["task_id"]]
        ld.mkdir(parents=True, exist_ok=True)
        meta = {
            "schema": "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval-result-meta/1",
            "timeline": TIMELINE, "owner": OWNER, "group": GROUP,
            "task_id": r["task_id"], "resource": r["resource"], "corrupt_seed": r["corrupt_seed"],
            "returncode": r.get("returncode"), "missing_result": r.get("missing_result"),
            "result_verified": r.get("result_verified"), "failed_checks": r.get("failed_checks"),
            "error": r.get("error"),
            "result_json": rel_posix(ld / "result.json") if (ld / "result.json").exists() else None,
            "result_json_sha256": sha256_file(ld / "result.json") if (ld / "result.json").exists() else None,
            "remote_result_json_sha256": r.get("remote_result_json_sha256"), "remote_result_sha_match": r.get("remote_result_sha_match"),
            "remote_cleaned": r.get("remote_cleaned"), "remote_cleanup_rc": r.get("remote_cleanup_rc"),
            "queue_outcome": r.get("queue_outcome"), "claim": r.get("claim"),
            "remote_preflight": r.get("remote_preflight"), "upload": r.get("upload"),
            "remote_seconds": r.get("remote_seconds"), "verification_checks": r.get("verification_checks"),
            "stdout_log": rel_posix(ld / "stdout.log") if (ld / "stdout.log").exists() else None,
            "stderr_log": rel_posix(ld / "stderr.log") if (ld / "stderr.log").exists() else None,
            "payload_summary": r.get("payload_summary"),
            "captured_at_utc": utc_now(),
        }
        (ld / "result_meta.json").write_text(json.dumps(meta, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    st_after = store.status()
    queue_after = {
        "captured_at_utc": utc_now(), "revision": st_after["plan"].get("revision"), "digest": st_after.get("digest"),
        "audit": st_after.get("audit"), "leases": st_after.get("leases", []), "lease_count": len(st_after.get("leases", [])),
        "our_active_leases": [l for l in st_after.get("leases", []) if l.get("task_id") in TASKS or l.get("owner") == OWNER],
        "target_task_states": {t["id"]: t.get("state") for t in st_after["plan"].get("tasks", []) if t.get("id") in TASKS},
        "resources": {r["id"]: r.get("state") for r in st_after["plan"].get("resources", []) if r.get("id") in ("gpuhub-a", "gpuhub-b")},
    }
    log("queue after runs: leases=" + str(len(queue_after["leases"])) + " our_active=" + str(len(queue_after["our_active_leases"])) + " target_states=" + json.dumps(queue_after["target_task_states"], sort_keys=True))
    aggregate = build_aggregate(ev, ctx, results, claim_records, queue_before, queue_after, True)
    log(json.dumps({
        "schema": AGGREGATE_SCHEMA, "overall_success": aggregate["overall_success"], "errors": aggregate["errors"],
        "run_summaries": [{"corrupt_seed": r["corrupt_seed"], "returncode": r.get("returncode"), "result_verified": r.get("result_verified"), "remote_cleaned": r.get("remote_cleaned"), "queue_outcome": r.get("queue_outcome")} for r in aggregate["runs"]],
        "hypothesis_assessment": {"classification": aggregate["hypothesis_assessment"]["classification"] if aggregate.get("hypothesis_assessment") else None, "both_runs_passed": aggregate["hypothesis_assessment"]["both_runs_passed"] if aggregate.get("hypothesis_assessment") else None, "conclusion": aggregate["hypothesis_assessment"]["conclusion"] if aggregate.get("hypothesis_assessment") else None},
        "queue_proof": {"gate_passed": aggregate["queue_proof"]["gate_passed"], "queue_leases_clear_before_claims": aggregate["queue_proof"]["queue_leases_clear_before_claims"], "queue_leases_clear_after": aggregate["queue_proof"]["queue_leases_clear_after"]},
        "checkpoint_integrity_ok": aggregate["checkpoint_integrity"]["all_unchanged_and_match_manifests"],
        "summary_table_primary": [x for x in aggregate["summary_table"] if x["name"] in ("students4_233_236_mean_prob", "students6_233_238_mean_prob", "teacher_top6_mean_prob", "teacher_best_single")],
    }, ensure_ascii=False, sort_keys=True))
    return 0 if aggregate["overall_success"] else 1


def task_obj(tid, m):
    return {
        "id": tid,
        "purpose": "SLUE-HVB evaluation-only distilled student ensemble predeclared comparison wave (seeds 233-238; corrupt seeds 701/702; 6 students + 6 teacher heads; shared validation features)",
        "priority": 38,
        "state": "queued",
        "required": {"resource_id": m["resource"], "cpu_threads": 8, "ram_gib": 24, "gpu_vram_gib": 8, "gpu_indices": [0], "subscription_concurrency": 0},
        "allocation": None, "queued_at_us": 1, "deadline_us": None, "lease_expires_at_us": None,
        "context": {"resume_ref": "experiment://slue-hvb-asr-robust-small/" + tid, "owner_label": GROUP, "notes": "CC-BY-4.0 SLUE-HVB; frozen Whisper-small/DistilBERT; evaluation-only; shared clean/corrupt features; predeclared mean-probability comparisons; no training; no new checkpoints; effect-free; head-only latency"},
        "checkpoint": None,
    }


def read_owner_audit_events():
    db = (QUEUE / "state.sqlite3").resolve()
    conn = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=30)
    try:
        rows = conn.execute("SELECT seq, at_us, action, actor, task_id, resource_id, detail, state_digest FROM audit WHERE actor=? ORDER BY seq", (OWNER,)).fetchall()
        return [{"seq": r[0], "at_us": r[1], "action": r[2], "actor": r[3], "task_id": r[4], "resource_id": r[5], "detail": r[6], "state_digest": r[7]} for r in rows]
    finally:
        conn.close()


def load_existing_context(ev):
    preflight_report_path = ARTIFACT_ROOT / "preflight_report.json"
    if not preflight_report_path.exists():
        raise RuntimeError("missing preflight_report.json for aggregate-only rebuild")
    preflight_report = json.loads(preflight_report_path.read_text(encoding="utf-8"))
    teacher_ref = build_teacher_reference()
    pilot_refs = build_pilot_references()
    student_manifest = json.loads((ARTIFACT_ROOT / "student_manifest.json").read_text(encoding="utf-8"))
    rebuilt_sm = build_student_manifest(teacher_ref, pilot_refs, ev)
    if rebuilt_sm != student_manifest:
        raise RuntimeError("uploaded student_manifest.json does not match current local artifacts")
    quoted_reference = json.loads((ARTIFACT_ROOT / "quoted_student_teacher_reference.json").read_text(encoding="utf-8"))
    rebuilt_q = build_quoted_reference(student_manifest, pilot_refs, teacher_ref)
    if rebuilt_q != quoted_reference:
        raise RuntimeError("uploaded quoted_student_teacher_reference.json does not match current local artifacts")
    upload_shas = {k: preflight_report["artifacts"][k]["sha256"] for k in ("student_manifest", "teacher_manifest", "quoted_reference")}
    current_shas = {"student_manifest": sha256_file(ARTIFACT_ROOT / "student_manifest.json"), "teacher_manifest": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"), "quoted_reference": sha256_file(ARTIFACT_ROOT / "quoted_student_teacher_reference.json")}
    if upload_shas != current_shas:
        raise RuntimeError("manifest files changed bytes since upload-time preflight: upload=%s current=%s" % (upload_shas, current_shas))
    model_files = collect_model_files()
    file_by_rel = {f["rel"]: f["local_path"] for f in model_files}
    required_shas = {rel: sha256_file(file_by_rel[rel]) for rel in MODEL_REQUIRED}
    checkpoints = collect_checkpoint_records(student_manifest, teacher_ref)
    return {
        "teacher_ref": teacher_ref, "student_manifest": student_manifest,
        "student_manifest_sha256": current_shas["student_manifest"],
        "pilot_refs": pilot_refs, "quoted_reference": quoted_reference,
        "quoted_reference_sha256": current_shas["quoted_reference"],
        "teacher_manifest_sha256": current_shas["teacher_manifest"],
        "model_files": model_files, "model_required_sha256": required_shas,
        "checkpoints": checkpoints, "preflight_report": preflight_report,
        "upload_time_manifest_sha256": upload_shas, "current_manifest_sha256": current_shas,
    }


def aggregate_only_run(ev, args):
    ctx = load_existing_context(ev)
    results = []
    for tid, m in TASKS.items():
        ld = ARTIFACT_ROOT / tid
        meta_path = ld / "result_meta.json"
        if not meta_path.exists() or not (ld / "result.json").exists():
            raise RuntimeError("missing retrieved artifact files for " + tid)
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        r = {
            "task_id": tid, "resource": m["resource"], "corrupt_seed": m["corrupt_seed"],
            "returncode": meta.get("returncode"), "missing_result": meta.get("missing_result"),
            "remote_cleaned": meta.get("remote_cleaned"), "remote_cleanup_rc": meta.get("remote_cleanup_rc"),
            "queue_outcome": meta.get("queue_outcome"), "claim": meta.get("claim"),
            "remote_result_json_sha256": meta.get("remote_result_json_sha256"), "remote_result_sha_match": meta.get("remote_result_sha_match"),
            "remote_preflight": meta.get("remote_preflight"), "upload": meta.get("upload"), "remote_seconds": meta.get("remote_seconds"),
            "error": meta.get("error"),
        }
        saved_sha = meta.get("result_json_sha256")
        actual_sha = sha256_file(ld / "result.json")
        if saved_sha and actual_sha != saved_sha:
            raise RuntimeError("retrieved result.json bytes differ from saved result_meta sha for " + tid)
        ver = verify_local_artifacts(ld, m, ctx)
        r.update(ver)
        r["saved_result_json_sha256_matches_meta"] = bool(saved_sha == actual_sha)
        payload = json.loads((ld / "result.json").read_text(encoding="utf-8"))
        integrity = {
            "payload_student_manifest_sha256": payload.get("student_manifest_sha256"),
            "payload_teacher_manifest_sha256": payload.get("teacher_manifest_sha256"),
            "upload_time_preflight_student_manifest_sha256": ctx["upload_time_manifest_sha256"]["student_manifest"],
            "upload_time_preflight_teacher_manifest_sha256": ctx["upload_time_manifest_sha256"]["teacher_manifest"],
            "current_student_manifest_file_sha256": ctx["current_manifest_sha256"]["student_manifest"],
            "current_teacher_manifest_file_sha256": ctx["current_manifest_sha256"]["teacher_manifest"],
            "payload_student_equals_upload_time_and_current": bool(payload.get("student_manifest_sha256") == ctx["upload_time_manifest_sha256"]["student_manifest"] == ctx["current_manifest_sha256"]["student_manifest"]),
            "payload_teacher_equals_upload_time_and_current": bool(payload.get("teacher_manifest_sha256") == ctx["upload_time_manifest_sha256"]["teacher_manifest"] == ctx["current_manifest_sha256"]["teacher_manifest"]),
            "saved_result_json_sha256": actual_sha,
            "saved_result_json_sha256_matches_result_meta": bool(saved_sha == actual_sha),
            "remote_result_json_sha256_recorded": meta.get("remote_result_json_sha256"),
            "remote_result_sha_match_recorded": meta.get("remote_result_sha_match"),
        }
        integrity_ok = bool(integrity["payload_student_equals_upload_time_and_current"] and integrity["payload_teacher_equals_upload_time_and_current"] and integrity["saved_result_json_sha256_matches_result_meta"] and meta.get("remote_result_sha_match") is True)
        if not integrity_ok:
            raise RuntimeError("real integrity check failed during aggregate-only rebuild for " + tid)
        r["manifest_integrity_evidence"] = integrity
        r["verification_checks"] = {**r.get("verification_checks", {}), "manifest_integrity_vs_upload_time_preflight": True, "saved_result_json_sha_matches_meta": True}
        new_meta = dict(meta)
        new_meta.update({
            "result_verified": r.get("result_verified"), "failed_checks": r.get("failed_checks"),
            "verification_checks": r.get("verification_checks"), "payload_summary": r.get("payload_summary"),
            "result_json": rel_posix(ld / "result.json"),
            "result_json_sha256": actual_sha,
            "manifest_integrity_evidence": integrity,
            "local_reverification": {
                "rebuilt_from_saved_result_json": True, "gpu_rerun_performed": False,
                "fixed_checks": ["manifests_sha_match now compares each result.json manifest SHA against the upload-time preflight_report artifact SHA and current file bytes (Windows CRLF-safe file hashing); aggregate student lookup fixed to use student_single_seed* entry names."],
                "queue_outcome_note": ("Original release recorded outcome=failed because the runner verification falsely failed manifests_sha_match (LF string hash vs CRLF file hash); all real integrity checks pass on local re-verification of the retrieved result.json. No GPU rerun; queue slot remains terminal failed; leases empty." if meta.get("queue_outcome") == "failed" else None),
                "captured_at_utc": utc_now(),
            },
        })
        meta_path.write_text(json.dumps(new_meta, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        results.append(r)
    results.sort(key=lambda x: x["corrupt_seed"])
    st_now = read_only_queue_snapshot()
    queue_after = {
        "captured_at_utc": utc_now(), "revision": st_now["revision"], "plan_json_sha256": st_now["plan_json_sha256"],
        "audit": st_now["audit"], "leases": st_now["leases"], "lease_count": len(st_now["leases"]),
        "our_active_leases": [l for l in st_now["leases"] if l.get("task_id") in TASKS or l.get("owner") == OWNER],
        "target_task_states": st_now["target_task_states"], "resources": st_now["resources"],
    }
    queue_before = {
        "captured_at_utc": utc_now(), "reconstructed_after_fact": True,
        "source": "full-run stdout log line 'queue gate: leases=[]' plus queue audit requeue/claim events; the exact pre-claim revision snapshot was not persisted before the aggregate crash",
        "leases": [], "lease_count": 0,
        "note": "Full run gated on global leases=[] before requeue/claim; both claims were released and current leases snapshot is empty.",
    }
    claim_records = [r["claim"] for r in results if r.get("claim")]
    audit_events = read_owner_audit_events()
    aggregate = build_aggregate(ev, ctx, results, claim_records, queue_before, queue_after, True, rebuild_mode=True, audit_events=audit_events)
    log(json.dumps({
        "mode": "aggregate-only-rebuild", "overall_success": aggregate["overall_success"], "errors": aggregate["errors"],
        "run_summaries": [{"corrupt_seed": r["corrupt_seed"], "returncode": r.get("returncode"), "result_verified": r.get("result_verified"), "failed_checks": r.get("failed_checks"), "queue_outcome": r.get("queue_outcome")} for r in aggregate["runs"]],
        "hypothesis_assessment": {"classification": aggregate["hypothesis_assessment"]["classification"], "both_runs_passed": aggregate["hypothesis_assessment"]["both_runs_passed"], "conclusion": aggregate["hypothesis_assessment"]["conclusion"]},
        "queue_proof": {"gate_passed": aggregate["queue_proof"]["gate_passed"], "queue_leases_clear_before_claims": aggregate["queue_proof"]["queue_leases_clear_before_claims"], "queue_leases_clear_after": aggregate["queue_proof"]["queue_leases_clear_after"], "queue_outcome_recorded": aggregate["queue_proof"]["queue_outcome_recorded_during_original_release"]},
        "checkpoint_integrity_ok": aggregate["checkpoint_integrity"]["all_unchanged_and_match_manifests"],
        "reproduction": {cs: aggregate["reproduction_validation"]["per_run"][cs] for cs in sorted(aggregate["reproduction_validation"]["per_run"].keys())},
        "summary_table_primary": [x for x in aggregate["summary_table"] if x["name"] in ("students4_233_236_mean_prob", "students2_233_234_mean_prob", "students3_233_235_mean_prob", "students6_233_238_mean_prob", "students4_233_236_mean_logits_softmax", "teacher_top6_mean_prob", "teacher_best_single")],
    }, ensure_ascii=False, sort_keys=True, indent=2))
    return 0 if aggregate["overall_success"] else 1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--preflight-only", action="store_true", help="build manifests/reference and run local dry-run self-checks; never touches queue, SSH or GPU")
    ap.add_argument("--aggregate-only", action="store_true", help="re-verify already retrieved result.json files and rebuild result_meta/aggregate locally; no queue, SSH or GPU")
    args = ap.parse_args()
    started = time.perf_counter()
    ev = load_eval_module()
    if args.aggregate_only:
        return aggregate_only_run(ev, args)
    if args.preflight_only:
        ctx = build_context(ev)
        report = run_local_preflight(ev, ctx, write_report=True)
        summary = {
            "mode": "preflight-only", "all_passed": report["all_passed"],
            "failed_checks": [k for k, v in report["checks"].items() if not v], "errors": report["errors"][:10],
            "artifacts": report["artifacts"], "input_summary": report["input_summary"],
            "quoted_four_student_mean": {"clean_accuracy_mean": report["quoted_four_student_mean"]["clean_accuracy_mean"], "corrupt_accuracy_mean": report["quoted_four_student_mean"]["corrupt_accuracy_mean"]},
            "pilot_teacher_top6": report["pilot_teacher_top6"],
            "syntax_checks": {k: report["syntax_checks"][k] for k in ("compile_ok", "evaluation_only_static_passed", "weights_only_true_count", "has_torch_save", "has_backward", "has_train_call", "has_optimizer")},
            "self_tests": report["self_tests"],
            "queue_touched": report["queue_touched"], "queue_leases_at_preflight": len(report["queue_readonly_snapshot_after"]["leases"]),
            "remote_operations": report["remote_operations"], "gpu_used": report["gpu_used"],
            "runtime_estimate": report["runtime_estimate"],
            "wall_seconds": time.perf_counter() - started,
        }
        log(json.dumps(summary, ensure_ascii=False, sort_keys=True, indent=2))
        return 0 if report["all_passed"] else 1
    return full_run(ev, args)


if __name__ == "__main__":
    raise SystemExit(main())
