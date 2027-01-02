"""SLUE-HVB top6 ensemble-distillation training-time feature-augmentation wave (seeds 241/242).

Adds two predeclared 192-hidden single-head variants per GPU run: feat_noise_005 and
feat_dropout_010. Both are trained sequentially in one remote run from shared features
and shared top6 teacher soft labels, saving one checkpoint per variant; augmentation is
training-only and disabled at inference. Runs on GPUHub a/b seeds 241/242 with corrupt
eval seeds 701/702. Only new files/artifacts are produced by this runner.
"""
from __future__ import annotations
import argparse, concurrent.futures, hashlib, io, json, os, pathlib, statistics, sys, time
import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = ROOT.parent / "resource-queue"
sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore

CFG = json.loads((pathlib.Path.home() / ".hyperreactor/resource-queue/providers.local.json").read_text())
OWNER = "codex-hvb-asr-feature-aug-20270102"
GROUP = "model-training"
BASE = "/tmp/hr-hvb-asr-feature-aug-20270102"
ARTIFACT_ROOT = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-FEATURE-AUG-SEEDS241-WAVE-20270102"
QUOTED_PATH = ARTIFACT_ROOT / "quoted_previous_4seed.json"
SOURCE_MANIFEST = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WIDE-SEEDS239-WAVE-20270102/teacher_manifest.json"
TEACHER_MANIFEST_PATH = ARTIFACT_ROOT / "teacher_manifest.json"
LOCAL_AUDIO = pathlib.Path(os.environ.get("SLUE_HVB_AUDIO_ROOT", str(pathlib.Path.home() / ".codex/hvb-private-20270101")))
LOCAL_JSON = ROOT / "hvb_dialogue_samples.jsonl"
LOCAL_SCRIPT = ROOT / "hvb_asr_calibrated_ensemble_distill_feature_aug_head.py"
LOCAL_W = ROOT.parent / "hf-cache/whisper-small"
LOCAL_T = ROOT.parent / "hf-cache/distilbert-multilingual"
DISTILL_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill/1"
FEATURE_AUG_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-feature-aug/1"
AGGREGATE_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-feature-aug-aggregate/1"
QUOTED_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-quoted-previous/1"
EXPECTED_TEACHER_MANIFEST_SHA256 = "2d18e18112d956f353f5b8d9048bcd912ccd27c4dbfa5b1de52ebc06d7f20a5b"
EXPECTED_TEACHER_BYTES = 1197129
EXPECTED_HIDDEN = 192
PARAM_COUNT = 298562
EXPECTED_VARIANTS_PER_TRAIN_ROW = 3
EXPECTED_EPOCHS = 35
EXPECTED_BATCH = 32
EXPECTED_STEPS_PER_VARIANT = 560
EXPECTED_AUG_CALLS_PER_VARIANT = 2240
EXPECTED_AUG_ELEMENTS_PER_VARIANT = 107520000
EXPECTED_LOSS_SCALE = 1.0 + 1.0 + EXPECTED_VARIANTS_PER_TRAIN_ROW * (0.65 + 1.0 + 0.25)
AUG_VARIANTS = ["feat_noise_005", "feat_dropout_010"]
AUG_SEED_OFFSETS = {"feat_noise_005": 501, "feat_dropout_010": 502}
EXPECTED_AUG_TRANSFORMS = {
    "feat_noise_005": {"kind": "gaussian_noise", "mean": 0.0, "std": 0.05, "dropout_p": None, "scaling": False, "scaling_formula": None},
    "feat_dropout_010": {"kind": "feature_dropout", "mean": None, "std": None, "dropout_p": 0.10, "scaling": True, "scaling_formula": "mask/(1-p) with p=0.10, mask=(torch.rand(x.shape) >= p).to(x.dtype)"},
}
EXPECTED_AUG_FIELDS = {
    "applied_to": "student input fused feature vector (1536-d) before head LayerNorm",
    "applied_views": ["clean", "corrupt_0", "corrupt_1", "corrupt_2"],
    "applied_during_training_only": True,
    "applied_at_eval": False,
    "teacher_soft_labels_unaffected": True,
    "feature_extraction_unaffected": True,
    "resampled_each_minibatch": True,
    "draws_per_minibatch": 4,
}
MAP_TASKS = {
    "hvb-asr-calibrated-small-gpuhub-a-20270101": {"resource": "gpuhub-a", "seed": 241, "corrupt_seed": 701},
    "hvb-asr-calibrated-small-gpuhub-b-20270101": {"resource": "gpuhub-b", "seed": 242, "corrupt_seed": 702},
}
MAX_TASKS = 256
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
SEEDS235_AGGREGATE = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102/aggregate.json"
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
BASELINE_SCRIPTS = {
    "baseline_wide_head": "hvb_asr_calibrated_ensemble_distill_wide_head.py",
    "baseline_wide_runner_seeds239": "run_hvb_asr_calibrated_ensemble_distill_wide_seeds239.py",
    "baseline_192_head": "hvb_asr_calibrated_ensemble_distill_head.py",
    "baseline_192_runner_seeds233": "run_hvb_asr_calibrated_ensemble_distill_seeds233.py",
    "baseline_192_seeds235_head": "hvb_asr_calibrated_ensemble_distill_seeds235_head.py",
    "baseline_192_seeds235_runner": "run_hvb_asr_calibrated_ensemble_distill_seeds235.py",
}
VERIFY_PT_CODE = "\n".join([
    "import json, pathlib, torch",
    "out = {}",
    "for name in (%s):" % ", ".join(repr(n) for n in AUG_VARIANTS),
    "    p = pathlib.Path(\"out\") / (\"result_%s.pt\" % name)",
    "    d = torch.load(str(p), map_location=\"cpu\", weights_only=True)",
    "    state = d.get(\"state_dict\", {})",
    "    out[name] = {\"schema\": d.get(\"schema\"), \"classes\": list(d.get(\"classes\")), \"seed\": int(d.get(\"seed\")), \"hidden_units\": int(d.get(\"hidden_units\")), \"augmentation_variant\": d.get(\"augmentation_variant\"), \"augmentation_applied_at_inference\": d.get(\"augmentation_applied_at_inference\"), \"state_dict_keys\": sorted(state.keys()), \"state_dict_shapes\": {k: list(v.shape) for k, v in state.items()}, \"parameter_count\": int(sum(v.numel() for v in state.values())), \"load_weights_only\": True}",
    "print(json.dumps(out))",
])


def log(msg):
    print(msg, flush=True)


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_file(path):
    return sha256_bytes(pathlib.Path(path).read_bytes())


def rel_posix(path):
    p = pathlib.Path(path).resolve()
    try:
        return p.relative_to(ROOT).as_posix()
    except ValueError:
        raise RuntimeError("path is outside the model-training artifact root: " + p.name)


def rel_label(path):
    try:
        return rel_posix(path)
    except Exception:
        return pathlib.Path(path).name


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


def prepare_teacher_manifest():
    if not SOURCE_MANIFEST.exists():
        raise RuntimeError("missing source teacher manifest: " + rel_label(SOURCE_MANIFEST))
    raw = SOURCE_MANIFEST.read_bytes()
    source_sha = sha256_bytes(raw)
    if source_sha != EXPECTED_TEACHER_MANIFEST_SHA256:
        raise RuntimeError("teacher manifest SHA mismatch: %s != expected %s" % (source_sha, EXPECTED_TEACHER_MANIFEST_SHA256))
    manifest = json.loads(raw.decode("utf-8"))
    if manifest.get("schema") != "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-teacher-manifest/1":
        raise RuntimeError("unexpected teacher manifest schema")
    if manifest.get("aggregation") != "average_probabilities" or manifest.get("teacher_count") != 6:
        raise RuntimeError("unexpected teacher manifest aggregation/teacher_count")
    members = manifest.get("members", [])
    if len(members) != 6:
        raise RuntimeError("expected 6 teacher manifest members")
    from collections import Counter
    if Counter(m.get("family") for m in members) != Counter({"retry3": 2, "consistency": 2, "weight2": 2}):
        raise RuntimeError("unexpected teacher family composition")
    for meta in members:
        d = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"]
        cp, rj = d / "result.pt", d / "result.json"
        if not cp.exists() or not rj.exists():
            raise RuntimeError("missing local teacher artifact for " + str(meta.get("name")))
        actual_bytes = cp.stat().st_size
        if actual_bytes != EXPECTED_TEACHER_BYTES or int(meta.get("bytes", -1)) != EXPECTED_TEACHER_BYTES:
            raise RuntimeError("teacher checkpoint bytes mismatch for " + str(meta.get("name")))
        actual_sha = sha256_file(cp)
        if actual_sha != meta.get("checkpoint_sha256"):
            raise RuntimeError("teacher checkpoint SHA mismatch for " + str(meta.get("name")))
        if sha256_file(rj) != meta.get("source_result_json_sha256"):
            raise RuntimeError("teacher source result.json SHA mismatch for " + str(meta.get("name")))
    TEACHER_MANIFEST_PATH.parent.mkdir(parents=True, exist_ok=True)
    if TEACHER_MANIFEST_PATH.exists():
        if TEACHER_MANIFEST_PATH.read_bytes() != raw:
            raise RuntimeError("existing copied teacher manifest differs from source")
    else:
        TEACHER_MANIFEST_PATH.write_bytes(raw)
    copied_raw = TEACHER_MANIFEST_PATH.read_bytes()
    ref = {
        "source_path": rel_posix(SOURCE_MANIFEST),
        "source_sha256": source_sha,
        "expected_sha256": EXPECTED_TEACHER_MANIFEST_SHA256,
        "sha_matches_expected": source_sha == EXPECTED_TEACHER_MANIFEST_SHA256,
        "copied_path": rel_posix(TEACHER_MANIFEST_PATH),
        "copied_sha256": sha256_bytes(copied_raw),
        "byte_identical_to_source": copied_raw == raw,
        "copied_bytes": len(copied_raw),
        "aggregation": manifest.get("aggregation"),
        "teacher_count": manifest.get("teacher_count"),
        "members": [{
            "name": m.get("name"), "seed": m.get("seed"), "family": m.get("family"),
            "checkpoint_sha256": m.get("checkpoint_sha256"), "bytes": m.get("bytes"),
            "source_artifact": m.get("source_artifact"), "source_run": m.get("source_run"),
            "source_result_json_sha256": m.get("source_result_json_sha256"),
        } for m in members],
        "note": "Teacher manifest copied byte-for-byte from the pre-existing wide-seeds239 wave artifact and verified against its expected SHA-256; the original file was not modified.",
    }
    return manifest, ref


