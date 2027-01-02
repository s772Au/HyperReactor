from __future__ import annotations
import concurrent.futures
import hashlib
import io
import json
import os
import pathlib
import statistics
import sys
import time
import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = ROOT.parent / "resource-queue"
sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore

CFG = json.loads((pathlib.Path.home() / ".hyperreactor/resource-queue/providers.local.json").read_text())
OWNER = "codex-hvb-asr-distill-wide-20102"
GROUP = "model-training"
BASE = "/tmp/hr-hvb-asr-distill-wide-20270102"
ARTIFACT_ROOT = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WIDE-SEEDS239-WAVE-20270102"
QUOTED_PATH = ARTIFACT_ROOT / "quoted_previous_4seed.json"
QUOTED_V5_PATH = ARTIFACT_ROOT / "quoted_v5_237_238.json"
LOCAL_AUDIO = pathlib.Path(os.environ.get("SLUE_HVB_AUDIO_ROOT", str(pathlib.Path.home() / ".codex/hvb-private-20270101")))
LOCAL_JSON = ROOT / "hvb_dialogue_samples.jsonl"
LOCAL_SCRIPT = ROOT / "hvb_asr_calibrated_ensemble_distill_wide_head.py"
LOCAL_W = ROOT.parent / "hf-cache/whisper-small"
LOCAL_T = ROOT.parent / "hf-cache/distilbert-multilingual"
DISTILL_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill/1"
WIDE_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-wide/1"
AGGREGATE_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-wide-aggregate/1"
QUOTED_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-quoted-previous/1"
EXPECTED_TEACHER_BYTES = 1197129
EXPECTED_HIDDEN = 192
EXPECTED_WIDTHS = [256, 384]
EXPECTED_VARIANTS = 3
EXPECTED_EPOCHS = 35
EXPECTED_BATCH = 32
EXPECTED_STEPS_PER_WIDTH = 560
EXPECTED_LOSS_SCALE = 1.0 + 1.0 + EXPECTED_VARIANTS * (0.65 + 1.0 + 0.25)
PARAM_COUNTS = {256: 397058, 384: 594050}
TASKS = {
    "hvb-asr-calibrated-small-gpuhub-a-20270101": {"resource": "gpuhub-a", "seed": 239, "corrupt_seed": 701},
    "hvb-asr-calibrated-small-gpuhub-b-20270101": {"resource": "gpuhub-b", "seed": 240, "corrupt_seed": 702},
}
TEACHERS = [
    {"name": "retry3_seed213", "family": "retry3", "seed": 213, "artifact": "SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"name": "retry3_seed214", "family": "retry3", "seed": 214, "artifact": "SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
    {"name": "consistency_seed227", "family": "consistency", "seed": 227, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"name": "consistency_seed228", "family": "consistency", "seed": 228, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
    {"name": "weight2_seed229", "family": "weight2", "seed": 229, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"name": "weight2_seed230", "family": "weight2", "seed": 230, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
]
PREV_SEEDS = [
    {"seed": 233, "corrupt_seed": 701, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101", "wave": "seeds233_234"},
    {"seed": 234, "corrupt_seed": 702, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101", "wave": "seeds233_234"},
    {"seed": 235, "corrupt_seed": 701, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101", "wave": "seeds235_236"},
    {"seed": 236, "corrupt_seed": 702, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101", "wave": "seeds235_236"},
]
V5_SEEDS = [
    {"seed": 237, "corrupt_seed": 701, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-V5-SEEDS237-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"seed": 238, "corrupt_seed": 702, "artifact": "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-V5-SEEDS237-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
]
SEEDS235_AGGREGATE = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102/aggregate.json"
V5_AGGREGATE = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-V5-SEEDS237-WAVE-20270102/aggregate.json"
FIRST_AGGREGATE = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102/aggregate.json"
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
VERIFY_PT_CODE = "\n".join([
    "import json, pathlib, torch",
    "out = {}",
    "for w in (256, 384):",
    "    p = pathlib.Path(\"out\") / (\"result_hidden%d.pt\" % w)",
    "    d = torch.load(str(p), map_location=\"cpu\", weights_only=True)",
    "    state = d.get(\"state_dict\", {})",
    "    out[str(w)] = {\"schema\": d.get(\"schema\"), \"classes\": list(d.get(\"classes\")), \"seed\": int(d.get(\"seed\")), \"hidden_units\": int(d.get(\"hidden_units\")), \"state_dict_keys\": sorted(state.keys()), \"state_dict_shapes\": {k: list(v.shape) for k, v in state.items()}, \"parameter_count\": int(sum(v.numel() for v in state.values())), \"load_weights_only\": True}",
    "print(json.dumps(out))",
])

def log(msg):
    print(msg, flush=True)

def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()

def sha256_file(path):
    return sha256_bytes(pathlib.Path(path).read_bytes())

def rel_posix(path):
    try:
        return pathlib.Path(path).resolve().relative_to(ROOT).as_posix()
    except Exception:
        return str(path)

def rel_workspace(path):
    p = pathlib.Path(path).resolve()
    try:
        return p.relative_to(ROOT).as_posix()
    except Exception:
        try:
            return "../" + p.relative_to(ROOT.parent).as_posix()
        except Exception:
            return str(p)

def _mean(values):
    vals = [float(v) for v in values if v is not None]
    return sum(vals) / len(vals) if vals else None

def _stat_summary(values):
    vals = [float(v) for v in values if v is not None]
    if not vals:
        return None
    out = {"mean": _mean(vals), "min": min(vals), "max": max(vals), "n": len(vals)}
    if len(vals) > 1:
        out["stdev_sample"] = statistics.stdev(vals)
    return out

def selective_from_blocks(clean_block, corrupt_block):
    out = {}
    for t in ("0.70", "0.85"):
        out[t] = {"clean": clean_block["selective"][t], "corrupt": corrupt_block["selective"][t]}
    return out

def teacher_row_from_entry(t):
    return {
        "clean_accuracy": t["clean_accuracy"], "clean_macro_f1": t["clean_macro_f1"],
        "corrupt_accuracy": t["corrupt_accuracy"], "corrupt_macro_f1": t["corrupt_macro_f1"],
        "clean_non_overlap_accuracy": t["clean"]["non_overlap_accuracy"],
        "corrupt_non_overlap_accuracy": t["corrupt"]["non_overlap_accuracy"],
        "selective": selective_from_blocks(t["clean"], t["corrupt"]),
        "threshold_grid": {"clean": t["clean"]["threshold_grid"], "corrupt": t["corrupt"]["threshold_grid"]},
        "p50_ms_head_only": t.get("p50_ms_head_only"), "p95_ms_head_only": t.get("p95_ms_head_only"), "p99_ms_head_only": t.get("p99_ms_head_only"),
        "total_checkpoint_bytes": t.get("total_checkpoint_bytes"),
        "aggregation": t.get("aggregation"), "head_count": t.get("head_count"),
        "member_names": t.get("member_names"), "eval_mode": t.get("eval_mode"),
        "same_features_as_student": t.get("same_features_as_student"), "same_eval_corrupt_seed": t.get("same_eval_corrupt_seed"),
    }

def student_minus_teacher_summary(payload):
    m = payload["metrics"]
    t = payload["teacher_top6_metrics"]
    clean, corrupt = m["clean"], m["corrupt"]
    out = {
        "clean_accuracy": clean["accuracy"] - t["clean_accuracy"],
        "clean_macro_f1": clean["macro_f1"] - t["clean_macro_f1"],
        "corrupt_accuracy": corrupt["accuracy"] - t["corrupt_accuracy"],
        "corrupt_macro_f1": corrupt["macro_f1"] - t["corrupt_macro_f1"],
    }
    for th in ("0.70", "0.85"):
        out["clean_selective_" + th + "_accuracy"] = clean["selective"][th]["accuracy"] - t["clean"]["selective"][th]["accuracy"]
        out["corrupt_selective_" + th + "_accuracy"] = corrupt["selective"][th]["accuracy"] - t["corrupt"]["selective"][th]["accuracy"]
    return out

def metric_row_from_payload(payload, path, quoted):
    m = payload["metrics"]
    clean, corrupt = m["clean"], m["corrupt"]
    t = payload["teacher_top6_metrics"]
    return {
        "seed": int(payload["seed"]), "corrupt_seed": int(payload["corrupt_seed"]), "quoted": bool(quoted),
        "local_result_json": rel_posix(path), "local_result_json_sha256": sha256_file(path),
        "checkpoint_sha256": payload["checkpoint_sha256"], "checkpoint_bytes": int(payload["checkpoint_bytes"]),
        "hidden_units": int(payload["hidden_units"]), "dropout": float(payload["student"]["dropout"]),
        "variants_per_row": int(payload.get("variants_per_row", payload.get("training", {}).get("variants_per_train_row", 3))),
        "clean_accuracy": clean["accuracy"], "clean_macro_f1": clean["macro_f1"],
        "corrupt_accuracy": corrupt["accuracy"], "corrupt_macro_f1": corrupt["macro_f1"],
        "clean_non_overlap_accuracy": clean["non_overlap_accuracy"], "corrupt_non_overlap_accuracy": corrupt["non_overlap_accuracy"],
        "selective": selective_from_blocks(clean, corrupt),
        "p50_ms_head_only": m.get("p50_ms_head_only"), "p95_ms_head_only": m.get("p95_ms_head_only"), "p99_ms_head_only": m.get("p99_ms_head_only"),
        "eval_mode_before_metrics": payload.get("student", {}).get("eval_mode_before_metrics"),
        "teacher_top6": teacher_row_from_entry(t),
        "student_minus_teacher_top6": student_minus_teacher_summary(payload),
    }

def _row_metric_summary(rows):
    def sel(r, th, split, field):
        try:
            return r["selective"][th][split][field]
        except Exception:
            return None
    return {
        "clean_accuracy": _stat_summary([r["clean_accuracy"] for r in rows]),
        "clean_macro_f1": _stat_summary([r["clean_macro_f1"] for r in rows]),
        "corrupt_accuracy": _stat_summary([r["corrupt_accuracy"] for r in rows]),
        "corrupt_macro_f1": _stat_summary([r["corrupt_macro_f1"] for r in rows]),
        "clean_non_overlap_accuracy": _stat_summary([r.get("clean_non_overlap_accuracy") for r in rows]),
        "corrupt_non_overlap_accuracy": _stat_summary([r.get("corrupt_non_overlap_accuracy") for r in rows]),
        "clean_selective_0.70_accuracy": _stat_summary([sel(r, "0.70", "clean", "accuracy") for r in rows]),
        "clean_selective_0.70_coverage": _stat_summary([sel(r, "0.70", "clean", "coverage") for r in rows]),
        "corrupt_selective_0.70_accuracy": _stat_summary([sel(r, "0.70", "corrupt", "accuracy") for r in rows]),
        "corrupt_selective_0.70_coverage": _stat_summary([sel(r, "0.70", "corrupt", "coverage") for r in rows]),
        "clean_selective_0.85_accuracy": _stat_summary([sel(r, "0.85", "clean", "accuracy") for r in rows]),
        "clean_selective_0.85_coverage": _stat_summary([sel(r, "0.85", "clean", "coverage") for r in rows]),
        "corrupt_selective_0.85_accuracy": _stat_summary([sel(r, "0.85", "corrupt", "accuracy") for r in rows]),
        "corrupt_selective_0.85_coverage": _stat_summary([sel(r, "0.85", "corrupt", "coverage") for r in rows]),
        "p50_ms_head_only": _stat_summary([r.get("p50_ms_head_only") for r in rows]),
        "p95_ms_head_only": _stat_summary([r.get("p95_ms_head_only") for r in rows]),
        "p99_ms_head_only": _stat_summary([r.get("p99_ms_head_only") for r in rows]),
        "checkpoint_bytes": _stat_summary([r.get("checkpoint_bytes") for r in rows]),
        "parameter_count": _stat_summary([r.get("parameter_count") for r in rows]),
    }

def _teacher_row_summary(rows):
    def tsel(r, th, split, field):
        try:
            return r["teacher_top6"]["selective"][th][split][field]
        except Exception:
            return None
    return {
        "clean_accuracy": _stat_summary([r["teacher_top6"]["clean_accuracy"] for r in rows]),
        "clean_macro_f1": _stat_summary([r["teacher_top6"]["clean_macro_f1"] for r in rows]),
        "corrupt_accuracy": _stat_summary([r["teacher_top6"]["corrupt_accuracy"] for r in rows]),
        "corrupt_macro_f1": _stat_summary([r["teacher_top6"]["corrupt_macro_f1"] for r in rows]),
        "clean_non_overlap_accuracy": _stat_summary([r["teacher_top6"].get("clean_non_overlap_accuracy") for r in rows]),
        "corrupt_non_overlap_accuracy": _stat_summary([r["teacher_top6"].get("corrupt_non_overlap_accuracy") for r in rows]),
        "clean_selective_0.70_accuracy": _stat_summary([tsel(r, "0.70", "clean", "accuracy") for r in rows]),
        "clean_selective_0.70_coverage": _stat_summary([tsel(r, "0.70", "clean", "coverage") for r in rows]),
        "corrupt_selective_0.70_accuracy": _stat_summary([tsel(r, "0.70", "corrupt", "accuracy") for r in rows]),
        "corrupt_selective_0.70_coverage": _stat_summary([tsel(r, "0.70", "corrupt", "coverage") for r in rows]),
        "clean_selective_0.85_accuracy": _stat_summary([tsel(r, "0.85", "clean", "accuracy") for r in rows]),
        "clean_selective_0.85_coverage": _stat_summary([tsel(r, "0.85", "clean", "coverage") for r in rows]),
        "corrupt_selective_0.85_accuracy": _stat_summary([tsel(r, "0.85", "corrupt", "accuracy") for r in rows]),
        "corrupt_selective_0.85_coverage": _stat_summary([tsel(r, "0.85", "corrupt", "coverage") for r in rows]),
        "p50_ms_head_only": _stat_summary([r["teacher_top6"].get("p50_ms_head_only") for r in rows]),
        "p95_ms_head_only": _stat_summary([r["teacher_top6"].get("p95_ms_head_only") for r in rows]),
        "p99_ms_head_only": _stat_summary([r["teacher_top6"].get("p99_ms_head_only") for r in rows]),
        "total_checkpoint_bytes": _stat_summary([r["teacher_top6"].get("total_checkpoint_bytes") for r in rows]),
    }

def build_teacher_manifest():
    members = []
    for t in TEACHERS:
        name = t["name"]
        d = ROOT / "artifacts" / t["artifact"] / t["run_dir"]
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError("missing teacher artifact files for " + name)
        payload = json.loads(rj.read_text(encoding="utf-8"))
        if int(payload.get("seed", -1)) != int(t["seed"]):
            raise RuntimeError("teacher seed mismatch for %s: result.json=%s" % (name, payload.get("seed")))
        actual_bytes = cp.stat().st_size
        if actual_bytes != EXPECTED_TEACHER_BYTES:
            raise RuntimeError("teacher checkpoint bytes mismatch for %s: %d != %d" % (name, actual_bytes, EXPECTED_TEACHER_BYTES))
        actual_sha = sha256_file(cp)
        published_sha = payload.get("checkpoint_sha256")
        if published_sha is not None and published_sha != actual_sha:
            raise RuntimeError("teacher checkpoint SHA mismatch vs result.json for %s: %s != %s" % (name, actual_sha, published_sha))
        members.append({
            "name": t["name"], "seed": int(t["seed"]), "family": t["family"],
            "checkpoint_sha256": actual_sha, "bytes": actual_bytes,
            "schema": payload.get("schema"),
            "source_artifact": t["artifact"], "source_run": t["run_dir"],
            "checkpoint_path": "checkpoints/" + t["artifact"] + "/" + t["run_dir"] + "/result.pt",
            "result_json_path": "checkpoints/" + t["artifact"] + "/" + t["run_dir"] + "/result.json",
            "source_result_json_sha256": sha256_file(rj),
        })
    return {
        "schema": "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-teacher-manifest/1",
        "aggregation": "average_probabilities",
        "teacher_count": len(members), "members": members,
    }

def build_quoted_previous_4seed():
    seeds = {}
    for spec in PREV_SEEDS:
        seed = spec["seed"]
        d = ROOT / "artifacts" / spec["artifact"] / spec["run_dir"]
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError("missing quoted previous artifact files for seed %d: %s" % (seed, d))
        payload = json.loads(rj.read_text(encoding="utf-8"))
        if payload.get("schema") != DISTILL_SCHEMA:
            raise RuntimeError("quoted previous schema mismatch for seed %d: %s" % (seed, payload.get("schema")))
        if int(payload.get("seed", -1)) != seed or int(payload.get("corrupt_seed", -1)) != int(spec["corrupt_seed"]):
            raise RuntimeError("quoted previous seed/corrupt_seed mismatch for seed %d" % seed)
        if int(payload.get("hidden_units", -1)) != EXPECTED_HIDDEN or int(payload.get("student", {}).get("hidden_units", -1)) != EXPECTED_HIDDEN:
            raise RuntimeError("quoted previous hidden_units mismatch for seed %d" % seed)
        if int(payload.get("training", {}).get("variants_per_train_row", 0)) != EXPECTED_VARIANTS:
            raise RuntimeError("quoted previous variants_per_train_row mismatch for seed %d" % seed)
        if payload.get("student", {}).get("eval_mode_before_metrics") is not True:
            raise RuntimeError("quoted previous result was not eval-mode before metrics for seed %d" % seed)
        cp_sha = sha256_file(cp)
        if payload.get("checkpoint_sha256") != cp_sha:
            raise RuntimeError("quoted previous checkpoint SHA mismatch for seed %d" % seed)
        if cp.stat().st_size != int(payload.get("checkpoint_bytes", -1)):
            raise RuntimeError("quoted previous checkpoint bytes mismatch for seed %d" % seed)
        row = metric_row_from_payload(payload, rj, True)
        row["source_wave"] = spec["wave"]
        row["source_artifact"] = spec["artifact"]
        row["source_run"] = spec["run_dir"]
        row["local_checkpoint"] = rel_workspace(cp)
        seeds[str(seed)] = row
    rows = [seeds[str(s)] for s in (233, 234, 235, 236)]
    summary = _row_metric_summary(rows)
    teacher_summary = _teacher_row_summary(rows)
    refs = []
    stored = None
    if SEEDS235_AGGREGATE.exists():
        raw = SEEDS235_AGGREGATE.read_bytes()
        agg = json.loads(raw.decode("utf-8"))
        refs.append({"path": rel_workspace(SEEDS235_AGGREGATE), "sha256": sha256_bytes(raw), "quoted": True, "contains": "stored four_seed_student_comparison and teacher_top6_same_run_comparison summaries for quoted seeds 233-236", "schema": agg.get("schema")})
        stored = {"student_summary": agg["four_seed_student_comparison"]["summary"], "teacher_top6_summary": agg["teacher_top6_same_run_comparison"]["summary"], "teacher_manifest": agg.get("teacher_manifest"), "sha256": sha256_bytes(raw), "path": rel_workspace(SEEDS235_AGGREGATE)}
    if FIRST_AGGREGATE.exists():
        raw = FIRST_AGGREGATE.read_bytes()
        refs.append({"path": rel_workspace(FIRST_AGGREGATE), "sha256": sha256_bytes(raw), "quoted": True, "contains": "runs and teacher manifest for quoted seeds 233/234"})
    if V5_AGGREGATE.exists():
        raw = V5_AGGREGATE.read_bytes()
        refs.append({"path": rel_workspace(V5_AGGREGATE), "sha256": sha256_bytes(raw), "quoted": True, "contains": "quoted previous 4seed block and v5 237/238 wave"})
    consistency = {"stored_aggregate_present": stored is not None}
    if stored is not None:
        mismatches = []
        for k, v in summary.items():
            sv = stored["student_summary"].get(k)
            if sv is not None and v is not None and abs(float(v["mean"]) - float(sv["mean"])) > 1e-12:
                mismatches.append("student." + k)
        for k, v in teacher_summary.items():
            sv = stored["teacher_top6_summary"].get(k)
            if sv is not None and v is not None and abs(float(v["mean"]) - float(sv["mean"])) > 1e-12:
                mismatches.append("teacher." + k)
        consistency["common_fields_match_seeds235_stored_summary"] = len(mismatches) == 0
        consistency["mismatches"] = mismatches
        if mismatches:
            raise RuntimeError("quoted 4-seed summary mismatch vs stored seeds235 aggregate: " + ", ".join(mismatches))
    return {
        "schema": QUOTED_SCHEMA,
        "quoted": True,
        "note": "Quoted from pre-existing seeds 233-236 local result.json artifacts (192-hidden, variants=3); metrics are NOT recomputed by this run and are identified by SHA-256.",
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley",
        "license": "CC BY 4.0",
        "seeds": seeds,
        "summary": summary,
        "teacher_top6_summary": teacher_summary,
        "quoted_stored_summary_from_seeds235_aggregate": stored,
        "aggregate_consistency_check": consistency,
        "prior_aggregate_references": refs,
        "publication_notes": {
            "seeds233_234": "Local artifacts from SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102; quoted only, not republished or modified by this run.",
            "seeds235_236": "Local artifacts from SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102; quoted only, not republished or modified by this run.",
        },
        "errors": [],
    }

def build_quoted_v5_237_238():
    seeds = {}
    for spec in V5_SEEDS:
        seed = spec["seed"]
        d = ROOT / "artifacts" / spec["artifact"] / spec["run_dir"]
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError("missing quoted v5 artifact files for seed %d: %s" % (seed, d))
        payload = json.loads(rj.read_text(encoding="utf-8"))
        if payload.get("schema") != DISTILL_SCHEMA:
            raise RuntimeError("quoted v5 schema mismatch for seed %d: %s" % (seed, payload.get("schema")))
        if int(payload.get("seed", -1)) != seed or int(payload.get("corrupt_seed", -1)) != int(spec["corrupt_seed"]):
            raise RuntimeError("quoted v5 seed/corrupt_seed mismatch for seed %d" % seed)
        if int(payload.get("hidden_units", -1)) != EXPECTED_HIDDEN or int(payload.get("student", {}).get("hidden_units", -1)) != EXPECTED_HIDDEN:
            raise RuntimeError("quoted v5 hidden_units mismatch for seed %d" % seed)
        if int(payload.get("training", {}).get("variants_per_train_row", 0)) != 5:
            raise RuntimeError("quoted v5 variants_per_train_row mismatch for seed %d" % seed)
        if payload.get("student", {}).get("eval_mode_before_metrics") is not True:
            raise RuntimeError("quoted v5 result was not eval-mode before metrics for seed %d" % seed)
        cp_sha = sha256_file(cp)
        if payload.get("checkpoint_sha256") != cp_sha:
            raise RuntimeError("quoted v5 checkpoint SHA mismatch for seed %d" % seed)
        if cp.stat().st_size != int(payload.get("checkpoint_bytes", -1)):
            raise RuntimeError("quoted v5 checkpoint bytes mismatch for seed %d" % seed)
        row = metric_row_from_payload(payload, rj, True)
        row["source_wave"] = "seeds237_238_v5"
        row["source_artifact"] = spec["artifact"]
        row["source_run"] = spec["run_dir"]
        row["local_checkpoint"] = rel_workspace(cp)
        seeds[str(seed)] = row
    rows = [seeds[str(s)] for s in (237, 238)]
    summary = _row_metric_summary(rows)
    teacher_summary = _teacher_row_summary(rows)
    refs = []
    stored = None
    if V5_AGGREGATE.exists():
        raw = V5_AGGREGATE.read_bytes()
        agg = json.loads(raw.decode("utf-8"))
        refs.append({"path": rel_workspace(V5_AGGREGATE), "sha256": sha256_bytes(raw), "quoted": True, "contains": "v5 237/238 stored summaries"})
        vm = agg.get("v5_metrics_2seed", {})
        stored = {"student_summary": vm.get("student_summary"), "teacher_top6_summary": vm.get("teacher_top6_same_run_summary"), "path": rel_workspace(V5_AGGREGATE), "sha256": sha256_bytes(raw)}
    consistency = {"stored_aggregate_present": stored is not None and stored.get("student_summary") is not None}
    if stored is not None and stored.get("student_summary") is not None:
        mismatches = []
        for k, v in summary.items():
            sv = stored["student_summary"].get(k)
            if sv is not None and v is not None and abs(float(v["mean"]) - float(sv["mean"])) > 1e-12:
                mismatches.append("student." + k)
        for k, v in teacher_summary.items():
            sv = (stored.get("teacher_top6_summary") or {}).get(k)
            if sv is not None and v is not None and abs(float(v["mean"]) - float(sv["mean"])) > 1e-12:
                mismatches.append("teacher." + k)
        consistency["common_fields_match_v5_stored_summary"] = len(mismatches) == 0
        consistency["mismatches"] = mismatches
        if mismatches:
            raise RuntimeError("quoted v5 summary mismatch vs stored v5 aggregate: " + ", ".join(mismatches))
    return {
        "schema": QUOTED_SCHEMA,
        "quoted": True,
        "note": "Quoted from pre-existing seeds 237/238 v5 local result.json artifacts (192-hidden, variants=5); metrics are NOT recomputed by this run and are identified by SHA-256.",
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley",
        "license": "CC BY 4.0",
        "seeds": seeds,
        "summary": summary,
        "teacher_top6_summary": teacher_summary,
        "quoted_stored_summary_from_v5_aggregate": stored,
        "aggregate_consistency_check": consistency,
        "prior_aggregate_references": refs,
        "errors": [],
    }

def local_preflight(manifest, quoted, quoted_v5):
    rows = [json.loads(x) for x in LOCAL_JSON.read_text(encoding="utf-8").splitlines() if x.strip()]
    rels = sorted({r["audio_path"] for r in rows})
    if len(rows) != 740 or len(rels) != 740:
        raise RuntimeError("unexpected row/audio counts: rows=%d unique_wavs=%d" % (len(rows), len(rels)))
    if sum(r["split"] == "train" for r in rows) != 500 or sum(r["split"] == "validation" for r in rows) != 240:
        raise RuntimeError("unexpected train/validation split counts")
    missing = []
    if not LOCAL_SCRIPT.exists(): missing.append(str(LOCAL_SCRIPT))
    if not LOCAL_JSON.exists(): missing.append(str(LOCAL_JSON))
    for rel in rels:
        pure = pathlib.PurePosixPath(rel)
        if not pure.parts or pure.parts[0] != "hvb_samples":
            raise RuntimeError("unexpected audio_path prefix: " + rel)
        local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
        if not local.exists(): missing.append(str(local))
    for sub, root in [("models/whisper-small", LOCAL_W), ("models/distilbert-multilingual", LOCAL_T)]:
        for rel in MODEL_REQUIRED:
            if rel.startswith(sub + "/"):
                local = root / rel[len(sub) + 1:]
                if not local.exists(): missing.append(str(local))
    for meta in manifest["members"]:
        local = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"] / "result.pt"
        if not local.exists(): missing.append(str(local))
    if missing:
        raise RuntimeError("local preflight missing: " + ", ".join(missing[:10]))
    if quoted.get("errors"):
        raise RuntimeError("quoted previous manifest has errors: " + "; ".join(quoted["errors"]))
    if sorted(quoted["seeds"].keys()) != ["233", "234", "235", "236"]:
        raise RuntimeError("quoted previous manifest must contain seeds 233-236")
    for s in (233, 234, 235, 236):
        e = quoted["seeds"][str(s)]
        rj = ROOT / e["local_result_json"]
        cp = ROOT / e.get("local_checkpoint", "")
        if not rj.exists() or sha256_file(rj) != e["local_result_json_sha256"]:
            raise RuntimeError("quoted previous local result SHA mismatch for seed %d" % s)
        if not cp.exists() or sha256_file(cp) != e["checkpoint_sha256"]:
            raise RuntimeError("quoted previous local checkpoint SHA mismatch for seed %d" % s)
    if quoted_v5.get("errors"):
        raise RuntimeError("quoted v5 manifest has errors: " + "; ".join(quoted_v5["errors"]))
    if sorted(quoted_v5["seeds"].keys()) != ["237", "238"]:
        raise RuntimeError("quoted v5 manifest must contain seeds 237/238")
    for s in (237, 238):
        e = quoted_v5["seeds"][str(s)]
        rj = ROOT / e["local_result_json"]
        cp = ROOT / e.get("local_checkpoint", "")
        if not rj.exists() or sha256_file(rj) != e["local_result_json_sha256"]:
            raise RuntimeError("quoted v5 local result SHA mismatch for seed %d" % s)
        if not cp.exists() or sha256_file(cp) != e["checkpoint_sha256"]:
            raise RuntimeError("quoted v5 local checkpoint SHA mismatch for seed %d" % s)
    log("local preflight ok: rows=%d train=500 validation=240 unique_wavs=%d models=%d teachers=%d quoted_seeds=%s quoted_v5=%s widths=%s script=%s" % (len(rows), len(rels), len(MODEL_REQUIRED), len(manifest["members"]), sorted(quoted["seeds"].keys()), sorted(quoted_v5["seeds"].keys()), EXPECTED_WIDTHS, LOCAL_SCRIPT.name))
    return rows, rels

def task_obj(tid, m):
    return {
        "id": tid,
        "purpose": "SLUE-HVB calibrated ASR top6 ensemble distillation wide-head capacity hypothesis wave: seeds 239/240, simultaneous hidden256+hidden384 single heads per GPU run",
        "priority": 38,
        "state": "queued",
        "required": {"resource_id": m["resource"], "cpu_threads": 8, "ram_gib": 24, "gpu_vram_gib": 8, "gpu_indices": [0], "subscription_concurrency": 0},
        "allocation": None, "queued_at_us": 1, "deadline_us": None, "lease_expires_at_us": None,
        "context": {"resume_ref": "experiment://slue-hvb-asr-robust-small/" + tid, "owner_label": GROUP, "notes": "CC-BY-4.0 SLUE-HVB; frozen Whisper-small/DistilBERT; top6 teacher average-probability distillation; simultaneous wide single heads hidden256+hidden384; variants=3; fixed hyperparameters; query/none; overlap abstain; effect-free; head-only latency"},
        "checkpoint": None,
    }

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

def connect(v):
    c = paramiko.SSHClient()
    c.load_system_host_keys()
    c.set_missing_host_key_policy(paramiko.RejectPolicy())
    c.connect(v["host"], port=int(v["port"]), username=v["user"], look_for_keys=False, allow_agent=False, timeout=30, banner_timeout=30, auth_timeout=30, key_filename=os.path.expandvars(os.path.expanduser(v["identity_file"])))
    return c

def verify_local_artifacts(local_dir, m, manifest, quoted_manifest, quoted_v5):
    rj = local_dir / "result.json"
    payload = json.loads(rj.read_text(encoding="utf-8"))
    manifest_sha = [x["checkpoint_sha256"] for x in manifest["members"]]
    observed_sha = [x.get("checkpoint_sha256") for x in payload.get("teacher_definition", {}).get("members", [])]
    manifest_names = [x["name"] for x in manifest["members"]]
    observed_names = [x.get("name") for x in payload.get("teacher_definition", {}).get("members", [])]
    manifest_seeds = [x["seed"] for x in manifest["members"]]
    observed_seeds = [x.get("seed") for x in payload.get("teacher_definition", {}).get("members", [])]
    contract = payload.get("contract", {})
    training = payload.get("training", {})
    features = payload.get("features", {})
    ths = payload.get("transcript_sha256", {})
    top6 = payload.get("teacher_top6_metrics", {})
    qp = payload.get("quoted_previous_4seed_192", {})
    q5 = payload.get("quoted_v5_237_238", {})
    qp_seeds = qp.get("seeds", {}) if isinstance(qp, dict) else {}
    q5_seeds = q5.get("seeds", {}) if isinstance(q5, dict) else {}
    quoted_sha_local = sha256_file(QUOTED_PATH)
    quoted_v5_sha_local = sha256_file(QUOTED_V5_PATH)
    variants = payload.get("variants", {}) if isinstance(payload.get("variants"), dict) else {}
    checks = {
        "schema_matches": payload.get("schema") == WIDE_SCHEMA,
        "seed_matches": payload.get("seed") == m["seed"],
        "corrupt_seed_matches": payload.get("corrupt_seed") == m["corrupt_seed"],
        "source_license": "SLUE-HVB" in str(payload.get("source")) and payload.get("license") == "CC BY 4.0",
        "encoders_frozen": payload.get("encoders_frozen") is True and features.get("encoders_frozen") is True,
        "classes": payload.get("classes") == ["none", "query"],
        "rows_counts": payload.get("rows_total") == 740 and payload.get("train_rows") == 500 and payload.get("dev_rows") == 240 and isinstance(payload.get("rows"), dict) and payload["rows"].get("total") == 740 and payload["rows"].get("train") == 500 and payload["rows"].get("validation") == 240,
        "overlap_counts": payload.get("non_overlap_rows") == 194 and payload.get("overlap_rows") == 46,
        "feature_dim_1536": payload.get("feature_dim") == 1536 and features.get("feature_dim") == 1536 and "WhisperFeatureExtractor" in str(features.get("audio")) and "DistilBERT" in str(features.get("text")),
        "hidden_widths": payload.get("hidden_widths") == [256, 384] and payload.get("hidden_units") == [256, 384] and sorted(variants.keys()) == ["hidden256", "hidden384"],
        "variants_per_row_3": payload.get("variants_per_row") == 3 and training.get("variants_per_row") == 3 and training.get("variants_per_train_row") == 3,
        "shared_feature_teacher_flags": training.get("shared_features_and_teacher_soft_labels") is True and "shared by hidden256 and hidden384" in str(training.get("teacher_soft_labels")),
        "teacher_names_match_manifest": observed_names == manifest_names,
        "teacher_seeds_match_manifest": observed_seeds == manifest_seeds,
        "teacher_sha_match_manifest": observed_sha == manifest_sha,
        "teacher_count_6": payload.get("teacher_definition", {}).get("teacher_count") == 6,
        "teacher_aggregation_average_probabilities": payload.get("teacher_definition", {}).get("aggregation") == "average_probabilities",
        "teacher_eval_mode": payload.get("teacher_definition", {}).get("all_eval_mode") is True and training.get("teacher_eval_mode") is True,
        "teacher_weights_only": payload.get("teacher_definition", {}).get("all_loaded_with_weights_only") is True and training.get("teacher_load_weights_only") is True,
        "student_eval_mode_before_metrics": training.get("student_eval_mode_before_metrics") is True and all(variants.get("hidden%d" % w, {}).get("eval_mode_before_metrics") is True and variants.get("hidden%d" % w, {}).get("metrics", {}).get("eval_mode") is True for w in EXPECTED_WIDTHS),
        "fixed_hyperparameters": training.get("optimizer") == "AdamW" and training.get("lr") == 0.002 and training.get("weight_decay") == 0.02 and training.get("epochs") == EXPECTED_EPOCHS and training.get("epochs_completed") == EXPECTED_EPOCHS and training.get("batch_size") == EXPECTED_BATCH and training.get("dropout") == 0.10 and training.get("query_weight") == 1.25 and training.get("label_smoothing") == 0.02 and training.get("validation_used_for_selection") is False and training.get("early_stopping") is False and training.get("hidden_widths") == [256, 384],
        "loss_weights": training.get("loss", {}).get("kd_weight") == 1.0 and training.get("loss", {}).get("consistency_weight") == 0.25 and training.get("loss", {}).get("corrupt_gt_ce_weight") == 0.65 and abs(float(training.get("loss", {}).get("loss_scale_normalizer", -1)) - EXPECTED_LOSS_SCALE) < 1e-9,
        "optimizer_steps_560_each": training.get("optimizer_steps_per_width") == {"hidden256": EXPECTED_STEPS_PER_WIDTH, "hidden384": EXPECTED_STEPS_PER_WIDTH},
        "data_sha_matches": payload.get("data_sha256") == sha256_file(LOCAL_JSON),
        "audio_integrity": payload.get("audio_integrity", {}).get("files_read") == 740 and payload.get("audio_integrity", {}).get("declared_sha_verified") == 740 and payload.get("audio_integrity", {}).get("declared_sha_mismatch") == 0,
        "contract_flags": contract.get("query_or_none_only") is True and contract.get("partial_status") == "defer" and contract.get("stale_status") == "abstain" and contract.get("cancelled_status") == "abstain" and contract.get("low_confidence_status") == "abstain" and contract.get("overlap_status") == "abstain" and contract.get("stop_mapping") == "none" and contract.get("redirect_mapping") == "none" and contract.get("execution_authorized") is False and contract.get("effect_free") is True and contract.get("effect_invoked") is False and contract.get("consistency_augmentation") is True,
        "transcript_hashes": len(ths.get("clean", [])) == 240 and len(ths.get("corrupt", [])) == 240 and len(ths.get("train_clean", [])) == 500 and len(ths.get("train_corrupt", [])) == 500 and all(isinstance(v, list) and len(v) == 3 for v in ths.get("train_corrupt", [])) and all(ths.get(k) for k in ["dev_clean_joined_sha256", "dev_corrupt_joined_sha256", "train_clean_joined_sha256", "train_corrupt_joined_sha256"]),
        "teacher_top6_same_run_same_eval_seed": top6.get("same_eval_corrupt_seed") == m["corrupt_seed"] and top6.get("aggregation") == "average_probabilities" and top6.get("head_count") == 6 and top6.get("eval_mode") is True and top6.get("member_names") == manifest_names and top6.get("same_features_as_student") is True and top6.get("clean", {}).get("non_overlap_accuracy") is not None and top6.get("corrupt", {}).get("non_overlap_accuracy") is not None and top6.get("clean", {}).get("selective", {}).get("0.70") is not None and top6.get("corrupt", {}).get("selective", {}).get("0.85") is not None,
        "teacher_top6_latency_protocol": top6.get("latency", {}).get("samples") == 200 and top6.get("latency", {}).get("warmup") == 20 and top6.get("latency", {}).get("batch_size") == 1 and top6.get("latency", {}).get("head_only") is True and top6.get("latency", {}).get("includes_aggregation") is True,
        "teacher_best_single_present": payload.get("teacher_best_single_metrics", {}).get("name") is not None and payload.get("teacher_best_single_metrics", {}).get("selection_used_for_student_hyperparameters") is False and payload.get("teacher_best_single_metrics", {}).get("clean_accuracy") is not None and payload.get("teacher_best_single_metrics", {}).get("corrupt_accuracy") is not None and len(payload.get("teacher_single_head_metrics", [])) == 6 and all(e.get("eval_mode") is True for e in payload.get("teacher_single_head_metrics", [])),
        "quoted_previous_4seed_present": isinstance(qp, dict) and qp.get("provided") is True and qp.get("quoted") is True and qp.get("reference_file_sha256") == quoted_sha_local and sorted(qp_seeds.keys()) == ["233", "234", "235", "236"] and all(qp_seeds[k].get("quoted") is True and qp_seeds[k].get("checkpoint_sha256") == quoted_manifest["seeds"][k]["checkpoint_sha256"] and qp_seeds[k].get("local_result_json_sha256") == quoted_manifest["seeds"][k]["local_result_json_sha256"] for k in ["233", "234", "235", "236"]),
        "quoted_v5_present": isinstance(q5, dict) and q5.get("provided") is True and q5.get("quoted") is True and q5.get("reference_file_sha256") == quoted_v5_sha_local and sorted(q5_seeds.keys()) == ["237", "238"] and all(q5_seeds[k].get("quoted") is True and q5_seeds[k].get("variants_per_row") == 5 for k in ["237", "238"]),
        "comparison_present": all(k in payload.get("comparison", {}) for k in ["teacher_top6", "variants"]) and all(("hidden%d" % w) in payload.get("comparison", {}).get("variants", {}) for w in EXPECTED_WIDTHS),
        "limitations_timing_device": isinstance(payload.get("limitations"), list) and len(payload.get("limitations", [])) >= 12 and all(k in payload.get("timing", {}) for k in ["feature_extraction_seconds", "teacher_soft_label_seconds", "training_seconds", "evaluation_seconds", "latency_measurement_seconds", "wall_seconds_total"]) and payload.get("device", {}).get("device") == "cuda:0" and payload.get("device", {}).get("cuda_available") is True and bool(payload.get("device", {}).get("cuda_device_name")),
    }
    variant_summaries = {}
    for w in EXPECTED_WIDTHS:
        key = "hidden%d" % w
        cp = local_dir / ("result_hidden%d.pt" % w)
        v = variants.get(key, {})
        vm = v.get("metrics", {}) if isinstance(v, dict) else {}
        vc = vm.get("clean", {}) if isinstance(vm, dict) else {}
        vco = vm.get("corrupt", {}) if isinstance(vm, dict) else {}
        lat = vm.get("latency", {}) if isinstance(vm, dict) else {}
        exists = cp.exists()
        cp_sha = sha256_file(cp) if exists else None
        cp_bytes = cp.stat().st_size if exists else None
        checks.update({
            key + "_checkpoint_exists": exists,
            key + "_seed": v.get("seed") == m["seed"],
            key + "_hidden_units": v.get("hidden_units") == w,
            key + "_architecture": v.get("architecture") == ("LayerNorm(1536) -> Linear(1536,%d) -> GELU -> Dropout(0.10) -> Linear(%d,2)" % (w, w)) and v.get("dropout") == 0.10,
            key + "_checkpoint_sha_matches_result": exists and cp_sha == v.get("checkpoint_sha256") and isinstance(cp_sha, str) and len(cp_sha) == 64,
            key + "_checkpoint_bytes_match": exists and cp_bytes == v.get("checkpoint_bytes") and isinstance(v.get("checkpoint_bytes"), int),
            key + "_parameter_count": v.get("parameter_count") == PARAM_COUNTS[w] and v.get("state_dict_parameter_count") == PARAM_COUNTS[w],
            key + "_eval_mode": v.get("eval_mode_before_metrics") is True and v.get("eval_mode") is True and vm.get("eval_mode") is True,
            key + "_training_completed": isinstance(v.get("training"), dict) and v["training"].get("epochs") == 35 and v["training"].get("epochs_completed") == 35 and v["training"].get("optimizer_steps") == EXPECTED_STEPS_PER_WIDTH and v["training"].get("eval_mode_after_training") is True,
            key + "_metrics_clean_corrupt": vc.get("accuracy") is not None and vc.get("macro_f1") is not None and vc.get("non_overlap_accuracy") is not None and vco.get("accuracy") is not None and vco.get("macro_f1") is not None and vco.get("non_overlap_accuracy") is not None and vc.get("non_overlap_rows") == 194 and vco.get("overlap_rows") == 46 and vc.get("overlap_forced_abstain_rate") == 1.0,
            key + "_selective_thresholds": vm.get("thresholds") == [0.70, 0.85] and sorted(vm.get("selective", {}).keys()) == ["0.70", "0.85"] and all(vm["selective"][t].get("clean", {}).get("accuracy") is not None and vm["selective"][t].get("clean", {}).get("coverage") is not None and vm["selective"][t].get("corrupt", {}).get("accuracy") is not None and vm["selective"][t].get("corrupt", {}).get("coverage") is not None for t in ["0.70", "0.85"]),
            key + "_threshold_grid": isinstance(vm.get("threshold_grid", {}).get("clean"), list) and isinstance(vm.get("threshold_grid", {}).get("corrupt"), list) and len(vm["threshold_grid"]["clean"]) == 8 and len(vm["threshold_grid"]["corrupt"]) == 8 and vm["threshold_grid"]["clean"][0].get("threshold") == 0.55 and vm["threshold_grid"]["clean"][-1].get("threshold") == 0.90 and vm["threshold_grid"]["corrupt"][-1].get("threshold") == 0.90,
            key + "_latency_protocol": lat.get("samples") == 200 and lat.get("warmup") == 20 and lat.get("batch_size") == 1 and lat.get("device") == "cuda:0" and lat.get("head_only") is True and lat.get("includes_aggregation") is False and lat.get("p95_ms") is not None and vm.get("p95_ms_head_only") == lat.get("p95_ms") and v.get("p95_ms_head_only") == lat.get("p95_ms"),
        })
        variant_summaries[key] = {
            "hidden_units": w, "parameter_count": v.get("parameter_count"),
            "checkpoint_bytes": v.get("checkpoint_bytes"), "checkpoint_sha256": v.get("checkpoint_sha256"),
            "clean_accuracy": v.get("clean_accuracy"), "clean_macro_f1": v.get("clean_macro_f1"),
            "corrupt_accuracy": v.get("corrupt_accuracy"), "corrupt_macro_f1": v.get("corrupt_macro_f1"),
            "p50_ms_head_only": v.get("p50_ms_head_only"), "p95_ms_head_only": v.get("p95_ms_head_only"), "p99_ms_head_only": v.get("p99_ms_head_only"),
            "eval_mode_before_metrics": v.get("eval_mode_before_metrics"),
        }
    return {
        "result_verified": all(checks.values()),
        "verification_checks": checks,
        "failed_checks": [k for k, v in checks.items() if not v],
        "result_schema": payload.get("schema"), "result_seed": payload.get("seed"), "result_corrupt_seed": payload.get("corrupt_seed"),
        "variants_summary": variant_summaries,
        "result_json_sha256": sha256_file(rj),
        "student_eval_mode_before_metrics": payload.get("training", {}).get("student_eval_mode_before_metrics"),
        "teacher_eval_mode": payload.get("teacher_definition", {}).get("all_eval_mode"),
        "quoted_previous_4seed_reference_sha256": qp.get("reference_file_sha256") if isinstance(qp, dict) else None,
        "quoted_v5_reference_sha256": q5.get("reference_file_sha256") if isinstance(q5, dict) else None,
        "artifact": rel_posix(rj),
    }

def run(item, manifest, rels, quoted_manifest, quoted_v5):
    tid, m = item
    v = CFG[m["resource"]]
    remote = BASE + "/" + tid
    c = connect(v)
    cleanup = {"ok": False}
    try:
        c.exec_command("rm -rf " + remote + " && mkdir -p " + remote + "/scripts " + remote + "/data/hvb_samples " + remote + "/models/whisper-small " + remote + "/models/distilbert-multilingual " + remote + "/checkpoints " + remote + "/out")[1].read()
        s = c.open_sftp()
        put_file(s, LOCAL_SCRIPT, remote + "/scripts/" + LOCAL_SCRIPT.name)
        put_file(s, LOCAL_JSON, remote + "/data/hvb_dialogue_samples.jsonl")
        put_file(s, ARTIFACT_ROOT / "teacher_manifest.json", remote + "/data/teacher_manifest.json")
        put_file(s, QUOTED_PATH, remote + "/data/quoted_previous_4seed.json")
        put_file(s, QUOTED_V5_PATH, remote + "/data/quoted_v5_237_238.json")
        log("[" + tid + "] uploaded script/json/manifests")
        for rel in rels:
            pure = pathlib.PurePosixPath(rel)
            local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
            put_file(s, local, remote + "/data/hvb_samples/" + pathlib.PurePosixPath(*pure.parts[1:]).as_posix())
        log("[" + tid + "] uploaded " + str(len(rels)) + " wavs")
        for local_root, remote_sub in [(LOCAL_W, "models/whisper-small"), (LOCAL_T, "models/distilbert-multilingual")]:
            files = sorted(p for p in local_root.rglob("*") if p.is_file())
            for p in files:
                put_file(s, p, remote + "/" + remote_sub + "/" + p.relative_to(local_root).as_posix())
            log("[" + tid + "] uploaded " + str(len(files)) + " files for " + remote_sub)
        for meta in manifest["members"]:
            local_dir = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"]
            put_file(s, local_dir / "result.pt", remote + "/" + meta["checkpoint_path"])
            put_file(s, local_dir / "result.json", remote + "/" + meta["result_json_path"])
        log("[" + tid + "] uploaded " + str(len(manifest["members"])) + " teacher checkpoints + result.json")
        required = ["scripts/" + LOCAL_SCRIPT.name, "data/hvb_dialogue_samples.jsonl", "data/teacher_manifest.json", "data/quoted_previous_4seed.json", "data/quoted_v5_237_238.json"] + MODEL_REQUIRED
        for meta in manifest["members"]:
            required.append(meta["checkpoint_path"])
        missing_remote = []
        for rel in required:
            try:
                s.stat(remote + "/" + rel)
            except IOError:
                missing_remote.append(rel)
        if missing_remote:
            raise RuntimeError("preflight missing remote files: " + ",".join(missing_remote[:10]))
        _, wout, _ = c.exec_command("find " + remote + "/data/hvb_samples -type f -name '*.wav' | wc -l")
        wav_count = int(wout.read().decode("utf-8", "replace").strip() or "0")
        if wav_count != len(rels):
            raise RuntimeError("preflight wav count mismatch: remote=%d expected=%d" % (wav_count, len(rels)))
        sha_rel = ["scripts/" + LOCAL_SCRIPT.name, "data/hvb_dialogue_samples.jsonl", "data/teacher_manifest.json", "data/quoted_previous_4seed.json", "data/quoted_v5_237_238.json"] + [meta["checkpoint_path"] for meta in manifest["members"]]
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
        expected_remote = {
            "scripts/" + LOCAL_SCRIPT.name: sha256_file(LOCAL_SCRIPT),
            "data/hvb_dialogue_samples.jsonl": sha256_file(LOCAL_JSON),
            "data/teacher_manifest.json": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"),
            "data/quoted_previous_4seed.json": sha256_file(QUOTED_PATH),
            "data/quoted_v5_237_238.json": sha256_file(QUOTED_V5_PATH),
        }
        for meta in manifest["members"]:
            expected_remote[meta["checkpoint_path"]] = meta["checkpoint_sha256"]
        sha_mismatch = [rel for rel, exp in expected_remote.items() if remote_sha.get(rel) != exp]
        if sha_mismatch:
            raise RuntimeError("remote sha256 preflight mismatch: " + ",".join(sha_mismatch[:10]))
        s.close()
        log("[" + tid + "] remote preflight ok: " + str(len(required)) + " required files, " + str(wav_count) + " wavs, sha256 verified script+jsonl+manifests+" + str(len(manifest["members"])) + " teachers")
        cmd = ("cd " + remote + " && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/" + LOCAL_SCRIPT.name +
               " --audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --teachers-manifest data/teacher_manifest.json --quoted-previous data/quoted_previous_4seed.json --quoted-v5 data/quoted_v5_237_238.json --device cuda:0" +
               " --seed " + str(m["seed"]) + " --corrupt-seed " + str(m["corrupt_seed"]) +
               " --epochs 35 --batch 32 --decode-batch 8 --text-batch 128 --variants 3 --hidden-widths 256,384 --dropout 0.10 --lr 0.002 --weight-decay 0.02 --query-weight 1.25 --label-smoothing 0.02 --corrupt-loss-weight 0.65 --kd-weight 1.0 --consistency-weight 0.25 --out out/result.json")
        log("[" + tid + "] starting wide train+eval (variants=3, hidden=256,384) on " + m["resource"] + " seed=" + str(m["seed"]) + " corrupt_seed=" + str(m["corrupt_seed"]))
        _, o, e = c.exec_command(cmd)
        stdout = o.read().decode("utf-8", "replace")
        stderr = e.read().decode("utf-8", "replace")
        code = o.channel.recv_exit_status()
        local_dir = ARTIFACT_ROOT / tid
        local_dir.mkdir(parents=True, exist_ok=True)
        (local_dir / "stdout.log").write_text(stdout, encoding="utf-8")
        (local_dir / "stderr.log").write_text(stderr, encoding="utf-8")
        s = c.open_sftp()
        missing_result = False
        missing_pts = {}
        try:
            s.get(remote + "/out/result.json", str(local_dir / "result.json"))
        except IOError:
            missing_result = True
        for w in EXPECTED_WIDTHS:
            try:
                s.get(remote + "/out/result_hidden%d.pt" % w, str(local_dir / ("result_hidden%d.pt" % w)))
            except IOError:
                missing_pts[w] = True
        missing_pt = len(missing_pts) > 0
        remote_pt_check = None
        remote_pt_checks = {}
        remote_pt_sha = {}
        if not missing_result and not missing_pt:
            s.putfo(io.BytesIO(VERIFY_PT_CODE.encode("utf-8")), remote + "/verify_pt.py")
        s.close()
        if not missing_result and not missing_pt:
            _, vo, ve = c.exec_command("cd " + remote + " && python3 verify_pt.py")
            vout = vo.read().decode("utf-8", "replace")
            verr = ve.read().decode("utf-8", "replace")
            vrc = vo.channel.recv_exit_status()
            remote_pt_check = {"returncode": vrc, "stdout": vout.strip()[-4000:], "stderr": verr.strip()[-2000:]}
            if vrc == 0:
                try:
                    remote_pt_checks = json.loads(vout.strip().splitlines()[-1])
                except Exception as exc:
                    remote_pt_checks = {}
                    remote_pt_check["parse_error"] = repr(exc)
            _, sho, she = c.exec_command("cd " + remote + " && sha256sum out/result_hidden256.pt out/result_hidden384.pt")
            shath = sho.read().decode("utf-8", "replace")
            shaerr = she.read().decode("utf-8", "replace")
            sharc = sho.channel.recv_exit_status()
            remote_pt_sha = {"returncode": sharc, "stdout": shath.strip()[-2000:], "stderr": shaerr.strip()[-1000:]}
            for line in shath.splitlines():
                parts = line.strip().split(None, 1)
                if len(parts) == 2:
                    remote_pt_sha[pathlib.PurePosixPath(parts[1].lstrip("*")).name] = parts[0]
        diag = c.exec_command("find " + remote + "/out -maxdepth 1 -type f -ls 2>/dev/null; ls -la " + remote + "/out 2>/dev/null")[1].read().decode("utf-8", "replace")
        result = {
            "task_id": tid, "resource": m["resource"], "seed": m["seed"], "corrupt_seed": m["corrupt_seed"],
            "returncode": code, "stdout_tail": stdout[-5000:], "stderr_tail": stderr[-3000:],
            "remote_diag": diag, "missing_result": missing_result, "missing_pt": missing_pt, "missing_pt_files": [w for w, miss in missing_pts.items() if miss],
            "remote_pt_load_weights_only_ok": None, "remote_pt_check": remote_pt_check,
            "remote_pt_checks": remote_pt_checks, "remote_checkpoint_sha256_check": remote_pt_sha,
            "artifact": rel_posix(local_dir / "result.json"),
        }
        if not missing_result and not missing_pt:
            result.update(verify_local_artifacts(local_dir, m, manifest, quoted_manifest, quoted_v5))
            checks = result["verification_checks"]
            pub_sha = None
            try:
                payload = json.loads((local_dir / "result.json").read_text(encoding="utf-8"))
                pub_sha = payload.get("variants", {})
            except Exception:
                pub_sha = None
            for w in EXPECTED_WIDTHS:
                rc = remote_pt_checks.get(str(w), {}) if isinstance(remote_pt_checks, dict) else {}
                checks["remote_pt_hidden%d_weights_only_ok" % w] = bool(rc.get("load_weights_only") is True and rc.get("schema") == WIDE_SCHEMA and rc.get("seed") == m["seed"] and rc.get("hidden_units") == w and rc.get("classes") == ["none", "query"] and rc.get("state_dict_keys") == sorted(["0.weight", "0.bias", "1.weight", "1.bias", "4.weight", "4.bias"]) and rc.get("parameter_count") == PARAM_COUNTS[w])
                local_sha = sha256_file(local_dir / ("result_hidden%d.pt" % w))
                result_pub_sha = pub_sha.get("hidden%d" % w, {}).get("checkpoint_sha256") if isinstance(pub_sha, dict) else None
                remote_sha = remote_pt_sha.get("result_hidden%d.pt" % w) if isinstance(remote_pt_sha, dict) else None
                checks["remote_checkpoint_sha_hidden%d_matches" % w] = remote_sha is not None and remote_sha == local_sha == result_pub_sha
            result["verification_checks"] = checks
            result["failed_checks"] = [k for k, val in checks.items() if not val]
            result["result_verified"] = all(checks.values())
            result["remote_pt_load_weights_only_ok"] = all(result["verification_checks"]["remote_pt_hidden%d_weights_only_ok" % w] for w in EXPECTED_WIDTHS)
        result["result_json_sha256"] = sha256_file(local_dir / "result.json") if not missing_result else None
        cleanup_cmd = "rm -rf " + remote + "; rmdir " + BASE + " 2>/dev/null || true; test ! -e " + remote
        _, co, ce = c.exec_command(cleanup_cmd)
        co.read()
        ce.read()
        cleanup_rc = co.channel.recv_exit_status()
        cleanup["ok"] = cleanup_rc == 0
        result["remote_cleaned"] = cleanup["ok"]
        result["remote_cleanup_rc"] = cleanup_rc
        log("[" + tid + "] finished returncode=" + str(code) + " missing_result=" + str(missing_result) + " missing_pt=" + str(missing_pt) + " result_verified=" + str(result.get("result_verified")) + " failed_checks=" + str(result.get("failed_checks")) + " remote_cleaned=" + str(result["remote_cleaned"]) + " variants=" + str({k: {"sha256": x.get("checkpoint_sha256"), "bytes": x.get("checkpoint_bytes"), "clean_accuracy": x.get("clean_accuracy"), "corrupt_accuracy": x.get("corrupt_accuracy"), "p95": x.get("p95_ms_head_only")} for k, x in (result.get("variants_summary") or {}).items()}))
        return result
    finally:
        if not cleanup["ok"]:
            try:
                c.exec_command("rm -rf " + remote + "; rmdir " + BASE + " 2>/dev/null || true")[1].read()
            except Exception:
                pass
        try:
            c.close()
        except Exception:
            pass

def claim_run(tid, m, manifest, rels, quoted_manifest, quoted_v5, store):
    while True:
        try:
            token = store.claim_next(OWNER, GROUP, task_id=tid, lease_us=8 * 60 * 60 * 1_000_000)["fence_token"]
            break
        except Exception as exc:
            if "capacity is occupied" not in str(exc):
                raise
            log("[" + tid + "] capacity is occupied; sleeping 15s before retry")
            time.sleep(15)
    log("[" + tid + "] claimed lease owner=" + OWNER + " resource=" + m["resource"] + " seed=" + str(m["seed"]) + " corrupt_seed=" + str(m["corrupt_seed"]) + " widths=" + str(EXPECTED_WIDTHS))
    try:
        result = run((tid, m), manifest, rels, quoted_manifest, quoted_v5)
        ok = result["returncode"] == 0 and not result["missing_result"] and not result["missing_pt"] and result.get("result_verified") is True and result.get("remote_cleaned") is True
        store.release(tid, OWNER, token, outcome="done" if ok else "failed", detail="returncode=%d; missing_result=%s; missing_pt=%s; verified=%s; remote_cleaned=%s; seed=%d; corrupt_seed=%d; widths=256,384" % (result["returncode"], result["missing_result"], result["missing_pt"], result.get("result_verified"), result.get("remote_cleaned"), m["seed"], m["corrupt_seed"]))
        result["queue_outcome"] = "done" if ok else "failed"
        log("[" + tid + "] released lease outcome=" + result["queue_outcome"])
        return result
    except Exception as exc:
        try:
            store.release(tid, OWNER, token, outcome="failed", detail=repr(exc)[:400])
        except Exception:
            pass
        raise

def compact_metric_summary(block):
    return {
        "accuracy": block["accuracy"], "macro_f1": block["macro_f1"],
        "non_overlap_accuracy": block.get("non_overlap_accuracy"), "non_overlap_rows": block.get("non_overlap_rows"), "overlap_rows": block.get("overlap_rows"),
        "overlap_forced_abstain_rate": block.get("overlap_forced_abstain_rate"),
        "selective": block["selective"], "threshold_grid": block["threshold_grid"],
    }

def compact_teacher_entry(e):
    return {
        "name": e.get("name"), "family": e.get("family"), "seed": e.get("seed"),
        "checkpoint_sha256": e.get("checkpoint_sha256"), "checkpoint_bytes": e.get("checkpoint_bytes"), "parameter_count": e.get("parameter_count"),
        "head_count": e.get("head_count", 1), "aggregation": e.get("aggregation"),
        "clean": compact_metric_summary(e["clean"]), "corrupt": compact_metric_summary(e["corrupt"]),
        "clean_accuracy": e["clean"]["accuracy"], "clean_macro_f1": e["clean"]["macro_f1"],
        "corrupt_accuracy": e["corrupt"]["accuracy"], "corrupt_macro_f1": e["corrupt"]["macro_f1"],
        "latency": e.get("latency"),
        "p50_ms_head_only": e.get("p50_ms_head_only"), "p95_ms_head_only": e.get("p95_ms_head_only"), "p99_ms_head_only": e.get("p99_ms_head_only"),
        "total_checkpoint_bytes": e.get("total_checkpoint_bytes"),
        "selection_rule": e.get("selection_rule"),
        "clean_selective": e["clean"]["selective"], "corrupt_selective": e["corrupt"]["selective"],
        "member_names": e.get("member_names"), "member_seeds": e.get("member_seeds"),
        "eval_mode": e.get("eval_mode"), "same_features_as_student": e.get("same_features_as_student"), "same_eval_corrupt_seed": e.get("same_eval_corrupt_seed"),
    }

def enrich_run(r):
    enriched = dict(r)
    p = ROOT / r.get("artifact", "") if r.get("artifact") else pathlib.Path("")
    if not p.is_absolute():
        p = ROOT / p
    if p.exists():
        try:
            payload = json.loads(p.read_text(encoding="utf-8"))
            ths = payload.get("transcript_sha256", {})
            tp = payload.get("training", {})
            variants = payload.get("variants", {})
            enriched.update({
                "result_schema": payload.get("schema"), "result_seed": payload.get("seed"),
                "result_corrupt_seed": payload.get("corrupt_seed"), "hidden_widths": payload.get("hidden_widths"),
                "variants_per_row": payload.get("variants_per_row"),
                "result_json_sha256": sha256_file(p),
                "variants": {
                    ("hidden%d" % w): {
                        "hidden_units": v.get("hidden_units"), "architecture": v.get("architecture"), "dropout": v.get("dropout"),
                        "seed": v.get("seed"), "parameter_count": v.get("parameter_count"),
                        "checkpoint_filename": v.get("checkpoint_filename"), "checkpoint_bytes": v.get("checkpoint_bytes"), "checkpoint_sha256": v.get("checkpoint_sha256"),
                        "eval_mode_before_metrics": v.get("eval_mode_before_metrics"),
                        "clean": compact_metric_summary(v["metrics"]["clean"]), "corrupt": compact_metric_summary(v["metrics"]["corrupt"]),
                        "clean_accuracy": v["metrics"]["clean"]["accuracy"], "clean_macro_f1": v["metrics"]["clean"]["macro_f1"],
                        "corrupt_accuracy": v["metrics"]["corrupt"]["accuracy"], "corrupt_macro_f1": v["metrics"]["corrupt"]["macro_f1"],
                        "selective": v["metrics"]["selective"], "threshold_grid": v["metrics"]["threshold_grid"],
                        "latency": v["metrics"]["latency"], "p50_ms_head_only": v["metrics"]["p50_ms_head_only"], "p95_ms_head_only": v["metrics"]["p95_ms_head_only"], "p99_ms_head_only": v["metrics"]["p99_ms_head_only"],
                        "training": v.get("training"),
                    } for w in EXPECTED_WIDTHS for v in [variants.get("hidden%d" % w, {})]
                },
                "teacher_top6_metrics": compact_teacher_entry(payload.get("teacher_top6_metrics", {})),
                "teacher_best_single_metrics": compact_teacher_entry(payload.get("teacher_best_single_metrics", {})),
                "teacher_best_clean_single_metrics": compact_teacher_entry(payload.get("teacher_best_clean_single_metrics", {})),
                "teacher_best_corrupt_single_metrics": compact_teacher_entry(payload.get("teacher_best_corrupt_single_metrics", {})),
                "teacher_single_head_metrics": [compact_teacher_entry(e) for e in payload.get("teacher_single_head_metrics", [])],
                "comparison": payload.get("comparison"),
                "quoted_previous_4seed_192": payload.get("quoted_previous_4seed_192"),
                "quoted_v5_237_238": payload.get("quoted_v5_237_238"),
                "features": payload.get("features"),
                "training": {
                    "hidden_widths": tp.get("hidden_widths"), "variants_per_row": tp.get("variants_per_row"), "variants_per_train_row": tp.get("variants_per_train_row"),
                    "loss": tp.get("loss"), "optimizer": tp.get("optimizer"), "lr": tp.get("lr"), "weight_decay": tp.get("weight_decay"),
                    "epochs": tp.get("epochs"), "epochs_completed": tp.get("epochs_completed"), "batch_size": tp.get("batch_size"),
                    "dropout": tp.get("dropout"), "query_weight": tp.get("query_weight"), "label_smoothing": tp.get("label_smoothing"),
                    "optimizer_steps_per_width": tp.get("optimizer_steps_per_width"),
                    "train_corruption": tp.get("train_corruption"), "eval_corruption": tp.get("eval_corruption"),
                    "student_eval_mode_before_metrics": tp.get("student_eval_mode_before_metrics"),
                    "validation_used_for_selection": tp.get("validation_used_for_selection"), "early_stopping": tp.get("early_stopping"),
                    "shared_features_and_teacher_soft_labels": tp.get("shared_features_and_teacher_soft_labels"),
                    "width_training": tp.get("width_training"), "width_initialization": tp.get("width_initialization"),
                    "checkpoints": tp.get("checkpoints"), "trainable_parameters": tp.get("trainable_parameters"),
                },
                "contract": payload.get("contract"),
                "limitations": payload.get("limitations"),
                "timing": payload.get("timing"), "device": payload.get("device"),
                "data_sha256": payload.get("data_sha256"),
                "audio_integrity": payload.get("audio_integrity"),
                "source": payload.get("source"), "license": payload.get("license"),
                "transcript_sha256_summary": {
                    "clean_rows": len(ths.get("clean", [])), "corrupt_rows": len(ths.get("corrupt", [])),
                    "train_clean_rows": len(ths.get("train_clean", [])), "train_corrupt_rows": len(ths.get("train_corrupt", [])),
                    "train_corrupt_variants_per_row": sorted({len(v) for v in ths.get("train_corrupt", [])}),
                    "dev_clean_joined_sha256": ths.get("dev_clean_joined_sha256"), "dev_corrupt_joined_sha256": ths.get("dev_corrupt_joined_sha256"),
                    "train_clean_joined_sha256": ths.get("train_clean_joined_sha256"), "train_corrupt_joined_sha256": ths.get("train_corrupt_joined_sha256"),
                },
            })
            enriched["result_sha256"] = enriched["result_json_sha256"]
        except Exception as exc:
            enriched["result_read_error"] = repr(exc)
    return enriched

def gaps_for(row):
    s = row
    t = row["teacher_top6"]
    return {
        "seed": row["seed"], "corrupt_seed": row["corrupt_seed"],
        "teacher_minus_student_clean_accuracy": t["clean_accuracy"] - s["clean_accuracy"],
        "teacher_minus_student_clean_macro_f1": t["clean_macro_f1"] - s["clean_macro_f1"],
        "teacher_minus_student_corrupt_accuracy": t["corrupt_accuracy"] - s["corrupt_accuracy"],
        "teacher_minus_student_corrupt_macro_f1": t["corrupt_macro_f1"] - s["corrupt_macro_f1"],
        "student_minus_teacher_clean_accuracy": s["clean_accuracy"] - t["clean_accuracy"],
        "student_minus_teacher_clean_macro_f1": s["clean_macro_f1"] - t["clean_macro_f1"],
        "student_minus_teacher_corrupt_accuracy": s["corrupt_accuracy"] - t["corrupt_accuracy"],
        "student_minus_teacher_corrupt_macro_f1": s["corrupt_macro_f1"] - t["corrupt_macro_f1"],
        "student_minus_teacher_clean_selective_0.70_accuracy": s["selective"]["0.70"]["clean"]["accuracy"] - t["selective"]["0.70"]["clean"]["accuracy"],
        "student_minus_teacher_corrupt_selective_0.70_accuracy": s["selective"]["0.70"]["corrupt"]["accuracy"] - t["selective"]["0.70"]["corrupt"]["accuracy"],
        "student_minus_teacher_clean_selective_0.85_accuracy": s["selective"]["0.85"]["clean"]["accuracy"] - t["selective"]["0.85"]["clean"]["accuracy"],
        "student_minus_teacher_corrupt_selective_0.85_accuracy": s["selective"]["0.85"]["corrupt"]["accuracy"] - t["selective"]["0.85"]["corrupt"]["accuracy"],
    }

def _gap_means(gaps):
    keys = [k for k in gaps[0].keys() if k not in ("seed", "corrupt_seed")] if gaps else []
    return {k: _mean([g[k] for g in gaps if g.get(k) is not None]) for k in keys}

def wide_row_from_payload(payload, path, width, source):
    key = "hidden%d" % width
    v = payload["variants"][key]
    vm = v["metrics"]
    t = payload["teacher_top6_metrics"]
    clean, corrupt = vm["clean"], vm["corrupt"]
    return {
        "seed": int(payload["seed"]), "corrupt_seed": int(payload["corrupt_seed"]),
        "width": int(width), "hidden_units": int(v["hidden_units"]), "quoted": False, "source": source,
        "result_json": rel_posix(path), "result_json_sha256": sha256_file(path),
        "checkpoint_sha256": v["checkpoint_sha256"], "checkpoint_bytes": int(v["checkpoint_bytes"]),
        "parameter_count": int(v["parameter_count"]), "dropout": float(v["dropout"]),
        "clean_accuracy": clean["accuracy"], "clean_macro_f1": clean["macro_f1"],
        "corrupt_accuracy": corrupt["accuracy"], "corrupt_macro_f1": corrupt["macro_f1"],
        "clean_non_overlap_accuracy": clean["non_overlap_accuracy"], "corrupt_non_overlap_accuracy": corrupt["non_overlap_accuracy"],
        "selective": selective_from_blocks(clean, corrupt),
        "threshold_grid": {"clean": clean["threshold_grid"], "corrupt": corrupt["threshold_grid"]},
        "p50_ms_head_only": vm.get("p50_ms_head_only"), "p95_ms_head_only": vm.get("p95_ms_head_only"), "p99_ms_head_only": vm.get("p99_ms_head_only"),
        "eval_mode_before_metrics": v.get("eval_mode_before_metrics"),
        "teacher_top6": teacher_row_from_entry(t),
        "student_minus_teacher_top6": {
            "clean_accuracy": clean["accuracy"] - t["clean_accuracy"],
            "clean_macro_f1": clean["macro_f1"] - t["clean_macro_f1"],
            "corrupt_accuracy": corrupt["accuracy"] - t["corrupt_accuracy"],
            "corrupt_macro_f1": corrupt["macro_f1"] - t["corrupt_macro_f1"],
            "clean_selective_0.70_accuracy": clean["selective"]["0.70"]["accuracy"] - t["clean"]["selective"]["0.70"]["accuracy"],
            "corrupt_selective_0.70_accuracy": corrupt["selective"]["0.70"]["accuracy"] - t["corrupt"]["selective"]["0.70"]["accuracy"],
            "clean_selective_0.85_accuracy": clean["selective"]["0.85"]["accuracy"] - t["clean"]["selective"]["0.85"]["accuracy"],
            "corrupt_selective_0.85_accuracy": corrupt["selective"]["0.85"]["accuracy"] - t["corrupt"]["selective"]["0.85"]["accuracy"],
        },
    }

def build_comparison(quoted_manifest, quoted_v5):
    errors = []
    new_rows_by_width = {w: [] for w in EXPECTED_WIDTHS}
    for tid, m in TASKS.items():
        path = ARTIFACT_ROOT / tid / "result.json"
        if not path.exists():
            errors.append("missing result.json: " + str(path))
            continue
        payload = json.loads(path.read_text(encoding="utf-8"))
        if int(payload.get("seed", -1)) != m["seed"] or int(payload.get("corrupt_seed", -1)) != m["corrupt_seed"]:
            errors.append("seed/corrupt_seed mismatch: " + str(path))
            continue
        for w in EXPECTED_WIDTHS:
            if "hidden%d" % w not in payload.get("variants", {}):
                errors.append("missing variant hidden%d: %s" % (w, path))
                continue
            new_rows_by_width[w].append(wide_row_from_payload(payload, path, w, "new_wave_seeds239_240"))
    for w in EXPECTED_WIDTHS:
        new_rows_by_width[w].sort(key=lambda r: r["seed"])
    quoted_rows = [quoted_manifest["seeds"][str(s)] for s in (233, 234, 235, 236)]
    quoted_v5_rows = [quoted_v5["seeds"][str(s)] for s in (237, 238)]
    quoted_student_summary = _row_metric_summary(quoted_rows)
    quoted_teacher_summary = _teacher_row_summary(quoted_rows)
    quoted_gaps = [gaps_for(r) for r in quoted_rows]
    quoted_gap_mean = _gap_means(quoted_gaps)
    quoted_v5_summary = _row_metric_summary(quoted_v5_rows)
    quoted_v5_teacher_summary = _teacher_row_summary(quoted_v5_rows)
    per_width = {}
    per_width_hypothesis = {}
    teacher_consistency = {}
    for w in EXPECTED_WIDTHS:
        key = "hidden%d" % w
        rows = new_rows_by_width[w]
        if len(rows) != 2:
            errors.append("expected 2 rows for %s, got %d" % (key, len(rows)))
        summary = _row_metric_summary(rows)
        teacher_summary = _teacher_row_summary(rows)
        gaps = [gaps_for(r) for r in rows]
        gap_mean = _gap_means(gaps) if gaps else {}
        student_delta = {}
        for k, nv in summary.items():
            qv = quoted_student_summary.get(k)
            if nv and qv:
                student_delta[k] = {"width_2seed_mean": nv["mean"], "quoted_4seed_mean": qv["mean"], "delta_width_minus_quoted": nv["mean"] - qv["mean"], "width_min": nv["min"], "width_max": nv["max"], "quoted_min": qv["min"], "quoted_max": qv["max"]}
        v5_delta = {}
        for k, nv in summary.items():
            qv = quoted_v5_summary.get(k)
            if nv and qv:
                v5_delta[k] = {"width_2seed_mean": nv["mean"], "quoted_v5_2seed_mean": qv["mean"], "delta_width_minus_quoted_v5": nv["mean"] - qv["mean"]}
        teacher_delta = {}
        for k, nv in teacher_summary.items():
            qv = quoted_teacher_summary.get(k)
            if nv and qv:
                teacher_delta[k] = {"width_run_teacher_mean": nv["mean"], "quoted_4seed_teacher_mean": qv["mean"], "delta": nv["mean"] - qv["mean"]}
        by_corrupt = {}
        for cs in (701, 702):
            ng = [g for g in gaps if g["corrupt_seed"] == cs]
            qg = [g for g in quoted_gaps if g["corrupt_seed"] == cs]
            ngm, qgm = _gap_means(ng), _gap_means(qg)
            by_corrupt[str(cs)] = {
                "width_seeds": [g["seed"] for g in ng], "quoted_192_seeds": [g["seed"] for g in qg],
                "width_mean_teacher_minus_student_corrupt_accuracy": ngm.get("teacher_minus_student_corrupt_accuracy"),
                "quoted_mean_teacher_minus_student_corrupt_accuracy": qgm.get("teacher_minus_student_corrupt_accuracy"),
                "corrupt_gap_delta_width_minus_quoted": (ngm.get("teacher_minus_student_corrupt_accuracy") - qgm.get("teacher_minus_student_corrupt_accuracy")) if ngm and qgm else None,
                "width_mean_teacher_minus_student_clean_accuracy": ngm.get("teacher_minus_student_clean_accuracy"),
                "quoted_mean_teacher_minus_student_clean_accuracy": qgm.get("teacher_minus_student_clean_accuracy"),
                "clean_gap_delta_width_minus_quoted": (ngm.get("teacher_minus_student_clean_accuracy") - qgm.get("teacher_minus_student_clean_accuracy")) if ngm and qgm else None,
            }
        per_seed = []
        for r in rows:
            g = gaps_for(r)
            per_seed.append({
                "seed": r["seed"], "corrupt_seed": r["corrupt_seed"], "width": w,
                "student_clean_accuracy": r["clean_accuracy"], "teacher_top6_clean_accuracy": r["teacher_top6"]["clean_accuracy"],
                "student_corrupt_accuracy": r["corrupt_accuracy"], "teacher_top6_corrupt_accuracy": r["teacher_top6"]["corrupt_accuracy"],
                "student_minus_teacher_clean_accuracy": g["student_minus_teacher_clean_accuracy"],
                "student_minus_teacher_corrupt_accuracy": g["student_minus_teacher_corrupt_accuracy"],
                "student_minus_teacher_clean_macro_f1": g["student_minus_teacher_clean_macro_f1"],
                "student_minus_teacher_corrupt_macro_f1": g["student_minus_teacher_corrupt_macro_f1"],
                "student_minus_teacher_clean_selective_0.70_accuracy": g["student_minus_teacher_clean_selective_0.70_accuracy"],
                "student_minus_teacher_corrupt_selective_0.70_accuracy": g["student_minus_teacher_corrupt_selective_0.70_accuracy"],
            })
        mean_delta = {
            "clean_accuracy_mean_delta": gap_mean.get("student_minus_teacher_clean_accuracy"),
            "clean_macro_f1_mean_delta": gap_mean.get("student_minus_teacher_clean_macro_f1"),
            "corrupt_accuracy_mean_delta": gap_mean.get("student_minus_teacher_corrupt_accuracy"),
            "corrupt_macro_f1_mean_delta": gap_mean.get("student_minus_teacher_corrupt_macro_f1"),
        }
        all_clean_close = bool(per_seed) and all(abs(x["student_minus_teacher_clean_accuracy"]) <= 0.01 for x in per_seed)
        all_corrupt_close = bool(per_seed) and all(abs(x["student_minus_teacher_corrupt_accuracy"]) <= 0.01 for x in per_seed)
        mean_corrupt_gap = abs(mean_delta["corrupt_accuracy_mean_delta"]) if mean_delta["corrupt_accuracy_mean_delta"] is not None else 99.0
        mean_clean_gap = abs(mean_delta["clean_accuracy_mean_delta"]) if mean_delta["clean_accuracy_mean_delta"] is not None else 99.0
        candidate = all_clean_close and all_corrupt_close and mean_corrupt_gap <= 0.005 and mean_clean_gap <= 0.005
        failed = []
        for x in per_seed:
            if abs(x["student_minus_teacher_clean_accuracy"]) > 0.01:
                failed.append("%s seed%d clean_accuracy gap vs same-run teacher top6 = %.6f > 0.01" % (key, x["seed"], x["student_minus_teacher_clean_accuracy"]))
            if abs(x["student_minus_teacher_corrupt_accuracy"]) > 0.01:
                failed.append("%s seed%d corrupt_accuracy gap vs same-run teacher top6 = %.6f > 0.01" % (key, x["seed"], x["student_minus_teacher_corrupt_accuracy"]))
        if mean_corrupt_gap > 0.005:
            failed.append("%s 2-seed mean corrupt_accuracy gap vs same-run teacher top6 mean = %.6f > 0.005" % (key, mean_delta["corrupt_accuracy_mean_delta"]))
        if mean_clean_gap > 0.005:
            failed.append("%s 2-seed mean clean_accuracy gap vs same-run teacher top6 mean = %.6f > 0.005" % (key, mean_delta["clean_accuracy_mean_delta"]))
        new_corrupt_gap = gap_mean.get("teacher_minus_student_corrupt_accuracy")
        q_corrupt_gap = quoted_gap_mean.get("teacher_minus_student_corrupt_accuracy")
        corrupt_gap_delta = (new_corrupt_gap - q_corrupt_gap) if new_corrupt_gap is not None and q_corrupt_gap is not None else None
        new_clean_gap = gap_mean.get("teacher_minus_student_clean_accuracy")
        q_clean_gap = quoted_gap_mean.get("teacher_minus_student_clean_accuracy")
        clean_gap_delta = (new_clean_gap - q_clean_gap) if new_clean_gap is not None and q_clean_gap is not None else None
        clean_mean_delta = student_delta.get("clean_accuracy", {}).get("delta_width_minus_quoted")
        corrupt_mean_delta = student_delta.get("corrupt_accuracy", {}).get("delta_width_minus_quoted")
        hypothesis_assessment = {
            "hypothesis": "Increasing single-head hidden capacity from 192 to %d (keeping variants=3 and all other hyperparameters fixed) shrinks the student corrupt gap vs same-run teacher top6 without hurting clean accuracy." % w,
            "width": w,
            "diagnostic_rule": "Post-hoc descriptive stability standard (not used for tuning): candidate_standard if every new seed 239/240 on its same corrupt seed is within 0.01 of same-run teacher top6 for clean and corrupt accuracy AND the 2-seed mean clean and corrupt accuracy gaps vs same-run teacher top6 mean are within 0.005; otherwise mixed_diagnostic.",
            "per_seed_vs_same_run_teacher_top6": per_seed,
            "width_2seed_mean_minus_same_run_teacher_top6_mean": mean_delta,
            "candidate_standard_checks": {"all_clean_within_0.01": all_clean_close, "all_corrupt_within_0.01": all_corrupt_close, "mean_corrupt_gap_le_0.005": mean_corrupt_gap <= 0.005, "mean_clean_gap_le_0.005": mean_clean_gap <= 0.005},
            "failed_conditions": failed,
            "classification": "candidate_standard" if candidate else "mixed_diagnostic",
            "corrupt_gap_shrunk_vs_quoted_4seed": bool(corrupt_gap_delta is not None and corrupt_gap_delta < -1e-12),
            "corrupt_gap_delta_vs_quoted_4seed": corrupt_gap_delta,
            "clean_mean_delta_vs_quoted_4seed": clean_mean_delta,
            "clean_mean_not_lower_than_quoted_4seed_mean": bool(clean_mean_delta is not None and clean_mean_delta >= 0),
            "clean_gap_shrunk_vs_quoted_4seed": bool(clean_gap_delta is not None and clean_gap_delta < -1e-12),
            "clean_gap_delta_vs_quoted_4seed": clean_gap_delta,
            "student_corrupt_mean_delta_vs_quoted_4seed": corrupt_mean_delta,
        }
        per_width_hypothesis[key] = hypothesis_assessment
        per_width[key] = {
            "seeds": [239, 240], "width": w,
            "rows": rows, "summary": summary,
            "teacher_top6_same_run": {"rows": [{"seed": r["seed"], "corrupt_seed": r["corrupt_seed"], **r["teacher_top6"]} for r in rows], "summary": teacher_summary},
            "student_minus_teacher_top6": {"per_seed": gaps, "mean": gap_mean},
            "student_width_2seed_vs_quoted_4seed_192": {"delta_definition": "width 2-seed mean minus quoted 4-seed 192 mean (positive = width higher)", "mean_delta": student_delta},
            "student_width_2seed_vs_quoted_v5_2seed": {"delta_definition": "width 2-seed mean minus quoted v5 2-seed 192 mean (positive = width higher)", "mean_delta": v5_delta},
            "teacher_top6_run_vs_quoted_teacher_top6": {"mean_delta": teacher_delta},
            "corrupt_gap_comparison": {
                "definition": "gap = teacher_top6 accuracy minus student accuracy (positive = student below teacher top6).",
                "width_2seed_mean_corrupt_gap": new_corrupt_gap, "quoted_4seed_mean_corrupt_gap": q_corrupt_gap,
                "corrupt_gap_delta_width_minus_quoted": corrupt_gap_delta,
                "corrupt_gap_shrunk": bool(corrupt_gap_delta is not None and corrupt_gap_delta < -1e-12),
                "shrink_definition": "gap is shrunk only if the width gap is lower than the quoted gap by more than 1e-12; floating-point equality is treated as not shrunk",
                "width_2seed_mean_clean_gap": new_clean_gap, "quoted_4seed_mean_clean_gap": q_clean_gap,
                "clean_gap_delta_width_minus_quoted": clean_gap_delta,
                "clean_student_mean_delta_width_minus_quoted": clean_mean_delta,
                "corrupt_student_mean_delta_width_minus_quoted": corrupt_mean_delta,
                "by_corrupt_seed": by_corrupt,
            },
            "hypothesis_assessment": hypothesis_assessment,
        }
        for nr in rows:
            peers = [qr for qr in quoted_rows if qr["corrupt_seed"] == nr["corrupt_seed"]]
            nt = nr["teacher_top6"]
            diffs = [{
                "quoted_seed": pr["seed"],
                "clean_accuracy_diff": nt["clean_accuracy"] - pr["teacher_top6"]["clean_accuracy"],
                "corrupt_accuracy_diff": nt["corrupt_accuracy"] - pr["teacher_top6"]["corrupt_accuracy"],
                "clean_macro_f1_diff": nt["clean_macro_f1"] - pr["teacher_top6"]["clean_macro_f1"],
                "corrupt_macro_f1_diff": nt["corrupt_macro_f1"] - pr["teacher_top6"]["corrupt_macro_f1"],
            } for pr in peers]
            teacher_consistency["%s_seed%d" % (key, nr["seed"])] = {
                "new_seed": nr["seed"], "corrupt_seed": nr["corrupt_seed"], "width": w,
                "new_run_teacher_top6_clean_accuracy": nt["clean_accuracy"], "new_run_teacher_top6_corrupt_accuracy": nt["corrupt_accuracy"],
                "quoted_teacher_top6_peers": [{"seed": pr["seed"], "clean_accuracy": pr["teacher_top6"]["clean_accuracy"], "corrupt_accuracy": pr["teacher_top6"]["corrupt_accuracy"]} for pr in peers],
                "diffs": diffs,
                "same_corrupt_seed_teacher_metrics_equal": all(abs(d["clean_accuracy_diff"]) < 1e-12 and abs(d["corrupt_accuracy_diff"]) < 1e-12 and abs(d["clean_macro_f1_diff"]) < 1e-12 and abs(d["corrupt_macro_f1_diff"]) < 1e-12 for d in diffs),
            }
    candidate_widths = [w for w in EXPECTED_WIDTHS if per_width_hypothesis["hidden%d" % w]["classification"] == "candidate_standard"]
    width_compare = {}
    if len(new_rows_by_width[256]) == 2 and len(new_rows_by_width[384]) == 2:
        r256, r384 = new_rows_by_width[256], new_rows_by_width[384]
        for metric in ["clean_accuracy", "clean_macro_f1", "corrupt_accuracy", "corrupt_macro_f1", "clean_non_overlap_accuracy", "corrupt_non_overlap_accuracy", "p95_ms_head_only", "p50_ms_head_only", "checkpoint_bytes", "parameter_count"]:
            width_compare[metric] = _mean([r[metric] for r in r384]) - _mean([r[metric] for r in r256])
        for th in ("0.70", "0.85"):
            for split in ("clean", "corrupt"):
                for field in ("accuracy", "coverage"):
                    width_compare["%s_selective_%s_%s" % (split, th, field)] = _mean([r["selective"][th][split][field] for r in r384]) - _mean([r["selective"][th][split][field] for r in r256])
    overall_class = "candidate_standard" if candidate_widths else "mixed_diagnostic"
    conclusion_parts = []
    for w in EXPECTED_WIDTHS:
        ha = per_width_hypothesis["hidden%d" % w]
        conclusion_parts.append("hidden%d classification=%s, corrupt_gap_shrunk_vs_quoted_4seed=%s, mean_delta_vs_teacher=%s" % (w, ha["classification"], ha["corrupt_gap_shrunk_vs_quoted_4seed"], json.dumps(ha["width_2seed_mean_minus_same_run_teacher_top6_mean"])))
    hypothesis_overall = {
        "hypothesis": "Widening the single-head hidden layer from 192 to 256 or 384 (variants=3 and all other hyperparameters fixed) shrinks the corrupt gap vs same-run teacher top6 without hurting clean accuracy; both widths trained per GPU run from shared features and teacher soft labels.",
        "diagnostic_rule": "Post-hoc descriptive stability standard (not used for tuning): a width is candidate_standard if every seed 239/240 clean and corrupt accuracy on its same corrupt seed is within 0.01 of same-run teacher top6 AND that width 2-seed mean clean and corrupt accuracy gaps vs same-run teacher top6 mean are within 0.005; otherwise mixed_diagnostic.",
        "per_width": per_width_hypothesis,
        "candidate_widths": ["hidden%d" % w for w in candidate_widths],
        "classification": overall_class,
        "conclusion": "; ".join(conclusion_parts),
        "descriptive_only": True,
    }
    return {
        "delta_definition": "width minus quoted where named delta_width_minus_quoted; teacher_minus_student_* = teacher_top6 minus student (positive means student is below teacher); student_minus_teacher_* = student minus teacher_top6.",
        "quoted_previous_4seed_192": {
            "quoted": True, "path": rel_posix(QUOTED_PATH), "sha256": sha256_file(QUOTED_PATH),
            "note": "Metrics for seeds 233-236 are quoted from pre-existing local result.json artifacts and are NOT recomputed by this run; SHAs identify each quoted result.json and checkpoint.",
            "summary": quoted_student_summary, "teacher_top6_summary": quoted_teacher_summary,
            "rows": quoted_rows, "prior_aggregate_references": quoted_manifest.get("prior_aggregate_references"),
            "quoted_stored_summary_from_seeds235_aggregate": quoted_manifest.get("quoted_stored_summary_from_seeds235_aggregate"),
            "aggregate_consistency_check": quoted_manifest.get("aggregate_consistency_check"),
        },
        "quoted_v5_237_238": {
            "quoted": True, "path": rel_posix(QUOTED_V5_PATH), "sha256": sha256_file(QUOTED_V5_PATH),
            "note": "Metrics for seeds 237/238 are quoted from pre-existing local v5 result.json artifacts (192-hidden, variants=5) and are NOT recomputed by this run.",
            "summary": quoted_v5_summary, "teacher_top6_summary": quoted_v5_teacher_summary,
            "rows": quoted_v5_rows, "prior_aggregate_references": quoted_v5.get("prior_aggregate_references"),
            "aggregate_consistency_check": quoted_v5.get("aggregate_consistency_check"),
        },
        "per_width": per_width,
        "teacher_top6_run_vs_quoted_teacher_top6_consistency": teacher_consistency,
        "width_hidden384_minus_hidden256_mean_delta": width_compare,
        "quoted_4seed_student_vs_teacher_top6": {"per_seed": quoted_gaps, "mean": quoted_gap_mean},
        "hypothesis_assessment": hypothesis_overall,
        "errors": errors,
    }

def main():
    started = time.perf_counter()
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    manifest = build_teacher_manifest()
    quoted_manifest = build_quoted_previous_4seed()
    quoted_v5 = build_quoted_v5_237_238()
    rows, rels = local_preflight(manifest, quoted_manifest, quoted_v5)
    (ARTIFACT_ROOT / "teacher_manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    QUOTED_PATH.write_text(json.dumps(quoted_manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    QUOTED_V5_PATH.write_text(json.dumps(quoted_v5, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log("manifest teachers=" + str(len(manifest["members"])) + " aggregation=" + manifest["aggregation"] + " quoted_seeds=" + str(sorted(quoted_manifest["seeds"].keys())) + " quoted_v5=" + str(sorted(quoted_v5["seeds"].keys())) + " widths=" + str(EXPECTED_WIDTHS) + " variants=" + str(EXPECTED_VARIANTS) + " artifact_root=" + str(ARTIFACT_ROOT))
    store = QueueStore(QUEUE)
    existing = {t["id"]: t for t in store.status()["plan"]["tasks"]}
    for tid, m in TASKS.items():
        if tid not in existing:
            store.enqueue(task_obj(tid, m), OWNER)
        elif existing[tid]["state"] in {"done", "failed", "expired", "cancelled"}:
            store.requeue(tid, OWNER, detail="reused terminal calibrated-small slot for ensemble-distill wide-head hypothesis wave seed=%d corrupt_seed=%d widths=256,384 variants=%d" % (m["seed"], m["corrupt_seed"], EXPECTED_VARIANTS))
    results = []
    with concurrent.futures.ThreadPoolExecutor(2) as ex:
        futs = {ex.submit(claim_run, tid, m, manifest, rels, quoted_manifest, quoted_v5, store): (tid, m) for tid, m in TASKS.items()}
        for fut, item in futs.items():
            try:
                results.append(fut.result())
            except Exception as exc:
                results.append({"task_id": item[0], "resource": item[1]["resource"], "seed": item[1]["seed"], "corrupt_seed": item[1]["corrupt_seed"], "returncode": -1, "missing_result": True, "missing_pt": True, "result_verified": False, "remote_cleaned": False, "error": repr(exc)})
    results.sort(key=lambda r: r["seed"])
    run_summaries = [enrich_run(r) for r in results]
    comparison = build_comparison(quoted_manifest, quoted_v5)
    checkpoints = []
    for rs in run_summaries:
        for w in EXPECTED_WIDTHS:
            local_path = ARTIFACT_ROOT / rs["task_id"] / ("result_hidden%d.pt" % w)
            if not local_path.exists():
                checkpoints.append({"seed": rs["seed"], "corrupt_seed": rs["corrupt_seed"], "width": w, "exists": False})
                continue
            payload_path = ARTIFACT_ROOT / rs["task_id"] / "result.json"
            variant_sha = None
            if payload_path.exists():
                try:
                    variant_sha = json.loads(payload_path.read_text(encoding="utf-8")).get("variants", {}).get("hidden%d" % w, {}).get("checkpoint_sha256")
                except Exception:
                    variant_sha = None
            actual_sha = sha256_file(local_path)
            checkpoints.append({"seed": rs["seed"], "corrupt_seed": rs["corrupt_seed"], "width": w, "exists": True, "local_path": rel_posix(local_path), "parameter_count": PARAM_COUNTS[w], "checkpoint_bytes": local_path.stat().st_size, "checkpoint_sha256": actual_sha, "result_json_variant_sha256": variant_sha, "sha_matches_result": actual_sha == variant_sha, "result_json": rel_posix(payload_path), "result_json_sha256": sha256_file(payload_path) if payload_path.exists() else None})
    checkpoints_ok = len(checkpoints) == 4 and all(c.get("exists") and c.get("sha_matches_result") for c in checkpoints)
    st = store.status()
    our_active = [l for l in st["leases"] if l.get("task_id") in TASKS or l.get("owner") == OWNER]
    queue_leases_clear = len(st["leases"]) == 0 and len(our_active) == 0
    runs_ok = all(r.get("returncode") == 0 and not r.get("missing_result") and not r.get("missing_pt") and r.get("result_verified") is True and r.get("remote_cleaned") is True for r in run_summaries)
    overall_success = runs_ok and queue_leases_clear and checkpoints_ok and not comparison["errors"]
    aggregate = {
        "schema": AGGREGATE_SCHEMA,
        "owner": OWNER, "group": GROUP,
        "artifact_root": rel_posix(ARTIFACT_ROOT),
        "hypothesis_wave": {"name": "wide_single_head_hidden256_hidden384_variants3", "baseline_hidden_units": 192, "baseline_variants_per_row": 3, "new_hidden_widths": [256, 384], "new_seeds": [239, 240], "corrupt_seeds": {"239": 701, "240": 702}, "predeclared": True, "per_gpu_run_trains_both_widths": True, "shared_features_and_teacher_soft_labels": True},
        "teacher_manifest": {"path": rel_posix(ARTIFACT_ROOT / "teacher_manifest.json"), "sha256": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"), "aggregation": manifest["aggregation"], "members": [{"name": m["name"], "seed": m["seed"], "family": m["family"], "checkpoint_sha256": m["checkpoint_sha256"], "bytes": m["bytes"]} for m in manifest["members"]]},
        "quoted_previous_4seed": {"path": rel_posix(QUOTED_PATH), "sha256": sha256_file(QUOTED_PATH), "quoted": True, "note": "Quoted seeds 233-236 metrics from pre-existing result.json artifacts; not recomputed by this run.", "summary": quoted_manifest["summary"], "teacher_top6_summary": quoted_manifest["teacher_top6_summary"], "quoted_stored_summary_from_seeds235_aggregate": quoted_manifest.get("quoted_stored_summary_from_seeds235_aggregate"), "aggregate_consistency_check": quoted_manifest.get("aggregate_consistency_check"), "prior_aggregate_references": quoted_manifest.get("prior_aggregate_references")},
        "quoted_v5_237_238": {"path": rel_posix(QUOTED_V5_PATH), "sha256": sha256_file(QUOTED_V5_PATH), "quoted": True, "note": "Quoted seeds 237/238 v5 metrics from pre-existing result.json artifacts; not recomputed by this run.", "summary": quoted_v5["summary"], "teacher_top6_summary": quoted_v5["teacher_top6_summary"], "aggregate_consistency_check": quoted_v5.get("aggregate_consistency_check"), "prior_aggregate_references": quoted_v5.get("prior_aggregate_references")},
        "runs": run_summaries,
        "checkpoints": checkpoints,
        "checkpoints_ok": checkpoints_ok,
        "per_width_metrics_2seed": {("hidden%d" % w): {"seeds": [239, 240], "rows": comparison["per_width"]["hidden%d" % w]["rows"], "summary": comparison["per_width"]["hidden%d" % w]["summary"], "teacher_top6_same_run": comparison["per_width"]["hidden%d" % w]["teacher_top6_same_run"], "student_minus_teacher_top6": comparison["per_width"]["hidden%d" % w]["student_minus_teacher_top6"]} for w in EXPECTED_WIDTHS},
        "comparison": comparison,
        "corrupt_gap_comparison": {("hidden%d" % w): comparison["per_width"]["hidden%d" % w]["corrupt_gap_comparison"] for w in EXPECTED_WIDTHS},
        "hypothesis_assessment": comparison["hypothesis_assessment"],
        "overall_success": overall_success,
        "queue": {"audit": st["audit"], "revision": st["plan"]["revision"], "lease_count": len(st["leases"]), "leases": st["leases"], "our_active_leases": our_active, "digest": st["digest"], "queue_leases_clear": queue_leases_clear},
        "runner_owner": OWNER, "runner_group": GROUP, "runner_wall_seconds": time.perf_counter() - started,
    }
    (ARTIFACT_ROOT / "aggregate.json").write_text(json.dumps(aggregate, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log(json.dumps({
        "schema": AGGREGATE_SCHEMA, "overall_success": overall_success, "checkpoints_ok": checkpoints_ok,
        "hidden256_2seed_summary": {k: v for k, v in comparison["per_width"]["hidden256"]["summary"].items() if k in ["clean_accuracy", "clean_macro_f1", "corrupt_accuracy", "corrupt_macro_f1", "clean_selective_0.70_accuracy", "corrupt_selective_0.70_accuracy", "clean_selective_0.70_coverage", "corrupt_selective_0.70_coverage", "p95_ms_head_only", "checkpoint_bytes", "parameter_count"]},
        "hidden384_2seed_summary": {k: v for k, v in comparison["per_width"]["hidden384"]["summary"].items() if k in ["clean_accuracy", "clean_macro_f1", "corrupt_accuracy", "corrupt_macro_f1", "clean_selective_0.70_accuracy", "corrupt_selective_0.70_accuracy", "clean_selective_0.70_coverage", "corrupt_selective_0.70_coverage", "p95_ms_head_only", "checkpoint_bytes", "parameter_count"]},
        "teacher_top6_same_run_summary": {k: v for k, v in comparison["per_width"]["hidden256"]["teacher_top6_same_run"]["summary"].items() if k in ["clean_accuracy", "corrupt_accuracy", "p95_ms_head_only", "total_checkpoint_bytes"]},
        "quoted_4seed_192_summary": {k: v for k, v in comparison["quoted_previous_4seed_192"]["summary"].items() if k in ["clean_accuracy", "corrupt_accuracy", "p95_ms_head_only", "checkpoint_bytes"]},
        "hypothesis_assessment": {k: comparison["hypothesis_assessment"][k] for k in ["classification", "candidate_widths", "conclusion"]},
        "queue": {"revision": st["plan"]["revision"], "lease_count": len(st["leases"]), "digest": st["digest"], "queue_leases_clear": queue_leases_clear},
    }, ensure_ascii=False, indent=2))
    return 0 if overall_success else 1

if __name__ == "__main__":
    raise SystemExit(main())