def build_quoted_previous_4seed():
    seeds = {}
    for spec in PREV_SEEDS:
        seed = spec["seed"]
        d = ROOT / "artifacts" / spec["artifact"] / spec["run_dir"]
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError("missing quoted previous artifact files for seed %d: %s" % (seed, rel_label(d)))
        payload = json.loads(rj.read_text(encoding="utf-8"))
        if payload.get("schema") != DISTILL_SCHEMA:
            raise RuntimeError("quoted previous schema mismatch for seed %d: %s" % (seed, payload.get("schema")))
        if int(payload.get("seed", -1)) != seed or int(payload.get("corrupt_seed", -1)) != int(spec["corrupt_seed"]):
            raise RuntimeError("quoted previous seed/corrupt_seed mismatch for seed %d" % seed)
        if int(payload.get("hidden_units", -1)) != EXPECTED_HIDDEN or int(payload.get("student", {}).get("hidden_units", -1)) != EXPECTED_HIDDEN:
            raise RuntimeError("quoted previous hidden_units mismatch for seed %d" % seed)
        if int(payload.get("training", {}).get("variants_per_train_row", 0)) != EXPECTED_VARIANTS_PER_TRAIN_ROW:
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
        row["local_checkpoint"] = rel_posix(cp)
        seeds[str(seed)] = row
    rows = [seeds[str(s)] for s in (233, 234, 235, 236)]
    summary = _row_metric_summary(rows)
    teacher_summary = _teacher_row_summary(rows)
    refs = []
    stored = None
    if SEEDS235_AGGREGATE.exists():
        raw = SEEDS235_AGGREGATE.read_bytes()
        agg = json.loads(raw.decode("utf-8"))
        refs.append({"path": rel_posix(SEEDS235_AGGREGATE), "sha256": sha256_bytes(raw), "quoted": True, "contains": "stored four_seed_student_comparison and teacher_top6_same_run_comparison summaries for quoted seeds 233-236", "schema": agg.get("schema")})
        stored = {"student_summary": agg["four_seed_student_comparison"]["summary"], "teacher_top6_summary": agg["teacher_top6_same_run_comparison"]["summary"], "teacher_manifest": agg.get("teacher_manifest"), "sha256": sha256_bytes(raw), "path": rel_posix(SEEDS235_AGGREGATE)}
    if FIRST_AGGREGATE.exists():
        raw = FIRST_AGGREGATE.read_bytes()
        refs.append({"path": rel_posix(FIRST_AGGREGATE), "sha256": sha256_bytes(raw), "quoted": True, "contains": "runs and teacher manifest for quoted seeds 233/234"})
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


def local_preflight(manifest, quoted):
    rows = [json.loads(x) for x in LOCAL_JSON.read_text(encoding="utf-8").splitlines() if x.strip()]
    rels = sorted({r["audio_path"] for r in rows})
    if len(rows) != 740 or len(rels) != 740:
        raise RuntimeError("unexpected row/audio counts: rows=%d unique_wavs=%d" % (len(rows), len(rels)))
    if sum(r["split"] == "train" for r in rows) != 500 or sum(r["split"] == "validation" for r in rows) != 240:
        raise RuntimeError("unexpected train/validation split counts")
    missing = []
    if not LOCAL_SCRIPT.exists(): missing.append(rel_label(LOCAL_SCRIPT))
    if not LOCAL_JSON.exists(): missing.append(rel_label(LOCAL_JSON))
    for rel in rels:
        pure = pathlib.PurePosixPath(rel)
        if not pure.parts or pure.parts[0] != "hvb_samples":
            raise RuntimeError("unexpected audio_path prefix: " + rel)
        local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
        if not local.exists(): missing.append("private audio file missing (" + pure.name + ")")
    for sub, root in [("models/whisper-small", LOCAL_W), ("models/distilbert-multilingual", LOCAL_T)]:
        for rel in MODEL_REQUIRED:
            if rel.startswith(sub + "/"):
                local = root / rel[len(sub) + 1:]
                if not local.exists(): missing.append(rel)
    for meta in manifest["members"]:
        d = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"]
        if not (d / "result.pt").exists(): missing.append("teacher checkpoint missing (" + str(meta.get("name")) + ")")
        if not (d / "result.json").exists(): missing.append("teacher result missing (" + str(meta.get("name")) + ")")
    if missing:
        raise RuntimeError("local preflight missing: " + ", ".join(missing[:10]))
    if quoted.get("errors"):
        raise RuntimeError("quoted previous manifest has errors")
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
    log("local preflight ok: rows=%d train=500 validation=240 unique_wavs=%d models=%d teachers=%d quoted_seeds=%s hidden=%d variants=%s script=%s" % (len(rows), len(rels), len(MODEL_REQUIRED), len(manifest["members"]), sorted(quoted["seeds"].keys()), EXPECTED_HIDDEN, AUG_VARIANTS, LOCAL_SCRIPT.name))
    return rows, rels


def planned_command(tid, m):
    return ("cd <remote>/" + tid + " && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/" + LOCAL_SCRIPT.name +
            " --audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --teachers-manifest data/teacher_manifest.json --quoted-previous data/quoted_previous_4seed.json --device cuda:0" +
            " --seed " + str(m["seed"]) + " --corrupt-seed " + str(m["corrupt_seed"]) +
            " --epochs 35 --batch 32 --decode-batch 8 --text-batch 128 --variants 3 --hidden 192 --dropout 0.10 --lr 0.002 --weight-decay 0.02 --query-weight 1.25 --label-smoothing 0.02 --corrupt-loss-weight 0.65 --kd-weight 1.0 --consistency-weight 0.25 --out out/result.json")


def task_obj(tid, m):
    return {
        "id": tid,
        "purpose": "SLUE-HVB calibrated ASR top6 ensemble distillation feature-augmentation hypothesis wave: seeds 241/242, simultaneous feat_noise_005+feat_dropout_010 192-hidden single heads per GPU run",
        "priority": 38,
        "state": "queued",
        "required": {"resource_id": m["resource"], "cpu_threads": 8, "ram_gib": 24, "gpu_vram_gib": 8, "gpu_indices": [0], "subscription_concurrency": 0},
        "allocation": None, "queued_at_us": 1, "deadline_us": None, "lease_expires_at_us": None,
        "context": {"resume_ref": "experiment://slue-hvb-asr-robust-small/" + tid, "owner_label": GROUP, "notes": "CC-BY-4.0 SLUE-HVB; frozen Whisper-small/DistilBERT; top6 teacher average-probability distillation; 192-hidden single heads; training-only fused-feature noise std=0.05 and dropout p=0.10 (mask/(1-p)); variants=3; fixed hyperparameters; query/none; overlap abstain; effect-free; head-only latency"},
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


def verify_local_artifacts(local_dir, m, manifest, quoted_manifest):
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
    qp_seeds = qp.get("seeds", {}) if isinstance(qp, dict) else {}
    quoted_sha_local = sha256_file(QUOTED_PATH)
    variants = payload.get("variants", {}) if isinstance(payload.get("variants"), dict) else {}
    aug_top = payload.get("augmentation", {}) if isinstance(payload.get("augmentation"), dict) else {}
    aug_variants = aug_top.get("variants", {}) if isinstance(aug_top.get("variants"), dict) else {}
    quoted_x = qp_seeds if isinstance(qp_seeds, dict) else {}
    checks = {
        "schema_matches": payload.get("schema") == FEATURE_AUG_SCHEMA,
        "seed_matches": payload.get("seed") == m["seed"],
        "corrupt_seed_matches": payload.get("corrupt_seed") == m["corrupt_seed"],
        "source_license": "SLUE-HVB" in str(payload.get("source")) and payload.get("license") == "CC BY 4.0",
        "encoders_frozen": payload.get("encoders_frozen") is True and features.get("encoders_frozen") is True,
        "classes": payload.get("classes") == ["none", "query"],
        "rows_counts": payload.get("rows_total") == 740 and payload.get("train_rows") == 500 and payload.get("dev_rows") == 240 and isinstance(payload.get("rows"), dict) and payload["rows"].get("total") == 740 and payload["rows"].get("train") == 500 and payload["rows"].get("validation") == 240,
        "overlap_counts": payload.get("non_overlap_rows") == 194 and payload.get("overlap_rows") == 46,
        "feature_dim_1536": payload.get("feature_dim") == 1536 and features.get("feature_dim") == 1536 and "WhisperFeatureExtractor" in str(features.get("audio")) and "DistilBERT" in str(features.get("text")),
        "hidden_units_192": payload.get("hidden_units") == 192 and training.get("hidden_units") == 192 and "Linear(1536,192)" in str(features.get("head")),
        "variants_names": sorted(variants.keys()) == sorted(AUG_VARIANTS) and sorted(aug_variants.keys()) == sorted(AUG_VARIANTS),
        "variants_per_row_3": payload.get("variants_per_row") == 3 and training.get("variants_per_row") == 3 and training.get("variants_per_train_row") == 3,
        "shared_feature_teacher_flags": training.get("shared_features_and_teacher_soft_labels") is True and "feat_noise_005 and feat_dropout_010" in str(training.get("teacher_soft_labels")),
        "teacher_manifest_sha_matches": payload.get("teacher_definition", {}).get("manifest_sha256") == sha256_file(TEACHER_MANIFEST_PATH),
        "teacher_names_match_manifest": observed_names == manifest_names,
        "teacher_seeds_match_manifest": observed_seeds == manifest_seeds,
        "teacher_sha_match_manifest": observed_sha == manifest_sha,
        "teacher_count_6": payload.get("teacher_definition", {}).get("teacher_count") == 6,
        "teacher_aggregation_average_probabilities": payload.get("teacher_definition", {}).get("aggregation") == "average_probabilities",
        "teacher_eval_mode": payload.get("teacher_definition", {}).get("all_eval_mode") is True and training.get("teacher_eval_mode") is True,
        "teacher_weights_only": payload.get("teacher_definition", {}).get("all_loaded_with_weights_only") is True and training.get("teacher_load_weights_only") is True,
        "student_eval_mode_before_metrics": training.get("student_eval_mode_before_metrics") is True and all(variants.get(n, {}).get("eval_mode_before_metrics") is True and variants.get(n, {}).get("metrics", {}).get("eval_mode") is True for n in AUG_VARIANTS) and aug_top.get("disabled_at_eval") is True and aug_top.get("enabled_during_eval") is False,
        "fixed_hyperparameters": training.get("optimizer") == "AdamW" and training.get("lr") == 0.002 and training.get("weight_decay") == 0.02 and training.get("epochs") == EXPECTED_EPOCHS and training.get("epochs_completed") == EXPECTED_EPOCHS and training.get("batch_size") == EXPECTED_BATCH and training.get("dropout") == 0.10 and training.get("query_weight") == 1.25 and training.get("label_smoothing") == 0.02 and training.get("validation_used_for_selection") is False and training.get("early_stopping") is False and training.get("hidden_units") == 192,
        "loss_weights": training.get("loss", {}).get("kd_weight") == 1.0 and training.get("loss", {}).get("consistency_weight") == 0.25 and training.get("loss", {}).get("corrupt_gt_ce_weight") == 0.65 and abs(float(training.get("loss", {}).get("loss_scale_normalizer", -1)) - EXPECTED_LOSS_SCALE) < 1e-9,
        "optimizer_steps_560_each": training.get("optimizer_steps_per_variant") == {n: EXPECTED_STEPS_PER_VARIANT for n in AUG_VARIANTS},
        "augmentation_protocol": aug_top.get("enabled_during_training") is True and aug_top.get("enabled_during_eval") is False and "1536-d" in str(aug_top.get("applied_to")) and aug_top.get("teacher_soft_labels_unaffected") is True and aug_top.get("feature_extraction_unaffected") is True and aug_top.get("resampled_each_minibatch") is True and aug_top.get("variant_difference_only_augmentation") is True and aug_top.get("initial_state_dict_identical_across_variants") is True,
        "augmentation_variant_configs": all(variants.get(n, {}).get("augmentation_variant") == n and isinstance(variants.get(n, {}).get("augmentation"), dict) and all(variants[n]["augmentation"].get(k) == v for k, v in EXPECTED_AUG_FIELDS.items()) and variants[n]["augmentation"].get("kind") == EXPECTED_AUG_TRANSFORMS[n]["kind"] and variants[n]["augmentation"].get("mean") == EXPECTED_AUG_TRANSFORMS[n]["mean"] and variants[n]["augmentation"].get("std") == EXPECTED_AUG_TRANSFORMS[n]["std"] and variants[n]["augmentation"].get("dropout_p") == EXPECTED_AUG_TRANSFORMS[n]["dropout_p"] and variants[n]["augmentation"].get("scaling") == EXPECTED_AUG_TRANSFORMS[n]["scaling"] and variants[n]["augmentation"].get("scaling_formula") == EXPECTED_AUG_TRANSFORMS[n]["scaling_formula"] for n in AUG_VARIANTS),
        "augmentation_cfg_matches_top_level": all(aug_variants.get(n, {}).get("kind") == EXPECTED_AUG_TRANSFORMS[n]["kind"] and aug_variants.get(n, {}).get("std") == EXPECTED_AUG_TRANSFORMS[n]["std"] and aug_variants.get(n, {}).get("dropout_p") == EXPECTED_AUG_TRANSFORMS[n]["dropout_p"] and aug_variants.get(n, {}).get("scaling") == EXPECTED_AUG_TRANSFORMS[n]["scaling"] for n in AUG_VARIANTS),
        "augmentation_counts": all(variants.get(n, {}).get("training", {}).get("augmentation", {}).get("augmentation_calls") == EXPECTED_AUG_CALLS_PER_VARIANT and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("augmented_elements") == EXPECTED_AUG_ELEMENTS_PER_VARIANT and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("calls_count_matches_expected") is True and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("augmentation_calls_by_view") == {"clean": 560, "corrupt_0": 560, "corrupt_1": 560, "corrupt_2": 560} and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("fresh_draw_per_view_per_minibatch") is True and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("applied_during_training_only") is True and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("applied_at_eval") is False for n in AUG_VARIANTS),
        "augmentation_rng": all(variants.get(n, {}).get("training", {}).get("augmentation", {}).get("rng_seed") == m["seed"] * 1000 + AUG_SEED_OFFSETS[n] and "dedicated torch.Generator" in str(variants.get(n, {}).get("training", {}).get("augmentation", {}).get("rng_source")) and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("rng_initial_state_sha256") != variants.get(n, {}).get("training", {}).get("augmentation", {}).get("rng_final_state_sha256") and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("draws_per_training_minibatch") == 4 for n in AUG_VARIANTS),
        "augmentation_teacher_unaffected_flags": all(variants.get(n, {}).get("training", {}).get("augmentation", {}).get("teacher_soft_labels_modified") is False and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("feature_computation_modified") is False and variants.get(n, {}).get("training", {}).get("augmentation", {}).get("eval_augmentation_applied") is False for n in AUG_VARIANTS),
        "identical_initial_weights": isinstance(aug_top.get("initial_state_dict_sha256_by_variant"), dict) and aug_top["initial_state_dict_sha256_by_variant"].get(AUG_VARIANTS[0]) == aug_top["initial_state_dict_sha256_by_variant"].get(AUG_VARIANTS[1]) and len(str(aug_top["initial_state_dict_sha256_by_variant"].get(AUG_VARIANTS[0], ""))) == 64,
        "data_sha_matches": payload.get("data_sha256") == sha256_file(LOCAL_JSON),
        "audio_integrity": payload.get("audio_integrity", {}).get("files_read") == 740 and payload.get("audio_integrity", {}).get("declared_sha_verified") == 740 and payload.get("audio_integrity", {}).get("declared_sha_mismatch") == 0,
        "contract_flags": contract.get("query_or_none_only") is True and contract.get("partial_status") == "defer" and contract.get("stale_status") == "abstain" and contract.get("cancelled_status") == "abstain" and contract.get("low_confidence_status") == "abstain" and contract.get("overlap_status") == "abstain" and contract.get("stop_mapping") == "none" and contract.get("redirect_mapping") == "none" and contract.get("execution_authorized") is False and contract.get("effect_free") is True and contract.get("effect_invoked") is False and contract.get("consistency_augmentation") is True,
        "transcript_hashes": len(ths.get("clean", [])) == 240 and len(ths.get("corrupt", [])) == 240 and len(ths.get("train_clean", [])) == 500 and len(ths.get("train_corrupt", [])) == 500 and all(isinstance(v, list) and len(v) == 3 for v in ths.get("train_corrupt", [])) and all(ths.get(k) for k in ["dev_clean_joined_sha256", "dev_corrupt_joined_sha256", "train_clean_joined_sha256", "train_corrupt_joined_sha256"]),
        "teacher_top6_same_run_same_eval_seed": top6.get("same_eval_corrupt_seed") == m["corrupt_seed"] and top6.get("aggregation") == "average_probabilities" and top6.get("head_count") == 6 and top6.get("eval_mode") is True and top6.get("member_names") == manifest_names and top6.get("same_features_as_student") is True and top6.get("clean", {}).get("non_overlap_accuracy") is not None and top6.get("corrupt", {}).get("non_overlap_accuracy") is not None and top6.get("clean", {}).get("selective", {}).get("0.70") is not None and top6.get("corrupt", {}).get("selective", {}).get("0.85") is not None,
        "teacher_top6_latency_protocol": top6.get("latency", {}).get("samples") == 200 and top6.get("latency", {}).get("warmup") == 20 and top6.get("latency", {}).get("batch_size") == 1 and top6.get("latency", {}).get("head_only") is True and top6.get("latency", {}).get("includes_aggregation") is True,
        "teacher_best_single_present": payload.get("teacher_best_single_metrics", {}).get("name") is not None and payload.get("teacher_best_single_metrics", {}).get("selection_used_for_student_hyperparameters") is False and payload.get("teacher_best_single_metrics", {}).get("clean_accuracy") is not None and payload.get("teacher_best_single_metrics", {}).get("corrupt_accuracy") is not None and len(payload.get("teacher_single_head_metrics", [])) == 6 and all(e.get("eval_mode") is True for e in payload.get("teacher_single_head_metrics", [])),
        "quoted_previous_4seed_present": isinstance(qp, dict) and qp.get("provided") is True and qp.get("quoted") is True and qp.get("reference_file_sha256") == quoted_sha_local and sorted(quoted_x.keys()) == ["233", "234", "235", "236"] and all(quoted_x[k].get("quoted") is True and quoted_x[k].get("checkpoint_sha256") == quoted_manifest["seeds"][k]["checkpoint_sha256"] and quoted_x[k].get("local_result_json_sha256") == quoted_manifest["seeds"][k]["local_result_json_sha256"] for k in ["233", "234", "235", "236"]),
        "comparison_present": all(k in payload.get("comparison", {}) for k in ["teacher_top6", "variants"]) and all(n in payload.get("comparison", {}).get("variants", {}) for n in AUG_VARIANTS),
        "limitations_timing_device": isinstance(payload.get("limitations"), list) and len(payload.get("limitations", [])) >= 12 and all(k in payload.get("timing", {}) for k in ["feature_extraction_seconds", "teacher_soft_label_seconds", "training_seconds", "evaluation_seconds", "latency_measurement_seconds", "wall_seconds_total", "training_seconds_by_variant"]) and payload.get("device", {}).get("device") == "cuda:0" and payload.get("device", {}).get("cuda_available") is True and bool(payload.get("device", {}).get("cuda_device_name")),
    }
    variant_summaries = {}
    expected_arch = "LayerNorm(1536) -> Linear(1536,192) -> GELU -> Dropout(0.10) -> Linear(192,2)"
    for name in AUG_VARIANTS:
        cp = local_dir / ("result_%s.pt" % name)
        v = variants.get(name, {})
        vm = v.get("metrics", {}) if isinstance(v, dict) else {}
        vc = vm.get("clean", {}) if isinstance(vm, dict) else {}
        vco = vm.get("corrupt", {}) if isinstance(vm, dict) else {}
        lat = vm.get("latency", {}) if isinstance(vm, dict) else {}
        exists = cp.exists()
        cp_sha = sha256_file(cp) if exists else None
        cp_bytes = cp.stat().st_size if exists else None
        checks.update({
            name + "_checkpoint_exists": exists,
            name + "_seed": v.get("seed") == m["seed"],
            name + "_hidden_units": v.get("hidden_units") == 192,
            name + "_architecture": v.get("architecture") == expected_arch and v.get("dropout") == 0.10,
            name + "_augmentation_variant": v.get("augmentation_variant") == name and v.get("augmentation", {}).get("name") == name,
            name + "_checkpoint_sha_matches_result": exists and cp_sha == v.get("checkpoint_sha256") and isinstance(cp_sha, str) and len(cp_sha) == 64,
            name + "_checkpoint_bytes_match": exists and cp_bytes == v.get("checkpoint_bytes") and isinstance(v.get("checkpoint_bytes"), int),
            name + "_parameter_count": v.get("parameter_count") == PARAM_COUNT and v.get("state_dict_parameter_count") == PARAM_COUNT,
            name + "_eval_mode": v.get("eval_mode_before_metrics") is True and v.get("eval_mode") is True and vm.get("eval_mode") is True and v.get("training", {}).get("eval_mode_after_training") is True and v.get("eval_augmentation_applied") is False,
            name + "_training_completed": isinstance(v.get("training"), dict) and v["training"].get("epochs") == 35 and v["training"].get("epochs_completed") == 35 and v["training"].get("optimizer_steps") == EXPECTED_STEPS_PER_VARIANT and v["training"].get("eval_mode_after_training") is True,
            name + "_metrics_clean_corrupt": vc.get("accuracy") is not None and vc.get("macro_f1") is not None and vc.get("non_overlap_accuracy") is not None and vco.get("accuracy") is not None and vco.get("macro_f1") is not None and vco.get("non_overlap_accuracy") is not None and vc.get("non_overlap_rows") == 194 and vco.get("overlap_rows") == 46 and vc.get("overlap_forced_abstain_rate") == 1.0 and vco.get("overlap_forced_abstain_rate") == 1.0,
            name + "_selective_thresholds": vm.get("thresholds") == [0.70, 0.85] and sorted(vm.get("selective", {}).keys()) == ["0.70", "0.85"] and all(vm["selective"][t].get("clean", {}).get("accuracy") is not None and vm["selective"][t].get("clean", {}).get("coverage") is not None and vm["selective"][t].get("corrupt", {}).get("accuracy") is not None and vm["selective"][t].get("corrupt", {}).get("coverage") is not None for t in ["0.70", "0.85"]),
            name + "_threshold_grid": isinstance(vm.get("threshold_grid", {}).get("clean"), list) and isinstance(vm.get("threshold_grid", {}).get("corrupt"), list) and len(vm["threshold_grid"]["clean"]) == 8 and len(vm["threshold_grid"]["corrupt"]) == 8 and vm["threshold_grid"]["clean"][0].get("threshold") == 0.55 and vm["threshold_grid"]["clean"][-1].get("threshold") == 0.90 and vm["threshold_grid"]["corrupt"][-1].get("threshold") == 0.90,
            name + "_latency_protocol": lat.get("samples") == 200 and lat.get("warmup") == 20 and lat.get("batch_size") == 1 and lat.get("device") == "cuda:0" and lat.get("head_only") is True and lat.get("includes_aggregation") is False and lat.get("p95_ms") is not None and vm.get("p95_ms_head_only") == lat.get("p95_ms") and v.get("p95_ms_head_only") == lat.get("p95_ms"),
        })
        variant_summaries[name] = {
            "augmentation_variant": name,
            "augmentation": {k: v.get("augmentation", {}).get(k) for k in ("kind", "mean", "std", "dropout_p", "scaling", "scaling_formula", "rng_seed", "augmentation_calls", "augmented_elements", "draws_per_training_minibatch")},
            "hidden_units": v.get("hidden_units"), "parameter_count": v.get("parameter_count"),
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
        "augmentation_top_level_sha_summary": {
            "enabled_during_training": aug_top.get("enabled_during_training"),
            "enabled_during_eval": aug_top.get("enabled_during_eval"),
            "variant_difference_only_augmentation": aug_top.get("variant_difference_only_augmentation"),
            "initial_state_dict_identical_across_variants": aug_top.get("initial_state_dict_identical_across_variants"),
            "initial_state_dict_sha256_by_variant": aug_top.get("initial_state_dict_sha256_by_variant"),
            "rng_seeds_by_variant": {n: variants.get(n, {}).get("training", {}).get("augmentation", {}).get("rng_seed") for n in AUG_VARIANTS},
        },
        "artifact": rel_posix(rj),
    }


def run(item, manifest, rels, quoted_manifest):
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
        put_file(s, TEACHER_MANIFEST_PATH, remote + "/data/teacher_manifest.json")
        put_file(s, QUOTED_PATH, remote + "/data/quoted_previous_4seed.json")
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
        required = ["scripts/" + LOCAL_SCRIPT.name, "data/hvb_dialogue_samples.jsonl", "data/teacher_manifest.json", "data/quoted_previous_4seed.json"] + MODEL_REQUIRED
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
        sha_rel = ["scripts/" + LOCAL_SCRIPT.name, "data/hvb_dialogue_samples.jsonl", "data/teacher_manifest.json", "data/quoted_previous_4seed.json"] + [meta["checkpoint_path"] for meta in manifest["members"]]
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
            "data/teacher_manifest.json": sha256_file(TEACHER_MANIFEST_PATH),
            "data/quoted_previous_4seed.json": sha256_file(QUOTED_PATH),
        }
        for meta in manifest["members"]:
            expected_remote[meta["checkpoint_path"]] = meta["checkpoint_sha256"]
        sha_mismatch = [rel for rel, exp in expected_remote.items() if remote_sha.get(rel) != exp]
        if sha_mismatch:
            raise RuntimeError("remote sha256 preflight mismatch: " + ",".join(sha_mismatch[:10]))
        s.close()
        log("[" + tid + "] remote preflight ok: " + str(len(required)) + " required files, " + str(wav_count) + " wavs, sha256 verified script+jsonl+manifests+" + str(len(manifest["members"])) + " teachers")
        cmd = planned_command(tid, m).replace("<remote>", BASE)
        log("[" + tid + "] starting feature-aug train+eval (hidden=192, variants=3, aug_variants=" + ",".join(AUG_VARIANTS) + ") on " + m["resource"] + " seed=" + str(m["seed"]) + " corrupt_seed=" + str(m["corrupt_seed"]))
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
            try:
                (local_dir / "result.json").unlink()
            except FileNotFoundError:
                pass
        for name in AUG_VARIANTS:
            try:
                s.get(remote + "/out/result_%s.pt" % name, str(local_dir / ("result_%s.pt" % name)))
            except IOError:
                missing_pts[name] = True
                try:
                    (local_dir / ("result_%s.pt" % name)).unlink()
                except FileNotFoundError:
                    pass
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
            _, sho, she = c.exec_command("cd " + remote + " && sha256sum " + " ".join("out/result_%s.pt" % n for n in AUG_VARIANTS))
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
            "remote_diag": diag, "missing_result": missing_result, "missing_pt": missing_pt, "missing_pt_files": [n for n, miss in missing_pts.items() if miss],
            "remote_pt_load_weights_only_ok": None, "remote_pt_check": remote_pt_check,
            "remote_pt_checks": remote_pt_checks, "remote_checkpoint_sha256_check": remote_pt_sha,
            "artifact": rel_posix(local_dir / "result.json"),
        }
        if not missing_result and not missing_pt:
            result.update(verify_local_artifacts(local_dir, m, manifest, quoted_manifest))
            checks = result["verification_checks"]
            try:
                payload = json.loads((local_dir / "result.json").read_text(encoding="utf-8"))
                pub_sha = payload.get("variants", {})
            except Exception:
                pub_sha = None
            expected_keys = sorted(["0.weight", "0.bias", "1.weight", "1.bias", "4.weight", "4.bias"])
            for name in AUG_VARIANTS:
                rc = remote_pt_checks.get(name, {}) if isinstance(remote_pt_checks, dict) else {}
                checks["remote_pt_%s_weights_only_ok" % name] = bool(rc.get("load_weights_only") is True and rc.get("schema") == FEATURE_AUG_SCHEMA and rc.get("seed") == m["seed"] and rc.get("hidden_units") == 192 and rc.get("augmentation_variant") == name and rc.get("augmentation_applied_at_inference") is False and rc.get("classes") == ["none", "query"] and rc.get("state_dict_keys") == expected_keys and rc.get("parameter_count") == PARAM_COUNT)
                local_sha = sha256_file(local_dir / ("result_%s.pt" % name))
                result_pub_sha = pub_sha.get(name, {}).get("checkpoint_sha256") if isinstance(pub_sha, dict) else None
                remote_sha = remote_pt_sha.get("result_%s.pt" % name) if isinstance(remote_pt_sha, dict) else None
                checks["remote_checkpoint_sha_%s_matches" % name] = remote_sha is not None and remote_sha == local_sha == result_pub_sha
            result["verification_checks"] = checks
            result["failed_checks"] = [k for k, val in checks.items() if not val]
            result["result_verified"] = all(checks.values())
            result["remote_pt_load_weights_only_ok"] = all(result["verification_checks"]["remote_pt_%s_weights_only_ok" % name] for name in AUG_VARIANTS)
        result["result_json_sha256"] = sha256_file(local_dir / "result.json") if not missing_result else None
        cleanup_cmd = "rm -rf " + remote + "; rmdir " + BASE + " 2>/dev/null || true; test ! -e " + remote
        _, co, ce = c.exec_command(cleanup_cmd)
        co.read()
        ce.read()
        cleanup_rc = co.channel.recv_exit_status()
        cleanup["ok"] = cleanup_rc == 0
        result["remote_cleaned"] = cleanup["ok"]
        result["remote_cleanup_rc"] = cleanup_rc
        log("[" + tid + "] finished returncode=" + str(code) + " missing_result=" + str(missing_result) + " missing_pt=" + str(missing_pt) + " result_verified=" + str(result.get("result_verified")) + " failed_checks=" + str(result.get("failed_checks")) + " remote_cleaned=" + str(result["remote_cleaned"]) + " variants=" + str({n: {"sha256": x.get("checkpoint_sha256"), "bytes": x.get("checkpoint_bytes"), "clean_accuracy": x.get("clean_accuracy"), "corrupt_accuracy": x.get("corrupt_accuracy"), "p95": x.get("p95_ms_head_only"), "aug": x.get("augmentation")} for n, x in (result.get("variants_summary") or {}).items()}))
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


def claim_run(tid, m, manifest, rels, quoted_manifest, store):
    while True:
        try:
            token = store.claim_next(OWNER, GROUP, task_id=tid, lease_us=8 * 60 * 60 * 1_000_000)["fence_token"]
            break
        except Exception as exc:
            if "capacity is occupied" not in str(exc):
                raise
            log("[" + tid + "] capacity is occupied; sleeping 15s before retry")
            time.sleep(15)
    log("[" + tid + "] claimed lease owner=" + OWNER + " resource=" + m["resource"] + " seed=" + str(m["seed"]) + " corrupt_seed=" + str(m["corrupt_seed"]) + " hidden=192 variants=" + str(AUG_VARIANTS))
    try:
        result = run((tid, m), manifest, rels, quoted_manifest)
        ok = result["returncode"] == 0 and not result["missing_result"] and not result["missing_pt"] and result.get("result_verified") is True and result.get("remote_cleaned") is True
        detail = "returncode=%d; missing_result=%s; missing_pt=%s; verified=%s; remote_cleaned=%s; seed=%d; corrupt_seed=%d; hidden=192; variants=%s" % (result["returncode"], result["missing_result"], result["missing_pt"], result.get("result_verified"), result.get("remote_cleaned"), m["seed"], m["corrupt_seed"], ",".join(AUG_VARIANTS))
        store.release(tid, OWNER, token, outcome="done" if ok else "failed", detail=detail)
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
    try:
        p = ROOT / r["artifact"]
        if p.exists():
            payload = json.loads(p.read_text(encoding="utf-8"))
            ths = payload.get("transcript_sha256", {})
            tp = payload.get("training", {})
            variants = payload.get("variants", {})
            enriched.update({
                "result_schema": payload.get("schema"), "result_seed": payload.get("seed"),
                "result_corrupt_seed": payload.get("corrupt_seed"), "hidden_units": payload.get("hidden_units"),
                "variants_per_row": payload.get("variants_per_row"),
                "result_json_sha256": sha256_file(p),
                "augmentation": payload.get("augmentation"),
                "variants": {
                    name: {
                        "augmentation_variant": v.get("augmentation_variant"),
                        "augmentation": v.get("augmentation"),
                        "hidden_units": v.get("hidden_units"), "architecture": v.get("architecture"), "dropout": v.get("dropout"),
                        "seed": v.get("seed"), "parameter_count": v.get("parameter_count"),
                        "checkpoint_filename": v.get("checkpoint_filename"), "checkpoint_bytes": v.get("checkpoint_bytes"), "checkpoint_sha256": v.get("checkpoint_sha256"),
                        "eval_mode_before_metrics": v.get("eval_mode_before_metrics"), "eval_augmentation_applied": v.get("eval_augmentation_applied"),
                        "clean": compact_metric_summary(v["metrics"]["clean"]), "corrupt": compact_metric_summary(v["metrics"]["corrupt"]),
                        "clean_accuracy": v["metrics"]["clean"]["accuracy"], "clean_macro_f1": v["metrics"]["clean"]["macro_f1"],
                        "corrupt_accuracy": v["metrics"]["corrupt"]["accuracy"], "corrupt_macro_f1": v["metrics"]["corrupt"]["macro_f1"],
                        "selective": v["metrics"]["selective"], "threshold_grid": v["metrics"]["threshold_grid"],
                        "latency": v["metrics"]["latency"], "p50_ms_head_only": v["metrics"]["p50_ms_head_only"], "p95_ms_head_only": v["metrics"]["p95_ms_head_only"], "p99_ms_head_only": v["metrics"]["p99_ms_head_only"],
                        "training": v.get("training"),
                    } for name in AUG_VARIANTS for v in [variants.get(name, {})]
                },
                "teacher_top6_metrics": compact_teacher_entry(payload.get("teacher_top6_metrics", {})),
                "teacher_best_single_metrics": compact_teacher_entry(payload.get("teacher_best_single_metrics", {})),
                "teacher_best_clean_single_metrics": compact_teacher_entry(payload.get("teacher_best_clean_single_metrics", {})),
                "teacher_best_corrupt_single_metrics": compact_teacher_entry(payload.get("teacher_best_corrupt_single_metrics", {})),
                "teacher_single_head_metrics": [compact_teacher_entry(e) for e in payload.get("teacher_single_head_metrics", [])],
                "comparison": payload.get("comparison"),
                "quoted_previous_4seed_192": payload.get("quoted_previous_4seed_192"),
                "features": payload.get("features"),
                "training": {
                    "hidden_units": tp.get("hidden_units"), "variants_per_row": tp.get("variants_per_row"), "variants_per_train_row": tp.get("variants_per_train_row"),
                    "loss": tp.get("loss"), "optimizer": tp.get("optimizer"), "lr": tp.get("lr"), "weight_decay": tp.get("weight_decay"),
                    "epochs": tp.get("epochs"), "epochs_completed": tp.get("epochs_completed"), "batch_size": tp.get("batch_size"),
                    "dropout": tp.get("dropout"), "query_weight": tp.get("query_weight"), "label_smoothing": tp.get("label_smoothing"),
                    "optimizer_steps_per_variant": tp.get("optimizer_steps_per_variant"),
                    "train_corruption": tp.get("train_corruption"), "eval_corruption": tp.get("eval_corruption"),
                    "student_eval_mode_before_metrics": tp.get("student_eval_mode_before_metrics"),
                    "validation_used_for_selection": tp.get("validation_used_for_selection"), "early_stopping": tp.get("early_stopping"),
                    "shared_features_and_teacher_soft_labels": tp.get("shared_features_and_teacher_soft_labels"),
                    "feature_augmentation": tp.get("feature_augmentation"),
                    "variant_training": tp.get("variant_training"), "variant_initialization": tp.get("variant_initialization"),
                    "random_seeding": tp.get("random_seeding"),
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
        enriched["result_read_error"] = type(exc).__name__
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


def feature_aug_row_from_payload(payload, path, variant, source):
    v = payload["variants"][variant]
    vm = v["metrics"]
    t = payload["teacher_top6_metrics"]
    clean, corrupt = vm["clean"], vm["corrupt"]
    return {
        "seed": int(payload["seed"]), "corrupt_seed": int(payload["corrupt_seed"]),
        "variant": variant, "hidden_units": int(v["hidden_units"]), "quoted": False, "source": source,
        "augmentation": {k: v["augmentation"].get(k) for k in ("name", "kind", "mean", "std", "dropout_p", "scaling", "scaling_description", "scaling_formula", "location", "applied_to", "applied_views", "applied_during_training_only", "applied_at_eval", "resampled_each_minibatch", "draws_per_minibatch", "rng_seed", "rng_source", "augmentation_calls", "augmented_elements")},
        "result_json": rel_posix(path), "result_json_sha256": sha256_file(path),
        "checkpoint_sha256": v["checkpoint_sha256"], "checkpoint_bytes": int(v["checkpoint_bytes"]),
        "parameter_count": int(v["parameter_count"]), "dropout": float(v["dropout"]),
        "clean_accuracy": clean["accuracy"], "clean_macro_f1": clean["macro_f1"],
        "corrupt_accuracy": corrupt["accuracy"], "corrupt_macro_f1": corrupt["macro_f1"],
        "clean_non_overlap_accuracy": clean["non_overlap_accuracy"], "corrupt_non_overlap_accuracy": corrupt["non_overlap_accuracy"],
        "overlap_forced_abstain_rate": {"clean": clean["overlap_forced_abstain_rate"], "corrupt": corrupt["overlap_forced_abstain_rate"]},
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


def build_comparison(quoted_manifest):
    errors = []
    new_rows_by_variant = {name: [] for name in AUG_VARIANTS}
    for tid, m in MAP_TASKS.items():
        path = ARTIFACT_ROOT / tid / "result.json"
        if not path.exists():
            errors.append("missing result.json: " + rel_label(path))
            continue
        try:
            payload = json.loads(path.read_text(encoding="utf-8"))
        except Exception as exc:
            errors.append("unreadable result.json: " + rel_label(path) + " (" + type(exc).__name__ + ")")
            continue
        if payload.get("schema") != FEATURE_AUG_SCHEMA:
            errors.append("schema mismatch: " + rel_label(path))
            continue
        if int(payload.get("seed", -1)) != m["seed"] or int(payload.get("corrupt_seed", -1)) != m["corrupt_seed"]:
            errors.append("seed/corrupt_seed mismatch: " + rel_label(path))
            continue
        for name in AUG_VARIANTS:
            if name not in payload.get("variants", {}):
                errors.append("missing variant %s: %s" % (name, rel_label(path)))
                continue
            new_rows_by_variant[name].append(feature_aug_row_from_payload(payload, path, name, "new_wave_seeds241_242"))
    for name in AUG_VARIANTS:
        new_rows_by_variant[name].sort(key=lambda r: r["seed"])
    quoted_rows = [quoted_manifest["seeds"][str(s)] for s in (233, 234, 235, 236)]
    quoted_student_summary = _row_metric_summary(quoted_rows)
    quoted_teacher_summary = _teacher_row_summary(quoted_rows)
    quoted_gaps = [gaps_for(r) for r in quoted_rows]
    quoted_gap_mean = _gap_means(quoted_gaps)
    quoted_student_drop = _mean([r["clean_accuracy"] - r["corrupt_accuracy"] for r in quoted_rows])
    quoted_teacher_drop = _mean([r["teacher_top6"]["clean_accuracy"] - r["teacher_top6"]["corrupt_accuracy"] for r in quoted_rows])
    quoted_corrupt_gap_primary = _mean([r["teacher_top6"]["corrupt_accuracy"] - r["corrupt_accuracy"] for r in quoted_rows])
    quoted_clean_gap_primary = _mean([r["teacher_top6"]["clean_accuracy"] - r["clean_accuracy"] for r in quoted_rows])
    per_variant = {}
    per_variant_hypothesis = {}
    for name in AUG_VARIANTS:
        key = name
        rows = new_rows_by_variant[name]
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
                student_delta[k] = {"variant_2seed_mean": nv["mean"], "quoted_4seed_mean": qv["mean"], "delta_variant_minus_quoted": nv["mean"] - qv["mean"], "variant_min": nv["min"], "variant_max": nv["max"], "quoted_min": qv["min"], "quoted_max": qv["max"]}
        teacher_delta = {}
        for k, nv in teacher_summary.items():
            qv = quoted_teacher_summary.get(k)
            if nv and qv:
                teacher_delta[k] = {"variant_run_teacher_mean": nv["mean"], "quoted_4seed_teacher_mean": qv["mean"], "delta": nv["mean"] - qv["mean"]}
        by_corrupt = {}
        for cs in (701, 702):
            ng = [g for g in gaps if g["corrupt_seed"] == cs]
            qg = [g for g in quoted_gaps if g["corrupt_seed"] == cs]
            ngm, qgm = _gap_means(ng), _gap_means(qg)
            by_corrupt[str(cs)] = {
                "variant_seeds": [g["seed"] for g in ng], "quoted_192_seeds": [g["seed"] for g in qg],
                "variant_mean_teacher_minus_student_corrupt_accuracy": ngm.get("teacher_minus_student_corrupt_accuracy"),
                "quoted_mean_teacher_minus_student_corrupt_accuracy": qgm.get("teacher_minus_student_corrupt_accuracy"),
                "corrupt_gap_delta_variant_minus_quoted": (ngm.get("teacher_minus_student_corrupt_accuracy") - qgm.get("teacher_minus_student_corrupt_accuracy")) if ngm and qgm else None,
                "variant_mean_teacher_minus_student_clean_accuracy": ngm.get("teacher_minus_student_clean_accuracy"),
                "quoted_mean_teacher_minus_student_clean_accuracy": qgm.get("teacher_minus_student_clean_accuracy"),
                "clean_gap_delta_variant_minus_quoted": (ngm.get("teacher_minus_student_clean_accuracy") - qgm.get("teacher_minus_student_clean_accuracy")) if ngm and qgm else None,
            }
        per_seed = []
        for r in rows:
            g = gaps_for(r)
            per_seed.append({
                "seed": r["seed"], "corrupt_seed": r["corrupt_seed"], "variant": name,
                "student_clean_accuracy": r["clean_accuracy"], "teacher_top6_clean_accuracy": r["teacher_top6"]["clean_accuracy"],
                "student_corrupt_accuracy": r["corrupt_accuracy"], "teacher_top6_corrupt_accuracy": r["teacher_top6"]["corrupt_accuracy"],
                "student_minus_teacher_clean_accuracy": g["student_minus_teacher_clean_accuracy"],
                "student_minus_teacher_corrupt_accuracy": g["student_minus_teacher_corrupt_accuracy"],
                "student_minus_teacher_clean_macro_f1": g["student_minus_teacher_clean_macro_f1"],
                "student_minus_teacher_corrupt_macro_f1": g["student_minus_teacher_corrupt_macro_f1"],
                "student_minus_teacher_clean_selective_0.70_accuracy": g["student_minus_teacher_clean_selective_0.70_accuracy"],
                "student_minus_teacher_corrupt_selective_0.70_accuracy": g["student_minus_teacher_corrupt_selective_0.70_accuracy"],
                "student_minus_teacher_clean_selective_0.85_accuracy": g["student_minus_teacher_clean_selective_0.85_accuracy"],
                "student_minus_teacher_corrupt_selective_0.85_accuracy": g["student_minus_teacher_corrupt_selective_0.85_accuracy"],
            })
        mean_delta = {
            "clean_accuracy_mean_delta": gap_mean.get("student_minus_teacher_clean_accuracy"),
            "clean_macro_f1_mean_delta": gap_mean.get("student_minus_teacher_clean_macro_f1"),
            "corrupt_accuracy_mean_delta": gap_mean.get("student_minus_teacher_corrupt_accuracy"),
            "corrupt_macro_f1_mean_delta": gap_mean.get("student_minus_teacher_corrupt_macro_f1"),
        }
        both_seeds_present = bool(per_seed) and len(per_seed) == 2
        all_clean_close = both_seeds_present and all(abs(x["student_minus_teacher_clean_accuracy"]) <= 0.01 for x in per_seed)
        all_corrupt_close = both_seeds_present and all(abs(x["student_minus_teacher_corrupt_accuracy"]) <= 0.01 for x in per_seed)
        mean_corrupt_gap = abs(mean_delta["corrupt_accuracy_mean_delta"]) if mean_delta["corrupt_accuracy_mean_delta"] is not None else 99.0
        mean_clean_gap = abs(mean_delta["clean_accuracy_mean_delta"]) if mean_delta["clean_accuracy_mean_delta"] is not None else 99.0
        candidate = all_clean_close and all_corrupt_close and mean_corrupt_gap <= 0.005 and mean_clean_gap <= 0.005
        failed = []
        for x in per_seed:
            if abs(x["student_minus_teacher_clean_accuracy"]) > 0.01:
                failed.append("%s seed%d clean_accuracy gap vs same-run teacher top6 = %.6f, |gap| > 0.01" % (key, x["seed"], x["student_minus_teacher_clean_accuracy"]))
            if abs(x["student_minus_teacher_corrupt_accuracy"]) > 0.01:
                failed.append("%s seed%d corrupt_accuracy gap vs same-run teacher top6 = %.6f, |gap| > 0.01" % (key, x["seed"], x["student_minus_teacher_corrupt_accuracy"]))
        if mean_corrupt_gap > 0.005:
            failed.append("%s 2-seed mean corrupt_accuracy gap vs same-run teacher top6 mean = %.6f, |gap| > 0.005" % (key, mean_delta["corrupt_accuracy_mean_delta"]))
        if mean_clean_gap > 0.005:
            failed.append("%s 2-seed mean clean_accuracy gap vs same-run teacher top6 mean = %.6f, |gap| > 0.005" % (key, mean_delta["clean_accuracy_mean_delta"]))
        new_corrupt_gap = gap_mean.get("teacher_minus_student_corrupt_accuracy")
        q_corrupt_gap = quoted_gap_mean.get("teacher_minus_student_corrupt_accuracy")
        corrupt_gap_delta = (new_corrupt_gap - q_corrupt_gap) if new_corrupt_gap is not None and q_corrupt_gap is not None else None
        new_clean_gap = gap_mean.get("teacher_minus_student_clean_accuracy")
        q_clean_gap = quoted_gap_mean.get("teacher_minus_student_clean_accuracy")
        clean_gap_delta = (new_clean_gap - q_clean_gap) if new_clean_gap is not None and q_clean_gap is not None else None
        clean_mean_delta = student_delta.get("clean_accuracy", {}).get("delta_variant_minus_quoted")
        corrupt_mean_delta = student_delta.get("corrupt_accuracy", {}).get("delta_variant_minus_quoted")
        variant_student_drop = _mean([r["clean_accuracy"] - r["corrupt_accuracy"] for r in rows])
        variant_teacher_drop = _mean([r["teacher_top6"]["clean_accuracy"] - r["teacher_top6"]["corrupt_accuracy"] for r in rows])
        drop_delta = (variant_student_drop - quoted_student_drop) if variant_student_drop is not None and quoted_student_drop is not None else None
        hypothesis_assessment = {
            "hypothesis": "Training-time lightweight random augmentation of the shared 1536-d fused feature input (%s), disabled at inference, improves the robustness of the 192-hidden top6-distilled single head to synthetic transcript corruption, shrinking the corrupt gap vs same-run teacher and quoted 4-seed while preserving clean accuracy." % name,
            "variant": name,
            "hidden_units": 192,
            "augmentation": EXPECTED_AUG_TRANSFORMS[name],
            "diagnostic_rule": "Post-hoc descriptive stability standard (not used for tuning): candidate_standard if every new seed 241/242 on its same corrupt seed has |student accuracy minus same-run teacher top6 accuracy| <= 0.01 for clean accuracy AND corrupt accuracy, AND the variant 2-seed mean clean and corrupt accuracy gaps vs the same-run teacher top6 mean are within 0.005 in absolute value; otherwise mixed_diagnostic. Each variant is evaluated independently.",
            "rule_applied_independently_per_variant": True,
            "per_seed_vs_same_run_teacher_top6": per_seed,
            "variant_2seed_mean_minus_same_run_teacher_top6_mean": mean_delta,
            "candidate_standard_checks": {"all_clean_within_0.01": all_clean_close, "all_corrupt_within_0.01": all_corrupt_close, "mean_corrupt_gap_le_0.005": mean_corrupt_gap <= 0.005, "mean_clean_gap_le_0.005": mean_clean_gap <= 0.005},
            "failed_conditions": failed,
            "classification": "candidate_standard" if candidate else "mixed_diagnostic",
            "advisory_label": "advisory-candidate" if candidate else "diagnostic",
            "corrupt_gap_definition": "same-run teacher top6 corrupt accuracy minus student corrupt accuracy (positive = student below teacher); quoted reference gap 0.010417 = 0.929167 - 0.91875.",
            "variant_2seed_mean_corrupt_gap_vs_teacher": new_corrupt_gap,
            "quoted_4seed_mean_corrupt_gap_vs_teacher": q_corrupt_gap,
            "corrupt_gap_delta_vs_quoted_4seed": corrupt_gap_delta,
            "corrupt_gap_shrunk_vs_quoted_4seed": bool(corrupt_gap_delta is not None and corrupt_gap_delta < -1e-12),
            "shrink_definition": "gap is shrunk only if the variant gap is lower than the quoted gap by more than 1e-12; floating-point equality is treated as not shrunk",
            "variant_2seed_mean_clean_gap_vs_teacher": new_clean_gap,
            "quoted_4seed_mean_clean_gap_vs_teacher": q_clean_gap,
            "clean_gap_delta_vs_quoted_4seed": clean_gap_delta,
            "clean_gap_shrunk_vs_quoted_4seed": bool(clean_gap_delta is not None and clean_gap_delta < -1e-12),
            "clean_mean_delta_vs_quoted_4seed": clean_mean_delta,
            "clean_mean_not_lower_than_quoted_4seed_mean": bool(clean_mean_delta is not None and clean_mean_delta >= 0),
            "student_corrupt_mean_delta_vs_quoted_4seed": corrupt_mean_delta,
            "student_corrupt_drop_clean_minus_corrupt": {"definition": "student clean accuracy minus student corrupt accuracy (robustness drop, separate from teacher-minus-student distillation gap)", "variant_2seed_mean": variant_student_drop, "quoted_4seed_mean": quoted_student_drop, "delta_variant_minus_quoted": drop_delta, "shrunk_vs_quoted_4seed": bool(drop_delta is not None and drop_delta < -1e-12), "teacher_2seed_mean": variant_teacher_drop, "teacher_quoted_4seed_mean": quoted_teacher_drop},
            "descriptive_only": True,
            "caveats": ["single validation split (240 rows) reused for evaluation", "teacher heads and students share the same 500 training rows", "two seeds only, no significance test", "synthetic text corruptions only", "post-hoc descriptive classification, not used for tuning or seed selection"],
        }
        per_variant_hypothesis[key] = hypothesis_assessment
        per_variant[key] = {
            "seeds": [241, 242], "variant": name, "hidden_units": 192,
            "rows": rows, "summary": summary,
            "teacher_top6_same_run": {"rows": [{"seed": r["seed"], "corrupt_seed": r["corrupt_seed"], **r["teacher_top6"]} for r in rows], "summary": teacher_summary},
            "student_minus_teacher_top6": {"per_seed": gaps, "mean": gap_mean},
            "student_variant_2seed_vs_quoted_4seed_192": {"delta_definition": "variant 2-seed mean minus quoted 4-seed 192 mean (positive = variant higher)", "mean_delta": student_delta},
            "teacher_top6_run_vs_quoted_teacher_top6": {"mean_delta": teacher_delta},
            "corrupt_gap_comparison": {
                "definition": "primary distillation gap = teacher_top6 accuracy minus student accuracy (positive = student below teacher). Secondary robustness drop = student clean accuracy minus student corrupt accuracy.",
                "variant_2seed_mean_corrupt_gap": new_corrupt_gap, "quoted_4seed_mean_corrupt_gap": q_corrupt_gap,
                "corrupt_gap_delta_variant_minus_quoted": corrupt_gap_delta,
                "corrupt_gap_shrunk": bool(corrupt_gap_delta is not None and corrupt_gap_delta < -1e-12),
                "shrink_definition": "gap is shrunk only if the variant gap is lower than the quoted gap by more than 1e-12; floating-point equality is treated as not shrunk",
                "variant_2seed_mean_clean_gap": new_clean_gap, "quoted_4seed_mean_clean_gap": q_clean_gap,
                "clean_gap_delta_variant_minus_quoted": clean_gap_delta,
                "clean_student_mean_delta_variant_minus_quoted": clean_mean_delta,
                "corrupt_student_mean_delta_variant_minus_quoted": corrupt_mean_delta,
                "variant_2seed_mean_student_corrupt_drop": variant_student_drop,
                "quoted_4seed_mean_student_corrupt_drop": quoted_student_drop,
                "student_corrupt_drop_delta_variant_minus_quoted": drop_delta,
                "student_corrupt_drop_shrunk_vs_quoted_4seed": bool(drop_delta is not None and drop_delta < -1e-12),
                "by_corrupt_seed": by_corrupt,
            },
            "hypothesis_assessment": hypothesis_assessment,
        }
    teacher_consistency = {}
    seen_seed = set()
    for name in AUG_VARIANTS:
        for nr in new_rows_by_variant[name]:
            key_pair = (nr["seed"], nr["corrupt_seed"])
            if key_pair in seen_seed:
                continue
            seen_seed.add(key_pair)
            peers = [qr for qr in quoted_rows if qr["corrupt_seed"] == nr["corrupt_seed"]]
            nt = nr["teacher_top6"]
            diffs = [{
                "quoted_seed": pr["seed"],
                "clean_accuracy_diff": nt["clean_accuracy"] - pr["teacher_top6"]["clean_accuracy"],
                "corrupt_accuracy_diff": nt["corrupt_accuracy"] - pr["teacher_top6"]["corrupt_accuracy"],
                "clean_macro_f1_diff": nt["clean_macro_f1"] - pr["teacher_top6"]["clean_macro_f1"],
                "corrupt_macro_f1_diff": nt["corrupt_macro_f1"] - pr["teacher_top6"]["corrupt_macro_f1"],
            } for pr in peers]
            teacher_consistency["seed%d" % nr["seed"]] = {
                "new_seed": nr["seed"], "corrupt_seed": nr["corrupt_seed"], "hidden_units": 192,
                "new_run_teacher_top6_clean_accuracy": nt["clean_accuracy"], "new_run_teacher_top6_corrupt_accuracy": nt["corrupt_accuracy"],
                "quoted_teacher_top6_peers": [{"seed": pr["seed"], "clean_accuracy": pr["teacher_top6"]["clean_accuracy"], "corrupt_accuracy": pr["teacher_top6"]["corrupt_accuracy"]} for pr in peers],
                "diffs": diffs,
                "same_corrupt_seed_teacher_metrics_equal": all(abs(d["clean_accuracy_diff"]) < 1e-12 and abs(d["corrupt_accuracy_diff"]) < 1e-12 and abs(d["clean_macro_f1_diff"]) < 1e-12 and abs(d["corrupt_macro_f1_diff"]) < 1e-12 for d in diffs),
            }
    candidate_variants = [name for name in AUG_VARIANTS if per_variant_hypothesis[name]["classification"] == "candidate_standard"]
    overall_class = "candidate_standard" if candidate_variants else "mixed_diagnostic"
    conclusion_parts = []
    for name in AUG_VARIANTS:
        ha = per_variant_hypothesis[name]
        conclusion_parts.append("%s classification=%s, corrupt_gap_shrunk_vs_quoted_4seed=%s, clean_not_lower=%s, mean_delta_vs_teacher=%s" % (name, ha["classification"], ha["corrupt_gap_shrunk_vs_quoted_4seed"], ha["clean_mean_not_lower_than_quoted_4seed_mean"], json.dumps(ha["variant_2seed_mean_minus_same_run_teacher_top6_mean"])))
    hypothesis_overall = {
        "hypothesis": "Training-time lightweight random augmentation of the shared 1536-d fused feature input (two predeclared variants feat_noise_005 std=0.05 and feat_dropout_010 p=0.10 with mask/(1-p), disabled at inference, 192-hidden top6-distilled single heads, variants=3 fixed) improves robustness to synthetic transcript corruption, shrinking the corrupt gap vs same-run teacher top6 and quoted 4-seed 192 baseline while preserving clean accuracy.",
        "diagnostic_rule": "Post-hoc descriptive stability standard (not used for tuning): each variant independently is candidate_standard if every seed 241/242 clean and corrupt accuracy on its same corrupt seed is within 0.01 (absolute) of same-run teacher top6 AND that variant 2-seed mean clean and corrupt accuracy gaps vs same-run teacher top6 mean are within 0.005 (absolute); otherwise mixed_diagnostic. If only one variant meets the rule, only that variant is candidate and the other is diagnostic.",
        "per_variant": per_variant_hypothesis,
        "candidate_variants": [name for name in AUG_VARIANTS if name in candidate_variants],
        "diagnostic_variants": [name for name in AUG_VARIANTS if name not in candidate_variants],
        "classification": overall_class,
        "conclusion": "; ".join(conclusion_parts),
        "descriptive_only": True,
        "rule_not_tuned": True,
        "all_variants_reported": True,
    }
    return {
        "delta_definition": "variant minus quoted where named delta_variant_minus_quoted; teacher_minus_student_* = teacher_top6 minus student (positive means student is below teacher); student_minus_teacher_* = student minus teacher_top6.",
        "quoted_previous_4seed_192": {
            "quoted": True, "path": rel_posix(QUOTED_PATH), "sha256": sha256_file(QUOTED_PATH),
            "note": "Metrics for seeds 233-236 are quoted from pre-existing local result.json artifacts and are NOT recomputed by this run; SHAs identify each quoted result.json and checkpoint.",
            "summary": quoted_student_summary, "teacher_top6_summary": quoted_teacher_summary,
            "rows": quoted_rows, "prior_aggregate_references": quoted_manifest.get("prior_aggregate_references"),
            "quoted_stored_summary_from_seeds235_aggregate": quoted_manifest.get("quoted_stored_summary_from_seeds235_aggregate"),
            "aggregate_consistency_check": quoted_manifest.get("aggregate_consistency_check"),
            "reference_gap_values": {"student_corrupt_mean": quoted_student_summary["corrupt_accuracy"]["mean"], "student_clean_mean": quoted_student_summary["clean_accuracy"]["mean"], "teacher_corrupt_mean": quoted_teacher_summary["corrupt_accuracy"]["mean"], "teacher_clean_mean": quoted_teacher_summary["clean_accuracy"]["mean"], "corrupt_gap_vs_teacher_mean": quoted_corrupt_gap_primary, "clean_gap_vs_teacher_mean": quoted_clean_gap_primary, "student_corrupt_drop_clean_minus_corrupt_mean": quoted_student_drop, "teacher_corrupt_drop_mean": quoted_teacher_drop},
        },
        "per_variant": per_variant,
        "teacher_top6_run_vs_quoted_teacher_top6_consistency": teacher_consistency,
        "quoted_4seed_student_vs_teacher_top6": {"per_seed": quoted_gaps, "mean": quoted_gap_mean},
        "hypothesis_assessment": hypothesis_overall,
        "errors": errors,
    }


def post_wave_remote_cleanup_check():
    per_resource = {}
    for resource in sorted({m["resource"] for m in MAP_TASKS.values()}):
        try:
            c = connect(CFG[resource])
            try:
                cmd = "test ! -e " + BASE + " && echo ABSENT || echo PRESENT"
                _, o, e = c.exec_command(cmd)
                txt = o.read().decode("utf-8", "replace").strip()
                rc = o.channel.recv_exit_status()
                per_resource[resource] = {"base_path_absent": (rc == 0 and txt == "ABSENT"), "returncode": rc}
            finally:
                c.close()
        except Exception as exc:
            per_resource[resource] = {"base_path_absent": False, "check_failed": True, "error_type": type(exc).__name__}
    return {"base": BASE, "per_resource": per_resource, "all_absent": all(bool(v.get("base_path_absent")) for v in per_resource.values())}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    started = time.perf_counter()
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    manifest, manifest_ref = prepare_teacher_manifest()
    quoted_manifest = build_quoted_previous_4seed()
    rows, rels = local_preflight(manifest, quoted_manifest)
    QUOTED_PATH.write_text(json.dumps(quoted_manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log("manifest teachers=" + str(len(manifest_ref["members"])) + " aggregation=" + manifest_ref["aggregation"] + " source_sha256=" + manifest_ref["source_sha256"] + " copied_sha256=" + manifest_ref["copied_sha256"] + " quoted_seeds=" + str(sorted(quoted_manifest["seeds"].keys())) + " hidden=" + str(EXPECTED_HIDDEN) + " variants=" + str(EXPECTED_VARIANTS_PER_TRAIN_ROW) + " aug_variants=" + str(AUG_VARIANTS) + " artifact_root=" + rel_posix(ARTIFACT_ROOT))
    if args.dry_run:
        shared_fields = {n: {k: v for k, v in EXPECTED_AUG_TRANSFORMS[n].items() if k not in ("kind", "mean", "std", "dropout_p", "scaling", "scaling_formula")} for n in AUG_VARIANTS}
        transforms_differ_only_aug = len({json.dumps(v, sort_keys=True) for v in shared_fields.values()}) == 1 and all(EXPECTED_AUG_TRANSFORMS[n]["kind"] != EXPECTED_AUG_TRANSFORMS[m]["kind"] for n, m in [(AUG_VARIANTS[0], AUG_VARIANTS[1])])
        dry = {
            "dry_run": True, "queue_touched": False, "remote_touched": False,
            "schema_target": FEATURE_AUG_SCHEMA, "aggregate_schema": AGGREGATE_SCHEMA,
            "artifact_root": rel_posix(ARTIFACT_ROOT),
            "script": {"path": rel_posix(LOCAL_SCRIPT), "sha256": sha256_file(LOCAL_SCRIPT), "bytes": LOCAL_SCRIPT.stat().st_size},
            "manifest_reference": manifest_ref,
            "quoted_summary_2seed_teacher": {"clean_accuracy": quoted_manifest["teacher_top6_summary"]["clean_accuracy"], "corrupt_accuracy": quoted_manifest["teacher_top6_summary"]["corrupt_accuracy"]},
            "quoted_4seed_student": {"clean_accuracy": quoted_manifest["summary"]["clean_accuracy"], "corrupt_accuracy": quoted_manifest["summary"]["corrupt_accuracy"]},
            "hidden_units": EXPECTED_HIDDEN, "variants_per_train_row": EXPECTED_VARIANTS_PER_TRAIN_ROW,
            "aug_variants": AUG_VARIANTS, "expected_aug_transforms": EXPECTED_AUG_TRANSFORMS,
            "shared_aug_protocol": EXPECTED_AUG_FIELDS,
            "two_variants_differ_only_by_augmentation": bool(transforms_differ_only_aug),
            "steps_per_variant": EXPECTED_STEPS_PER_VARIANT,
            "aug_calls_per_variant": EXPECTED_AUG_CALLS_PER_VARIANT,
            "aug_elements_per_variant": EXPECTED_AUG_ELEMENTS_PER_VARIANT,
            "tasks": {tid: {"resource": m["resource"], "seed": m["seed"], "corrupt_seed": m["corrupt_seed"]} for tid, m in MAP_TASKS.items()},
            "planned_commands": {tid: planned_command(tid, m) for tid, m in MAP_TASKS.items()},
            "preflight": {"rows": len(rows), "unique_wavs": len(rels), "train": 500, "validation": 240, "teachers": len(manifest["members"])},
        }
        print(json.dumps(dry, ensure_ascii=False, indent=2, sort_keys=True), flush=True)
        return 0
    store = QueueStore(QUEUE)
    st0 = store.status()
    if st0["leases"]:
        raise RuntimeError("queue has active leases before wave: " + str(len(st0["leases"])))
    resources = {r["id"]: r for r in st0["plan"]["resources"]}
    for res in sorted({m["resource"] for m in MAP_TASKS.values()}):
        if resources.get(res, {}).get("state") != "ready":
            raise RuntimeError("required GPUHub resource is not ready: " + res)
    existing = {t["id"]: t for t in st0["plan"]["tasks"]}
    task_count0 = len(st0["plan"]["tasks"])
    slot_reuse = {}
    for tid, m in MAP_TASKS.items():
        task = existing.get(tid)
        if task is None:
            if task_count0 >= MAX_TASKS:
                raise RuntimeError("queue is at MAX_TASKS and expected reusable slot is missing: " + tid)
            store.enqueue(task_obj(tid, m), OWNER)
            slot_reuse[tid] = {"mode": "enqueued_new", "previous_state": None, "reason": "slot missing and queue below MAX_TASKS"}
            log("[" + tid + "] enqueued new task slot")
        else:
            if task["required"]["resource_id"] != m["resource"] or task.get("context", {}).get("owner_label") != GROUP:
                raise RuntimeError("existing slot mismatch for " + tid)
            if task["state"] in {"queued", "running"}:
                raise RuntimeError("existing slot is active and cannot be reused: " + tid + " state=" + task["state"])
            prev_state = task["state"]
            store.requeue(tid, OWNER, detail="reused terminal calibrated-small slot for feature-aug hypothesis wave seed=%d corrupt_seed=%d hidden=192 variants=%s" % (m["seed"], m["corrupt_seed"], ",".join(AUG_VARIANTS)))
            slot_reuse[tid] = {"mode": "reused_terminal_slot", "previous_state": prev_state, "reason": "queue at MAX_TASKS (%d/%d); existing terminal calibrated-small slots retained for reuse per prior waves" % (task_count0, MAX_TASKS)}
            log("[" + tid + "] requeued terminal slot (previous_state=" + prev_state + ") due MAX_TASKS=%d/%d" % (task_count0, MAX_TASKS))
    queue_pre = {"revision": st0["plan"]["revision"], "digest": st0["digest"], "task_count": task_count0, "max_tasks": MAX_TASKS, "leases_before": [], "resources": {res: resources[res]["state"] for res in sorted({m["resource"] for m in MAP_TASKS.values()})}, "slot_reuse": slot_reuse}
    results = []
    with concurrent.futures.ThreadPoolExecutor(2) as ex:
        futs = {ex.submit(claim_run, tid, m, manifest, rels, quoted_manifest, store): (tid, m) for tid, m in MAP_TASKS.items()}
        for fut, item in futs.items():
            try:
                results.append(fut.result())
            except Exception as exc:
                results.append({"task_id": item[0], "resource": item[1]["resource"], "seed": item[1]["seed"], "corrupt_seed": item[1]["corrupt_seed"], "returncode": -1, "missing_result": True, "missing_pt": True, "result_verified": False, "remote_cleaned": False, "error_type": type(exc).__name__})
    results.sort(key=lambda r: r["seed"])
    run_summaries = [enrich_run(r) for r in results]
    comparison = build_comparison(quoted_manifest)
    checkpoints = []
    for rs in run_summaries:
        payload_path = ARTIFACT_ROOT / rs["task_id"] / "result.json"
        payload = None
        if payload_path.exists():
            try:
                payload = json.loads(payload_path.read_text(encoding="utf-8"))
            except Exception:
                payload = None
        remote_sha_map = rs.get("remote_checkpoint_sha256_check", {}) if isinstance(rs.get("remote_checkpoint_sha256_check"), dict) else {}
        for name in AUG_VARIANTS:
            local_path = ARTIFACT_ROOT / rs["task_id"] / ("result_%s.pt" % name)
            if not local_path.exists():
                checkpoints.append({"seed": rs["seed"], "corrupt_seed": rs["corrupt_seed"], "variant": name, "task_id": rs["task_id"], "exists": False})
                continue
            variant_sha = payload.get("variants", {}).get(name, {}).get("checkpoint_sha256") if isinstance(payload, dict) else None
            actual_sha = sha256_file(local_path)
            remote_sha = remote_sha_map.get("result_%s.pt" % name)
            checkpoints.append({
                "seed": rs["seed"], "corrupt_seed": rs["corrupt_seed"], "variant": name, "task_id": rs["task_id"], "exists": True,
                "local_path": rel_posix(local_path), "parameter_count": PARAM_COUNT,
                "checkpoint_bytes": local_path.stat().st_size, "checkpoint_sha256": actual_sha,
                "remote_checkpoint_sha256": remote_sha, "remote_equals_local_sha": bool(remote_sha is not None and remote_sha == actual_sha),
                "result_json_variant_sha256": variant_sha, "sha_matches_result": actual_sha == variant_sha,
                "result_json": rel_posix(payload_path), "result_json_sha256": sha256_file(payload_path) if payload_path.exists() else None,
            })
    checkpoints_ok = len(checkpoints) == 4 and all(c.get("exists") and c.get("sha_matches_result") and c.get("remote_equals_local_sha") for c in checkpoints)
    remote_cleanup = post_wave_remote_cleanup_check()
    st = store.status()
    our_active = [l for l in st["leases"] if l.get("task_id") in MAP_TASKS or l.get("owner") == OWNER]
    queue_leases_clear = len(st["leases"]) == 0 and len(our_active) == 0
    plan_tasks = {t["id"]: t for t in st["plan"]["tasks"]}
    task_states = {tid: plan_tasks.get(tid, {}).get("state") for tid in MAP_TASKS}
    both_tasks_done = all(task_states[tid] == "done" for tid in MAP_TASKS)
    runs_ok = all(r.get("returncode") == 0 and not r.get("missing_result") and not r.get("missing_pt") and r.get("result_verified") is True and r.get("remote_cleaned") is True and r.get("queue_outcome") == "done" for r in run_summaries) and len(run_summaries) == 2
    remote_cleanup_ok = bool(remote_cleanup["all_absent"]) and all(r.get("remote_cleaned") is True for r in run_summaries)
    features_refs = []
    for label, fname in BASELINE_SCRIPTS.items():
        p = ROOT / fname
        features_refs.append({"role": label, "path": rel_posix(p) if p.exists() else fname, "exists": p.exists(), "sha256": sha256_file(p) if p.exists() else None, "bytes": p.stat().st_size if p.exists() else None})
    script_refs = {
        "new_head": {"path": rel_posix(LOCAL_SCRIPT), "sha256": sha256_file(LOCAL_SCRIPT), "bytes": LOCAL_SCRIPT.stat().st_size},
        "new_runner": {"path": rel_posix(pathlib.Path(__file__).resolve()), "sha256": sha256_file(pathlib.Path(__file__).resolve()), "bytes": pathlib.Path(__file__).stat().st_size},
        "baseline_references": features_refs,
        "note": "New scripts are this wave's implementations; referenced baseline scripts are cited by relative path and SHA-256 only and were not modified.",
    }
    overall_success = runs_ok and queue_leases_clear and both_tasks_done and checkpoints_ok and not comparison["errors"] and remote_cleanup_ok
    queue_proof = {
        "pre_wave": queue_pre,
        "owner": OWNER, "group": GROUP,
        "revision": st["plan"]["revision"], "digest": st["digest"],
        "task_count": len(st["plan"]["tasks"]), "max_tasks": MAX_TASKS,
        "lease_count": len(st["leases"]), "leases": st["leases"], "our_active_leases": our_active,
        "task_states": task_states, "both_tasks_done": both_tasks_done,
        "queue_leases_clear": queue_leases_clear,
        "slot_reuse": slot_reuse,
        "audit": st["audit"],
        "audit_note": "Queue claims/releases are recorded in audit; fencing tokens are never written to any artifact or log.",
    }
    aggregate = {
        "schema": AGGREGATE_SCHEMA,
        "owner": OWNER, "group": GROUP,
        "artifact_root": rel_posix(ARTIFACT_ROOT),
        "hypothesis_wave": {
            "name": "feature_aug_two_variants_192hidden_variants3",
            "baseline": {"hidden_units": 192, "variants_per_row": 3, "quoted_seeds": [233, 234, 235, 236], "quoted_clean_mean": quoted_manifest["summary"]["clean_accuracy"]["mean"], "quoted_corrupt_mean": quoted_manifest["summary"]["corrupt_accuracy"]["mean"], "quoted_teacher_clean_mean": quoted_manifest["teacher_top6_summary"]["clean_accuracy"]["mean"], "quoted_teacher_corrupt_mean": quoted_manifest["teacher_top6_summary"]["corrupt_accuracy"]["mean"], "quoted_corrupt_gap_vs_teacher": comparison["quoted_previous_4seed_192"]["reference_gap_values"]["corrupt_gap_vs_teacher_mean"]},
            "new_seeds": [241, 242], "corrupt_seeds": {"241": 701, "242": 702},
            "predeclared": True, "variants": AUG_VARIANTS,
            "expected_aug_transforms": EXPECTED_AUG_TRANSFORMS,
            "shared_augmentation_protocol": EXPECTED_AUG_FIELDS,
            "per_gpu_run_trains_both_variants": True,
            "shared_features_and_teacher_soft_labels": True,
            "training_only_feature_augmentation": True,
            "disabled_at_inference": True,
        },
        "manifest_reference": manifest_ref,
        "script_references": script_refs,
        "feature_augmentation": {
            "protocol": "Training-time augmentation on the shared 1536-d fused feature input (audio+text) before LayerNorm/head, applied to both clean and each corrupt training view; fresh draws per view per minibatch; disabled at inference/eval.",
            "variants": EXPECTED_AUG_TRANSFORMS,
            "shared_fields": EXPECTED_AUG_FIELDS,
            "random_source": "Dedicated torch.Generator per variant on CUDA, seeded seed*1000+offset (501 noise, 502 dropout); independent of global Python/Torch/CUDA RNG used for init, minibatch permutations and model-internal Dropout.",
            "scaling": {"feat_noise_005": {"scaling": False, "note": "additive Gaussian noise std=0.05"}, "feat_dropout_010": {"scaling": True, "formula": "mask/(1-p)", "p": 0.10, "note": "inverted dropout scaling matching F.dropout(p=0.10) on the input feature tensor; F.dropout is not called; unscaled zeroing would reduce mean magnitude by 0.90"}},
            "teacher_soft_labels_modified": False,
            "feature_extraction_modified": False,
            "implementation": "hvb_asr_calibrated_ensemble_distill_feature_aug_head.py: augment_fused_features()",
        },
        "quoted_previous_4seed": {"path": rel_posix(QUOTED_PATH), "sha256": sha256_file(QUOTED_PATH), "quoted": True, "note": "Quoted seeds 233-236 metrics from pre-existing result.json artifacts; not recomputed by this run.", "summary": quoted_manifest["summary"], "teacher_top6_summary": quoted_manifest["teacher_top6_summary"], "quoted_stored_summary_from_seeds235_aggregate": quoted_manifest.get("quoted_stored_summary_from_seeds235_aggregate"), "aggregate_consistency_check": quoted_manifest.get("aggregate_consistency_check"), "prior_aggregate_references": quoted_manifest.get("prior_aggregate_references")},
        "runs": run_summaries,
        "checkpoints": checkpoints,
        "checkpoints_ok": checkpoints_ok,
        "per_variant_metrics_2seed": {name: {"seeds": [241, 242], "rows": comparison["per_variant"][name]["rows"], "summary": comparison["per_variant"][name]["summary"], "teacher_top6_same_run": comparison["per_variant"][name]["teacher_top6_same_run"], "student_minus_teacher_top6": comparison["per_variant"][name]["student_minus_teacher_top6"]} for name in AUG_VARIANTS},
        "comparison": comparison,
        "corrupt_gap_comparison": {name: comparison["per_variant"][name]["corrupt_gap_comparison"] for name in AUG_VARIANTS},
        "hypothesis_assessment": comparison["hypothesis_assessment"],
        "queue": queue_proof,
        "remote_cleanup": remote_cleanup,
        "overall_success": overall_success,
        "runner_owner": OWNER, "runner_group": GROUP, "runner_wall_seconds": time.perf_counter() - started,
    }
    (ARTIFACT_ROOT / "aggregate.json").write_text(json.dumps(aggregate, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    key_summary_fields = ["clean_accuracy", "clean_macro_f1", "corrupt_accuracy", "corrupt_macro_f1", "clean_selective_0.70_accuracy", "corrupt_selective_0.70_accuracy", "clean_selective_0.70_coverage", "corrupt_selective_0.70_coverage", "clean_selective_0.85_accuracy", "corrupt_selective_0.85_accuracy", "clean_selective_0.85_coverage", "corrupt_selective_0.85_coverage", "p95_ms_head_only", "checkpoint_bytes", "parameter_count"]
    log(json.dumps({
        "schema": AGGREGATE_SCHEMA, "overall_success": overall_success, "checkpoints_ok": checkpoints_ok,
        "per_variant_2seed_summary": {name: {k: comparison["per_variant"][name]["summary"].get(k) for k in key_summary_fields} for name in AUG_VARIANTS},
        "teacher_top6_same_run_summary": {k: comparison["per_variant"][AUG_VARIANTS[0]]["teacher_top6_same_run"]["summary"].get(k) for k in ["clean_accuracy", "corrupt_accuracy", "p95_ms_head_only", "total_checkpoint_bytes"]},
        "quoted_4seed_192_summary": {k: comparison["quoted_previous_4seed_192"]["summary"].get(k) for k in ["clean_accuracy", "corrupt_accuracy", "p95_ms_head_only", "checkpoint_bytes"]},
        "hypothesis_assessment": {k: comparison["hypothesis_assessment"][k] for k in ["classification", "candidate_variants", "diagnostic_variants", "conclusion"]},
        "remote_cleanup": remote_cleanup,
        "queue": {"revision": st["plan"]["revision"], "lease_count": len(st["leases"]), "digest": st["digest"], "queue_leases_clear": queue_leases_clear, "both_tasks_done": both_tasks_done, "task_states": task_states},
    }, ensure_ascii=False, indent=2))
    return 0 if overall_success else 1


if __name__ == "__main__":
    raise SystemExit(main())
