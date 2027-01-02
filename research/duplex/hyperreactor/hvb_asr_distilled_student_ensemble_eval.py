"""Evaluation-only SLUE-HVB distilled-student ensemble comparison (predeclared, advisory).

This script performs NO training, writes NO checkpoints, and modifies NO manifests.
It loads six 192-hidden distilled student heads (seeds 233-238) and the six 192-hidden
teacher top6 heads with torch.load(weights_only=True), extracts one shared validation
clean feature tensor and one shared corrupt feature tensor from frozen Whisper-small and
DistilBERT encoders, and compares a predeclared list of single-head and mean-probability
comparisons on both corrupt seeds 701 and 702 (one GPUHub run each).
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import random
import re
import sys
import time
import wave
from pathlib import Path

CLASSES = ["none", "query"]
SCHEMA = "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval/1"
STUDENT_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill/1"
STUDENT_MANIFEST_SCHEMA = "hyperreactor.slue-hvb.asr-distilled-student-ensemble-eval-student-manifest/1"
TEACHER_MANIFEST_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-teacher-manifest/1"
THRESHOLDS = [0.70, 0.85]
GRID = [0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.90]
EXPECTED_HIDDEN = 192
EXPECTED_DROPOUT = 0.10
EXPECTED_STUDENT_SEEDS = [233, 234, 235, 236, 237, 238]
EXPECTED_STUDENT_BYTES = 1196937
EXPECTED_TEACHER_BYTES = 1197129
EXPECTED_PARAMETER_COUNT = 298562
EXPECTED_TEACHER_FAMILIES = ["retry3", "consistency", "weight2"]
EXPECTED_TEACHER_NAMES = [
    "retry3_seed213", "retry3_seed214",
    "consistency_seed227", "consistency_seed228",
    "weight2_seed229", "weight2_seed230",
]
EXPECTED_STATE_SHAPES = {
    "0.weight": (1536,), "0.bias": (1536,),
    "1.weight": (192, 1536), "1.bias": (192,),
    "4.weight": (2, 192), "4.bias": (2,),
}
ACCURACY_TOLERANCE_ROWS = 2
MACRO_F1_TOLERANCE = 0.01
REPRO_STRICT_EPS = 1e-9
CLEAN_FLOOR_GAP = 0.01
QUOTED_FOUR_SEED_CLEAN_ACCURACY = 0.9552083333333334
QUOTED_FOUR_SEED_CORRUPT_ACCURACY = 0.91875
PRIMARY_ENTRY = "students4_233_236_mean_prob"
REQUIRED_ENTRY_NAMES = [
    "student_single_seed233", "student_single_seed234", "student_single_seed235",
    "student_single_seed236", "student_single_seed237", "student_single_seed238",
    "students4_233_236_mean_prob",
    "students2_233_234_mean_prob", "students3_233_235_mean_prob", "students6_233_238_mean_prob",
    "students4_233_236_mean_logits_softmax",
    "teacher_top6_mean_prob",
    "teacher_single_retry3_seed213", "teacher_single_retry3_seed214",
    "teacher_single_consistency_seed227", "teacher_single_consistency_seed228",
    "teacher_single_weight2_seed229", "teacher_single_weight2_seed230",
]


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_text(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def resolve_path(value):
    p = Path(value)
    return p if p.is_absolute() else Path.cwd() / p


def read_wav(path, torch_mod):
    with wave.open(str(path), "rb") as f:
        if f.getnchannels() != 1 or f.getframerate() != 16000 or f.getsampwidth() != 2:
            raise ValueError(f"unsupported wav {path}")
        return torch_mod.frombuffer(f.readframes(f.getnframes()), dtype=torch_mod.int16).clone().float() / 32768.0


def macro_f1(truth, pred):
    vals = []
    for c in CLASSES:
        tp = sum(a == c and b == c for a, b in zip(truth, pred))
        fp = sum(a != c and b == c for a, b in zip(truth, pred))
        fn = sum(a == c and b != c for a, b in zip(truth, pred))
        p = tp / max(1, tp + fp)
        r = tp / max(1, tp + fn)
        vals.append(2 * p * r / max(1e-12, p + r))
    return sum(vals) / len(vals)


def corrupt(text, rng, kind):
    words = re.findall(r"\S+", text.strip())
    if not words:
        return text
    if len(words) == 1:
        return words[0] + (" noise" if kind % 2 else "")
    if kind == 0:
        keep = [w for i, w in enumerate(words) if i != rng.randrange(len(words))]
    elif kind == 1:
        keep = list(words)
        keep[rng.randrange(len(keep))] = "uh"
    elif kind == 2:
        keep = words[:max(1, len(words) // 2)]
    else:
        i = rng.randrange(len(words))
        keep = words[:i + 1] + [words[i]] + words[i + 1:]
    return " ".join(keep)


def metric_block_lists(probs, truth, non_idx, overlap_count):
    """Pure-Python metric block matching the historical student/teacher schema."""
    pred_idx = []
    conf = []
    for row in probs:
        vals = [float(x) for x in row]
        best_i = 0
        for j in range(1, len(vals)):
            if vals[j] > vals[best_i]:
                best_i = j
        pred_idx.append(best_i)
        conf.append(max(vals))
    pred_labels = [CLASSES[i] for i in pred_idx]

    def acc(idx):
        idx = list(idx)
        return sum(truth[i] == pred_labels[i] for i in idx) / len(idx) if idx else None

    def selective(threshold):
        kept = [i for i in non_idx if conf[i] >= threshold]
        return {
            "threshold": threshold,
            "coverage": len(kept) / len(non_idx) if non_idx else None,
            "accuracy": acc(kept),
            "rows": len(kept),
        }

    return {
        "accuracy": acc(range(len(truth))),
        "macro_f1": macro_f1(truth, pred_labels),
        "non_overlap_accuracy": acc(non_idx),
        "non_overlap_rows": len(non_idx),
        "overlap_rows": overlap_count,
        "overlap_forced_abstain_rate": 1.0,
        "selective": {f"{t:.2f}": selective(t) for t in THRESHOLDS},
        "threshold_grid": [selective(t) for t in GRID],
    }


def metric_block(probs, truth, non_idx, overlap_count):
    arr = probs.detach().float().cpu().tolist()
    return metric_block_lists(arr, truth, non_idx, overlap_count)


def aggregate_probs(logits, indices, aggregation):
    z = logits[indices]
    if aggregation == "average_logits_softmax":
        return z.mean(dim=0).softmax(-1)
    if aggregation == "average_probabilities":
        return z.softmax(-1).mean(dim=0)
    raise ValueError(f"unknown aggregation {aggregation}")


def _collect_metric_fields(block):
    out = {}
    for key in ("accuracy", "macro_f1", "non_overlap_accuracy"):
        if key in block:
            out[key] = block.get(key)
    sel = block.get("selective", {}) or {}
    for th in ("0.70", "0.85"):
        sub = sel.get(th) or {}
        for field in ("accuracy", "coverage"):
            out[f"selective_{th}_{field}"] = sub.get(field)
    return out


def _tolerance_for(field, n_total=240, n_non_overlap=194):
    if field == "macro_f1":
        return MACRO_F1_TOLERANCE
    if field in ("non_overlap_accuracy",) or field.startswith("selective_"):
        return ACCURACY_TOLERANCE_ROWS / float(n_non_overlap)
    return ACCURACY_TOLERANCE_ROWS / float(n_total)


def compare_metrics(observed_block, published_block, n_total=240, n_non_overlap=194):
    obs = _collect_metric_fields(observed_block)
    pub = _collect_metric_fields(published_block)
    fields = {}
    all_ok = True
    all_strict = True
    max_abs = 0.0
    acc_rows = None
    for key in sorted(set(obs) | set(pub)):
        o = obs.get(key)
        p = pub.get(key)
        tol = _tolerance_for(key, n_total, n_non_overlap)
        if o is None or p is None:
            fields[key] = {"observed": o, "published": p, "abs_diff": None, "tolerance": tol,
                           "within_tolerance": False, "strict_1e-9": False, "present": False}
            all_ok = False
            all_strict = False
            continue
        d = abs(float(o) - float(p))
        within = bool(d <= tol + 1e-12)
        strict = bool(d <= REPRO_STRICT_EPS)
        fields[key] = {"observed": o, "published": p, "abs_diff": d, "tolerance": tol,
                       "within_tolerance": within, "strict_1e-9": strict, "present": True}
        all_ok = all_ok and within
        all_strict = all_strict and strict
        max_abs = max(max_abs, d)
        if key == "accuracy":
            acc_rows = d * n_total
    scalars = {}
    scalars_ok = True
    for key in ("overlap_forced_abstain_rate", "non_overlap_rows", "overlap_rows"):
        if key in observed_block or key in published_block:
            eq = observed_block.get(key) == published_block.get(key)
            scalars[key] = {"observed": observed_block.get(key), "published": published_block.get(key), "equal": eq}
            scalars_ok = scalars_ok and eq
    return {
        "fields": fields,
        "scalar_fields": scalars,
        "scalars_match": bool(scalars_ok),
        "within_tolerance": bool(all_ok and scalars_ok),
        "strict_1e-9": bool(all_strict and scalars_ok),
        "max_abs_diff": max_abs,
        "accuracy_diff_rows": acc_rows,
        "max_accuracy_diff_rows": acc_rows,
        "strict_1e-9_eps": REPRO_STRICT_EPS,
        "tolerance": {
            "accuracy_rows": ACCURACY_TOLERANCE_ROWS,
            "accuracy_total_abs": ACCURACY_TOLERANCE_ROWS / float(n_total),
            "non_overlap_abs": ACCURACY_TOLERANCE_ROWS / float(n_non_overlap),
            "macro_f1_abs": MACRO_F1_TOLERANCE,
        },
    }


def comparison_definitions(students_meta, teacher_meta):
    """Fixed predeclared comparison list; no validation-based subset search."""
    sp = {m["name"]: m for m in students_meta}
    tp = {m["name"]: m for m in teacher_meta}
    student_names = {int(m["seed"]): m["name"] for m in students_meta}
    for seed in EXPECTED_STUDENT_SEEDS:
        if seed not in student_names:
            raise RuntimeError(f"missing student seed {seed} in student manifest")
        if student_names[seed] != f"student_seed{seed}":
            raise RuntimeError(f"unexpected student name for seed {seed}: {student_names[seed]}")
    teacher_names = [m["name"] for m in teacher_meta]
    if teacher_names != EXPECTED_TEACHER_NAMES:
        raise RuntimeError(f"unexpected teacher member order/names: {teacher_names}")
    defs = []
    for seed in EXPECTED_STUDENT_SEEDS:
        name = student_names[seed]
        defs.append({
            "name": f"student_single_seed{seed}", "kind": "single_student",
            "role": "single_student_reference", "members": [name], "member_seeds": [seed],
            "aggregation": "average_probabilities",
            "aggregation_description": "single head softmax probabilities (mean over one member probability vector)",
            "head_count": 1, "predeclared": True, "diagnostic_only": False,
            "subset_selection_on_validation": False, "primary": False,
        })
    def add_student_ensemble(name, seeds, kind, role, aggregation, description, primary):
        members = [student_names[s] for s in seeds]
        defs.append({
            "name": name, "kind": kind, "role": role, "members": members, "member_seeds": list(seeds),
            "aggregation": aggregation, "aggregation_description": description,
            "head_count": len(seeds), "predeclared": True, "diagnostic_only": False,
            "subset_selection_on_validation": False, "primary": bool(primary),
        })
    add_student_ensemble("students4_233_236_mean_prob", [233, 234, 235, 236],
                         "student_ensemble_mean_prob", "primary", "average_probabilities",
                         "mean over member softmax probability vectors (variants=3 seeds 233-236)", True)
    add_student_ensemble("students2_233_234_mean_prob", [233, 234],
                         "cumulative_student_ensemble_mean_prob", "exploratory_cumulative_2seed",
                         "average_probabilities", "mean over member softmax probability vectors (cumulative seeds 233-234)", False)
    add_student_ensemble("students3_233_235_mean_prob", [233, 234, 235],
                         "cumulative_student_ensemble_mean_prob", "exploratory_cumulative_3seed",
                         "average_probabilities", "mean over member softmax probability vectors (cumulative seeds 233-235)", False)
    add_student_ensemble("students6_233_238_mean_prob", [233, 234, 235, 236, 237, 238],
                         "cumulative_student_ensemble_mean_prob", "secondary_exploratory_6seed_includes_v5",
                         "average_probabilities", "mean over member softmax probability vectors (cumulative seeds 233-238; includes variants=5 seeds 237/238)", False)
    add_student_ensemble("students4_233_236_mean_logits_softmax", [233, 234, 235, 236],
                         "student_ensemble_mean_logits_softmax", "secondary_aggregation_control",
                         "average_logits_softmax", "mean over member logits then softmax (aggregation secondary control for seeds 233-236)", False)
    defs.append({
        "name": "teacher_top6_mean_prob", "kind": "teacher_top6_mean_prob",
        "role": "same_run_teacher_reference", "members": list(teacher_names),
        "member_seeds": [int(tp[n]["seed"]) for n in teacher_names],
        "aggregation": "average_probabilities",
        "aggregation_description": "mean over the six teacher softmax probability vectors",
        "head_count": 6, "predeclared": True, "diagnostic_only": False,
        "subset_selection_on_validation": False, "primary": False,
    })
    for name in teacher_names:
        defs.append({
            "name": f"teacher_single_{name}", "kind": "single_teacher",
            "role": "teacher_single_reference", "members": [name],
            "member_seeds": [int(tp[name]["seed"])],
            "aggregation": "average_probabilities",
            "aggregation_description": "single teacher head softmax probabilities",
            "head_count": 1, "predeclared": True, "diagnostic_only": False,
            "subset_selection_on_validation": False, "primary": False,
        })
    if [d["name"] for d in defs] != REQUIRED_ENTRY_NAMES:
        raise RuntimeError("comparison definitions do not match predeclared name list")
    if len(defs) != 18:
        raise RuntimeError(f"expected 18 measured comparison definitions, got {len(defs)}")
    return defs


def evaluate_hypothesis(primary_clean_acc, primary_corrupt_acc, teacher_clean_acc, teacher_corrupt_acc,
                        quoted_four_clean_mean, quoted_four_corrupt_mean,
                        same_run_four_clean_mean, same_run_four_corrupt_mean,
                        clean_floor_gap=CLEAN_FLOOR_GAP):
    """Pure predeclared decision rule; descriptive evaluation-only classification."""
    eps = 1e-12
    teacher_corrupt_gap = teacher_corrupt_acc - quoted_four_corrupt_mean
    half_gap_target = teacher_corrupt_acc - 0.5 * teacher_corrupt_gap
    a_improves = bool(primary_corrupt_acc > quoted_four_corrupt_mean + eps)
    a_reaches = bool(primary_corrupt_acc >= half_gap_target - eps)
    clean_floor = teacher_clean_acc - clean_floor_gap
    b_teacher_floor = bool(primary_clean_acc >= clean_floor - eps)
    b_quoted_four_mean = bool(primary_clean_acc >= quoted_four_clean_mean - eps)
    b_same_run_four_mean = bool(primary_clean_acc >= same_run_four_clean_mean - eps)
    cond_a = a_improves and a_reaches
    cond_b = b_teacher_floor and b_quoted_four_mean and b_same_run_four_mean
    passed = bool(cond_a and cond_b)
    same_run_corrupt_gap = teacher_corrupt_acc - same_run_four_corrupt_mean
    same_run_half_target = teacher_corrupt_acc - 0.5 * same_run_corrupt_gap
    sens_a = bool((primary_corrupt_acc > same_run_four_corrupt_mean + eps) and (primary_corrupt_acc >= same_run_half_target - eps))
    sens_b = bool((primary_clean_acc >= clean_floor - eps) and (primary_clean_acc >= same_run_four_clean_mean - eps))
    closed_fraction = None
    if teacher_corrupt_gap > eps:
        closed_fraction = (primary_corrupt_acc - quoted_four_corrupt_mean) / teacher_corrupt_gap
    return {
        "hypothesis": "Averaging probabilities of the four variants=3 distilled 192-hidden student heads (seeds 233-236) at inference shrinks the corrupt accuracy gap to same-run teacher top6 by at least half in both corrupt-seed runs (701 and 702), while preserving clean accuracy (>= same-run teacher top6 clean accuracy - 0.01 and >= four-student single-model clean mean).",
        "rule": "per corrupt-seed run s: (a) primary corrupt accuracy > quoted four-student corrupt mean (0.91875) AND >= teacher_top6_same_run_corrupt_accuracy - 0.5*(teacher_top6_same_run_corrupt_accuracy - quoted_four_student_corrupt_mean); (b) primary clean accuracy >= teacher_top6_same_run_clean_accuracy - 0.01 AND >= four-student single-model clean mean (both same-run and quoted). Evaluation-only advisory comparison; not deployment authorization.",
        "quoted_four_student_mean": {"clean_accuracy": quoted_four_clean_mean, "corrupt_accuracy": quoted_four_corrupt_mean},
        "same_run_four_student_single_mean": {"clean_accuracy": same_run_four_clean_mean, "corrupt_accuracy": same_run_four_corrupt_mean},
        "primary": {"clean_accuracy": primary_clean_acc, "corrupt_accuracy": primary_corrupt_acc},
        "teacher_top6_same_run": {"clean_accuracy": teacher_clean_acc, "corrupt_accuracy": teacher_corrupt_acc},
        "condition_a_corrupt_gap_at_least_half_closed": {
            "teacher_corrupt_gap_vs_quoted_four_mean": teacher_corrupt_gap,
            "half_gap_target_corrupt_accuracy": half_gap_target,
            "improvement_over_quoted_four_mean": primary_corrupt_acc - quoted_four_corrupt_mean,
            "improves_over_quoted_four_mean": a_improves,
            "reaches_half_gap_target": a_reaches,
            "fraction_of_gap_closed": closed_fraction,
            "passed": cond_a,
        },
        "condition_b_clean_accuracy_preserved": {
            "teacher_clean_floor": clean_floor,
            "teacher_clean_floor_passed": b_teacher_floor,
            "quoted_four_student_clean_mean_passed": b_quoted_four_mean,
            "same_run_four_student_clean_mean_passed": b_same_run_four_mean,
            "passed": cond_b,
        },
        "passed": passed,
        "classification": "advisory-comparison" if passed else "diagnostic",
        "sensitivity_same_run_four_student_baseline": {
            "note": "Alternative baseline using the same-run single-student mean corrupt accuracy instead of the quoted four-student mean; reported for transparency and NOT used for the primary classification.",
            "corrupt_gap_target_accuracy": same_run_half_target,
            "condition_a_passed": sens_a,
            "condition_b_passed": sens_b,
            "passed": bool(sens_a and sens_b),
        },
        "advisory_only": True,
        "deployment_authorized": False,
        "new_checkpoints_created": False,
        "effect_free": True,
    }


def _tensor_sha256(tensor):
    arr = tensor.detach().to("cpu", dtype=tensor.dtype).contiguous()
    return sha256_bytes(arr.numpy().tobytes())


def _latency_percentiles(times_ns):
    ordered = sorted(times_ns)
    def pct(p):
        return ordered[max(0, math.ceil(p / 100.0 * len(ordered)) - 1)] / 1e6
    return {
        "p50_ms": pct(50), "p95_ms": pct(95), "p99_ms": pct(99),
        "min_ms": ordered[0] / 1e6, "max_ms": ordered[-1] / 1e6,
        "mean_ms": (sum(ordered) / len(ordered)) / 1e6,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--audio-model", required=True)
    ap.add_argument("--text-model", required=True)
    ap.add_argument("--audio-root", required=True)
    ap.add_argument("--jsonl", required=True)
    ap.add_argument("--students-manifest", required=True)
    ap.add_argument("--teachers-manifest", required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--device", default="cuda:0")
    ap.add_argument("--corrupt-seed", type=int, required=True)
    ap.add_argument("--decode-batch", type=int, default=8)
    ap.add_argument("--text-batch", type=int, default=128)
    ap.add_argument("--latency-samples", type=int, default=200)
    ap.add_argument("--latency-warmup", type=int, default=20)
    args = ap.parse_args()
    if args.corrupt_seed not in (701, 702):
        raise SystemExit("corrupt-seed must be 701 or 702")
    import torch
    from torch import nn
    from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

    started = time.perf_counter()
    device = torch.device(args.device)
    if device.type != "cuda" or not torch.cuda.is_available():
        raise RuntimeError(f"this evaluation expects a CUDA device, got {device}")
    random.seed(args.corrupt_seed)
    torch.manual_seed(args.corrupt_seed)
    torch.cuda.manual_seed_all(args.corrupt_seed)

    def build_head(width, dropout):
        return nn.Sequential(
            nn.LayerNorm(1536),
            nn.Linear(1536, width),
            nn.GELU(),
            nn.Dropout(dropout),
            nn.Linear(width, 2),
        )

    def validate_state(state, label):
        if not isinstance(state, dict) or set(state.keys()) != set(EXPECTED_STATE_SHAPES.keys()):
            raise RuntimeError(f"incompatible state_dict keys for {label}: {sorted(state.keys()) if isinstance(state, dict) else type(state)}")
        bad = [k for k, shape in EXPECTED_STATE_SHAPES.items() if tuple(state[k].shape) != shape]
        if bad:
            raise RuntimeError(f"incompatible state_dict shapes for {label}: {bad}")

    # ---- manifests ----
    student_manifest_path = resolve_path(args.students_manifest)
    student_raw = student_manifest_path.read_bytes()
    student_manifest = json.loads(student_raw.decode("utf-8"))
    student_manifest_sha = sha256_bytes(student_raw)
    if student_manifest.get("schema") != STUDENT_MANIFEST_SCHEMA:
        raise RuntimeError("unexpected student manifest schema: " + str(student_manifest.get("schema")))
    student_members = student_manifest.get("members", [])
    if len(student_members) != 6 or sorted(int(m.get("seed", -1)) for m in student_members) != EXPECTED_STUDENT_SEEDS:
        raise RuntimeError("student manifest must contain exactly seeds 233-238")
    if [m["name"] for m in student_members] != [f"student_seed{s}" for s in EXPECTED_STUDENT_SEEDS]:
        raise RuntimeError("unexpected student member names/order in student manifest")
    teacher_manifest_path = resolve_path(args.teachers_manifest)
    teacher_raw = teacher_manifest_path.read_bytes()
    teacher_manifest = json.loads(teacher_raw.decode("utf-8"))
    teacher_manifest_sha = sha256_bytes(teacher_raw)
    if teacher_manifest.get("schema") != TEACHER_MANIFEST_SCHEMA:
        raise RuntimeError("unexpected teacher manifest schema: " + str(teacher_manifest.get("schema")))
    if teacher_manifest.get("aggregation") != "average_probabilities":
        raise RuntimeError("teacher manifest aggregation must be average_probabilities")
    teacher_members = teacher_manifest.get("members", [])
    if len(teacher_members) != 6 or [m["name"] for m in teacher_members] != EXPECTED_TEACHER_NAMES:
        raise RuntimeError("teacher manifest must contain the six expected top6 teacher members")
    if teacher_manifest.get("teacher_count") != 6:
        raise RuntimeError("teacher manifest teacher_count must be 6")
    fam_counts = {f: sum(1 for m in teacher_members if m.get("family") == f) for f in EXPECTED_TEACHER_FAMILIES}
    if fam_counts != {f: 2 for f in EXPECTED_TEACHER_FAMILIES}:
        raise RuntimeError("unexpected teacher family composition: " + json.dumps(fam_counts))
    tmr = student_manifest.get("teacher_manifest_reference", {})
    if tmr.get("sha256") != teacher_manifest_sha:
        raise RuntimeError("teacher manifest SHA mismatch vs student manifest reference: %s != %s" % (teacher_manifest_sha, tmr.get("sha256")))
    quoted_ref = student_manifest.get("quoted_previous_4seed", {})
    four_members = [m for m in student_members if int(m["seed"]) in (233, 234, 235, 236)]
    quoted_four_clean = sum(m["published_metrics"]["clean"]["accuracy"] for m in four_members) / 4.0
    quoted_four_corrupt = sum(m["published_metrics"]["corrupt"]["accuracy"] for m in four_members) / 4.0
    if abs(quoted_four_clean - float(quoted_ref.get("clean_accuracy_mean", -1))) > 1e-12:
        raise RuntimeError("student manifest quoted four-student clean mean mismatch")
    if abs(quoted_four_corrupt - float(quoted_ref.get("corrupt_accuracy_mean", -1))) > 1e-12:
        raise RuntimeError("student manifest quoted four-student corrupt mean mismatch")
    if abs(quoted_four_clean - QUOTED_FOUR_SEED_CLEAN_ACCURACY) > 1e-12 or abs(quoted_four_corrupt - QUOTED_FOUR_SEED_CORRUPT_ACCURACY) > 1e-12:
        raise RuntimeError("quoted four-student means do not match predeclared quoted values")
    # ---- load six student heads ----
    heads = {}
    student_meta_loaded = []
    for meta in student_members:
        ckpt_path = resolve_path(meta["checkpoint_path"])
        data = ckpt_path.read_bytes()
        actual_sha = sha256_bytes(data)
        if actual_sha != meta["checkpoint_sha256"]:
            raise RuntimeError(f"student checkpoint SHA mismatch for {meta['name']}: {actual_sha} != {meta['checkpoint_sha256']}")
        if len(data) != EXPECTED_STUDENT_BYTES or int(meta.get("bytes", -1)) != EXPECTED_STUDENT_BYTES:
            raise RuntimeError(f"student checkpoint bytes mismatch for {meta['name']}: {len(data)}")
        loaded = torch.load(str(ckpt_path), map_location="cpu", weights_only=True)
        state = loaded.get("state_dict") if isinstance(loaded, dict) else None
        validate_state(state, meta["name"])
        if loaded.get("schema") != STUDENT_SCHEMA:
            raise RuntimeError(f"student schema mismatch for {meta['name']}: {loaded.get('schema')}")
        if int(loaded.get("seed", -1)) != int(meta["seed"]):
            raise RuntimeError(f"student checkpoint seed mismatch for {meta['name']}")
        if int(loaded.get("hidden_units", -1)) != EXPECTED_HIDDEN:
            raise RuntimeError(f"student hidden_units mismatch for {meta['name']}")
        if loaded.get("classes") is not None and list(loaded.get("classes")) != CLASSES:
            raise RuntimeError(f"student classes mismatch for {meta['name']}")
        param_count = int(sum(v.numel() for v in state.values() if torch.is_tensor(v)))
        if param_count != EXPECTED_PARAMETER_COUNT:
            raise RuntimeError(f"student parameter_count mismatch for {meta['name']}: {param_count}")
        head = build_head(EXPECTED_HIDDEN, EXPECTED_DROPOUT).to(device).eval()
        head.load_state_dict(state, strict=True)
        for p in head.parameters():
            p.requires_grad_(False)
        if head.training:
            raise RuntimeError(f"student head not in eval mode: {meta['name']}")
        heads[meta["name"]] = head
        student_meta_loaded.append({
            "name": meta["name"], "seed": int(meta["seed"]), "family": meta.get("family", "distilled_student"),
            "variants_per_row": int(meta["variants_per_row"]),
            "checkpoint_sha256": actual_sha, "checkpoint_bytes": len(data),
            "parameter_count": param_count, "hidden_units": EXPECTED_HIDDEN, "dropout": EXPECTED_DROPOUT,
            "architecture": "LayerNorm(1536) -> Linear(1536,192) -> GELU -> Dropout(0.10) -> Linear(192,2)",
            "schema": loaded.get("schema"), "classes": list(loaded.get("classes")) if loaded.get("classes") is not None else None,
            "load_weights_only": True, "eval_mode": not head.training,
            "published_corrupt_seed": int(meta["published_metrics"]["corrupt_seed"]),
        })
    # ---- load six teacher heads from the referenced manifest ----
    teacher_meta_loaded = []
    for meta in teacher_members:
        ckpt_path = resolve_path(meta["checkpoint_path"])
        data = ckpt_path.read_bytes()
        actual_sha = sha256_bytes(data)
        if actual_sha != meta["checkpoint_sha256"]:
            raise RuntimeError(f"teacher checkpoint SHA mismatch for {meta['name']}: {actual_sha} != {meta['checkpoint_sha256']}")
        if len(data) != EXPECTED_TEACHER_BYTES or int(meta.get("bytes", -1)) != EXPECTED_TEACHER_BYTES:
            raise RuntimeError(f"teacher checkpoint bytes mismatch for {meta['name']}: {len(data)}")
        loaded = torch.load(str(ckpt_path), map_location="cpu", weights_only=True)
        state = loaded.get("state_dict") if isinstance(loaded, dict) else None
        validate_state(state, meta["name"])
        if loaded.get("classes") is not None and list(loaded.get("classes")) != CLASSES:
            raise RuntimeError(f"teacher classes mismatch for {meta['name']}")
        if loaded.get("hidden_units") is not None and int(loaded.get("hidden_units")) != EXPECTED_HIDDEN:
            raise RuntimeError(f"teacher hidden_units mismatch for {meta['name']}")
        if loaded.get("seed") is not None and int(loaded.get("seed")) != int(meta["seed"]):
            raise RuntimeError(f"teacher checkpoint seed mismatch for {meta['name']}")
        param_count = int(sum(v.numel() for v in state.values() if torch.is_tensor(v)))
        if param_count != EXPECTED_PARAMETER_COUNT:
            raise RuntimeError(f"teacher parameter_count mismatch for {meta['name']}: {param_count}")
        head = build_head(EXPECTED_HIDDEN, EXPECTED_DROPOUT).to(device).eval()
        head.load_state_dict(state, strict=True)
        for p in head.parameters():
            p.requires_grad_(False)
        if head.training:
            raise RuntimeError(f"teacher head not in eval mode: {meta['name']}")
        heads[meta["name"]] = head
        teacher_meta_loaded.append({
            "name": meta["name"], "seed": int(meta["seed"]), "family": meta.get("family"),
            "checkpoint_sha256": actual_sha, "checkpoint_bytes": len(data),
            "parameter_count": param_count, "hidden_units": EXPECTED_HIDDEN, "dropout": EXPECTED_DROPOUT,
            "architecture": "LayerNorm(1536) -> Linear(1536,192) -> GELU -> Dropout(0.10) -> Linear(192,2)",
            "schema": loaded.get("schema") if isinstance(loaded, dict) else None,
            "classes": list(loaded.get("classes")) if isinstance(loaded, dict) and loaded.get("classes") is not None else None,
            "load_weights_only": True, "eval_mode": not head.training,
        })
    if len(heads) != 12:
        raise RuntimeError("expected 12 loaded heads (6 students + 6 teachers)")
    print(f"loaded {len(student_meta_loaded)} student heads + {len(teacher_meta_loaded)} teacher heads in eval mode (weights_only=True)", flush=True)

    # ---- data ----
    raw = Path(args.jsonl).read_bytes()
    rows = [json.loads(x) for x in raw.decode("utf-8").splitlines() if x.strip()]
    train = [r for r in rows if r["split"] == "train"]
    held = [r for r in rows if r["split"] == "validation"]
    if len(rows) != 740 or len(train) != 500 or len(held) != 240:
        raise RuntimeError(f"unexpected row counts in jsonl: total={len(rows)} train={len(train)} dev={len(held)}")
    data_sha = sha256_bytes(raw)
    if data_sha != student_manifest.get("data_sha256"):
        raise RuntimeError("jsonl data_sha256 mismatch vs student manifest")
    truth = [r["query_label"] for r in held]
    non_idx = [i for i, r in enumerate(held) if not r["overlap"]]
    overlap_count = len(held) - len(non_idx)
    if len(non_idx) != 194 or overlap_count != 46:
        raise RuntimeError(f"unexpected overlap split: non_overlap={len(non_idx)} overlap={overlap_count}")
    if any(t not in CLASSES for t in truth):
        raise RuntimeError("unexpected validation label")

    # ---- frozen encoders ----
    extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True)
    processor = WhisperProcessor.from_pretrained(args.audio_model, local_files_only=True)
    asr = WhisperForConditionalGeneration.from_pretrained(args.audio_model, local_files_only=True).to(device).eval()
    tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True)
    textenc = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for enc in (asr, textenc):
        for p in enc.parameters():
            p.requires_grad_(False)
    audio_integrity = {"files_read": 0, "declared_sha_verified": 0, "declared_sha_mismatch": 0}

    def encode_audio(items):
        texts, audio_vecs = [], []
        with torch.inference_mode():
            for st in range(0, len(items), args.decode_batch):
                group = items[st:st + args.decode_batch]
                waves = []
                for r in group:
                    path = Path(args.audio_root) / r["audio_path"]
                    data = path.read_bytes()
                    actual = sha256_bytes(data)
                    declared = r.get("audio_sha256")
                    if declared:
                        if actual != declared:
                            audio_integrity["declared_sha_mismatch"] += 1
                            raise RuntimeError(f"audio sha256 mismatch for {r['audio_path']}: {actual} != {declared}")
                        audio_integrity["declared_sha_verified"] += 1
                    audio_integrity["files_read"] += 1
                    waves.append(read_wav(path, torch))
                batch = extractor([w.numpy() for w in waves], sampling_rate=16000, return_tensors="pt", padding="max_length", truncation=True, max_length=480000, return_attention_mask=True)
                feats = batch.input_features.to(device)
                attn = batch.get("attention_mask")
                attn = attn.to(device) if attn is not None else None
                ids = asr.generate(feats, attention_mask=attn, max_new_tokens=64, language="english", task="transcribe")
                texts.extend(processor.batch_decode(ids, skip_special_tokens=True))
                audio_vecs.append(asr.model.encoder(feats).last_hidden_state.mean(1).float())
        return texts, torch.cat(audio_vecs)

    def encode_text(texts):
        out = []
        with torch.inference_mode():
            for st in range(0, len(texts), args.text_batch):
                ti = tokenizer(texts[st:st + args.text_batch], padding=True, truncation=True, max_length=128, return_tensors="pt")
                ti = {k: v.to(device) for k, v in ti.items()}
                th = textenc(**ti).last_hidden_state
                mask = ti["attention_mask"].unsqueeze(-1).float()
                out.append(((th * mask).sum(1) / mask.sum(1).clamp_min(1)).float())
        return torch.cat(out)

    t_feat_start = time.perf_counter()
    t0 = time.perf_counter()
    transcripts, audio_vec = encode_audio(held)
    t_audio = time.perf_counter() - t0
    t0 = time.perf_counter()
    clean_text = encode_text(transcripts)
    t_clean_text = time.perf_counter() - t0
    rng_eval = random.Random(args.corrupt_seed + 991)
    corrupted_transcripts = [corrupt(t, rng_eval, i % 4) for i, t in enumerate(transcripts)]
    t0 = time.perf_counter()
    corrupt_text = encode_text(corrupted_transcripts)
    t_corrupt_text = time.perf_counter() - t0
    dx = torch.cat([audio_vec, clean_text], 1)
    cx = torch.cat([audio_vec, corrupt_text], 1)
    if dx.shape != (len(held), 1536) or cx.shape != (len(held), 1536):
        raise RuntimeError(f"unexpected feature shapes: clean={tuple(dx.shape)} corrupt={tuple(cx.shape)}")
    if audio_integrity["files_read"] != len(held) or audio_integrity["declared_sha_verified"] != len(held) or audio_integrity["declared_sha_mismatch"] != 0:
        raise RuntimeError(f"audio integrity check incomplete/mismatched: {audio_integrity}")
    t_feat_end = time.perf_counter()
    clean_feature_sha = _tensor_sha256(dx)
    corrupt_feature_sha = _tensor_sha256(cx)
    print(f"features ready: rows={len(held)} non_overlap={len(non_idx)} dim=1536 shared_by=12 clean_sha={clean_feature_sha[:16]} corrupt_sha={corrupt_feature_sha[:16]}", flush=True)

    # ---- all model logits from the exact same shared feature tensors ----
    head_order = [m["name"] for m in student_meta_loaded] + [m["name"] for m in teacher_meta_loaded]
    head_index = {name: i for i, name in enumerate(head_order)}
    t_infer_start = time.perf_counter()
    with torch.inference_mode():
        all_clean_logits = torch.stack([heads[name](dx) for name in head_order], dim=0)
        all_corrupt_logits = torch.stack([heads[name](cx) for name in head_order], dim=0)
    t_infer_end = time.perf_counter()
    if tuple(all_clean_logits.shape) != (12, len(held), 2) or tuple(all_corrupt_logits.shape) != (12, len(held), 2):
        raise RuntimeError("unexpected logits shape")
    logits_sha = {
        "clean": {name: _tensor_sha256(all_clean_logits[head_index[name]]) for name in head_order},
        "corrupt": {name: _tensor_sha256(all_corrupt_logits[head_index[name]]) for name in head_order},
    }

    def head_probs(logits, name):
        return aggregate_probs(logits, [head_index[name]], "average_probabilities")

    # ---- per-student and per-teacher metrics ----
    t_repro_start = time.perf_counter()
    student_payload = []
    student_clean_checks = {}
    student_corrupt_checks = {}
    for meta, meta_loaded in zip(student_members, student_meta_loaded):
        name = meta["name"]
        clean_block = metric_block(head_probs(all_clean_logits, name), truth, non_idx, overlap_count)
        corrupt_block = metric_block(head_probs(all_corrupt_logits, name), truth, non_idx, overlap_count)
        pub = meta["published_metrics"]
        clean_cmp = compare_metrics(clean_block, pub["clean"], len(held), len(non_idx))
        student_clean_checks[name] = clean_cmp
        hist_cs = int(pub["corrupt_seed"])
        if args.corrupt_seed == hist_cs:
            corrupt_cmp = {"applicable": True, "historical_corrupt_seed": hist_cs, "run_corrupt_seed": args.corrupt_seed,
                           **compare_metrics(corrupt_block, pub["corrupt"], len(held), len(non_idx))}
        else:
            corrupt_cmp = {
                "applicable": False, "historical_corrupt_seed": hist_cs, "run_corrupt_seed": args.corrupt_seed,
                "reason": "historical result.json corrupt metrics were computed with corrupt_seed %d; this run uses corrupt_seed %d, so corrupt values are not directly comparable; the matching-seed run covers the historical comparison" % (hist_cs, args.corrupt_seed),
            }
        student_corrupt_checks[name] = corrupt_cmp
        rec = dict(meta_loaded)
        rec.update({
            "clean_logits_sha256": logits_sha["clean"][name], "corrupt_logits_sha256": logits_sha["corrupt"][name],
            "clean_metrics": clean_block, "corrupt_metrics": corrupt_block,
            "clean_accuracy": clean_block["accuracy"], "clean_macro_f1": clean_block["macro_f1"],
            "corrupt_accuracy": corrupt_block["accuracy"], "corrupt_macro_f1": corrupt_block["macro_f1"],
            "clean_vs_published_result_json": clean_cmp,
            "corrupt_vs_published_result_json_historical_seed": corrupt_cmp,
        })
        student_payload.append(rec)
    teacher_payload = []
    teacher_single_blocks = {}
    for meta, meta_loaded in zip(teacher_members, teacher_meta_loaded):
        name = meta["name"]
        clean_block = metric_block(head_probs(all_clean_logits, name), truth, non_idx, overlap_count)
        corrupt_block = metric_block(head_probs(all_corrupt_logits, name), truth, non_idx, overlap_count)
        teacher_single_blocks[name] = {"clean": clean_block, "corrupt": corrupt_block}
        rec = dict(meta_loaded)
        rec.update({
            "clean_logits_sha256": logits_sha["clean"][name], "corrupt_logits_sha256": logits_sha["corrupt"][name],
            "clean_metrics": clean_block, "corrupt_metrics": corrupt_block,
            "clean_accuracy": clean_block["accuracy"], "clean_macro_f1": clean_block["macro_f1"],
            "corrupt_accuracy": corrupt_block["accuracy"], "corrupt_macro_f1": corrupt_block["macro_f1"],
        })
        teacher_payload.append(rec)

    defs = comparison_definitions(student_members, teacher_members)
    teacher_top6_def = next(d for d in defs if d["name"] == "teacher_top6_mean_prob")
    teacher_top6_indices = [head_index[n] for n in teacher_top6_def["members"]]
    teacher_top6_clean_block = metric_block(aggregate_probs(all_clean_logits, teacher_top6_indices, "average_probabilities"), truth, non_idx, overlap_count)
    teacher_top6_corrupt_block = metric_block(aggregate_probs(all_corrupt_logits, teacher_top6_indices, "average_probabilities"), truth, non_idx, overlap_count)

    # ---- reproduction checks vs historical result.json references ----
    pilot_ref = student_manifest.get("pilot_teacher_references", {}).get(str(args.corrupt_seed))
    if not isinstance(pilot_ref, dict):
        raise RuntimeError("missing pilot teacher reference for corrupt seed %d" % args.corrupt_seed)
    teacher_top6_pilot_clean_cmp = compare_metrics(teacher_top6_clean_block, pilot_ref["clean"], len(held), len(non_idx))
    teacher_top6_pilot_corrupt_cmp = compare_metrics(teacher_top6_corrupt_block, pilot_ref["corrupt"], len(held), len(non_idx))
    teacher_top6_cross_checks = {}
    for meta in student_members:
        if int(meta["published_metrics"]["corrupt_seed"]) != args.corrupt_seed:
            continue
        ref = meta.get("published_teacher_top6_metrics")
        if not isinstance(ref, dict):
            raise RuntimeError("missing published teacher_top6_metrics cross reference for " + meta["name"])
        teacher_top6_cross_checks[meta["name"]] = {
            "clean": compare_metrics(teacher_top6_clean_block, ref["clean"], len(held), len(non_idx)),
            "corrupt": compare_metrics(teacher_top6_corrupt_block, ref["corrupt"], len(held), len(non_idx)),
        }
    teacher_single_pilot_checks = {}
    pilot_singles = pilot_ref.get("single_heads", {}) or {}
    if pilot_singles:
        for meta in teacher_members:
            name = meta["name"]
            ref = pilot_singles.get(name)
            if not isinstance(ref, dict):
                continue
            teacher_single_pilot_checks[name] = {
                "used_for_pipeline_pass": False,
                "clean": compare_metrics(teacher_single_blocks[name]["clean"], ref["clean"], len(held), len(non_idx)),
                "corrupt": compare_metrics(teacher_single_blocks[name]["corrupt"], ref["corrupt"], len(held), len(non_idx)),
            }
    # aggregate pass-scope comparisons: 6 student clean + applicable student corrupt + teacher top6 pilot (2) + top6 cross refs
    pass_scope = []
    for name, cmp in student_clean_checks.items():
        pass_scope.append(("student_clean:" + name, cmp))
    for name, cmp in student_corrupt_checks.items():
        if cmp.get("applicable"):
            pass_scope.append(("student_corrupt_historical:" + name, cmp))
    pass_scope.append(("teacher_top6_pilot_clean", teacher_top6_pilot_clean_cmp))
    pass_scope.append(("teacher_top6_pilot_corrupt", teacher_top6_pilot_corrupt_cmp))
    for name, pair in teacher_top6_cross_checks.items():
        pass_scope.append(("teacher_top6_cross_clean:" + name, pair["clean"]))
        pass_scope.append(("teacher_top6_cross_corrupt:" + name, pair["corrupt"]))
    pv_passed = all(cmp["within_tolerance"] for _, cmp in pass_scope)
    pv_strict = all(cmp["strict_1e-9"] for _, cmp in pass_scope)
    pv_max_abs = max([cmp["max_abs_diff"] for _, cmp in pass_scope] or [0.0])
    pv_max_rows = max([(cmp.get("max_accuracy_diff_rows") or 0.0) for _, cmp in pass_scope] or [0.0])
    t_repro_end = time.perf_counter()
    student_corrupt_refs_applicable = [name for name, cmp in student_corrupt_checks.items() if cmp.get("applicable")]
    pipeline_validation = {
        "passed": bool(pv_passed),
        "strict_1e-9_passed": bool(pv_strict),
        "exact_match_count": sum(1 for _, cmp in pass_scope if cmp["strict_1e-9"]),
        "within_tolerance_count": sum(1 for _, cmp in pass_scope if cmp["within_tolerance"]),
        "evaluated_check_count": len(pass_scope),
        "evaluated_student_count": len(student_members),
        "applicable_student_historical_corrupt_check_count": len(student_corrupt_refs_applicable),
        "applicable_student_historical_corrupt_checks": student_corrupt_refs_applicable,
        "max_abs_diff": pv_max_abs,
        "max_accuracy_diff_rows": pv_max_rows,
        "tolerance": {
            "accuracy_diff_rows": ACCURACY_TOLERANCE_ROWS,
            "accuracy_total_abs": ACCURACY_TOLERANCE_ROWS / float(len(held)),
            "non_overlap_abs": ACCURACY_TOLERANCE_ROWS / float(len(non_idx)),
            "macro_f1_abs": MACRO_F1_TOLERANCE,
            "strict_1e-9_also_reported": True,
            "observed_mode": "eval mode for all 6 student and 6 teacher heads (Dropout(0.10) inactive); torch.inference_mode()",
            "published_student_mode": "eval mode with dropouts inactive (student result.json student.eval_mode_before_metrics=true)",
            "feature_pipeline": "same as historical student runs: decode_batch=%d, text_batch=%d, shared clean/corrupt features; teacher top6 pilot reference was produced by the historical teacher eval with family-native text batching" % (args.decode_batch, args.text_batch),
            "reason": "Strict 1e-9 equality is expected for the students because their historical metrics were saved in eval mode with the same batch sizes, but GPU/run-level numeric differences (e.g., Whisper generate transcripts or batching roundoff) may cause tiny deviations. Tolerance-aware pass accepts at most 2/240 accuracy row differences and |delta macro-F1| <= 0.01; strict and tolerance results are reported per check. Teacher single-head comparisons vs the pilot are informational only (family-native batch differences possible) and are excluded from the pass scope.",
        },
        "student_clean_checks": student_clean_checks,
        "student_corrupt_historical_checks": student_corrupt_checks,
        "teacher_top6_pilot_checks": {
            "reference": {"entry_name": pilot_ref.get("entry_name"), "aggregation": pilot_ref.get("aggregation"),
                          "pilot_result_json": pilot_ref.get("pilot_result_json"), "pilot_result_json_sha256": pilot_ref.get("pilot_result_json_sha256"),
                          "corrupt_seed": args.corrupt_seed, "members": pilot_ref.get("members")},
            "clean": teacher_top6_pilot_clean_cmp, "corrupt": teacher_top6_pilot_corrupt_cmp,
        },
        "teacher_top6_student_run_cross_checks": teacher_top6_cross_checks,
        "teacher_single_pilot_checks_informational": teacher_single_pilot_checks,
    }
    print(f"reproduction checks: passed={pv_passed} strict={pv_strict} within={pipeline_validation['within_tolerance_count']}/{len(pass_scope)} max_abs_diff={pv_max_abs:.12g} max_acc_rows={pv_max_rows:.6g}", flush=True)

    # ---- latency measurement (single interleaved round, batch=1, CUDA sync) ----
    probe = dx[:1].contiguous()
    latency_cache = {}
    t_lat_start = time.perf_counter()
    entry_fns = {}
    for d in defs:
        def make_fn(defn):
            idxs = [head_index[n] for n in defn["members"]]
            if defn["aggregation"] == "average_logits_softmax":
                def fn():
                    z = torch.stack([heads[head_order[i]](probe) for i in idxs], dim=0)
                    return z.mean(dim=0).softmax(-1)
                return fn
            def fn():
                z = torch.stack([heads[head_order[i]](probe) for i in idxs], dim=0)
                return z.softmax(-1).mean(dim=0)
            return fn
        entry_fns[d["name"]] = make_fn(d)
    samples = int(args.latency_samples)
    warmup = int(args.latency_warmup)
    with torch.inference_mode():
        for _ in range(warmup):
            for d in defs:
                _ = entry_fns[d["name"]]()
        torch.cuda.synchronize(device)
        times_ns = {d["name"]: [] for d in defs}
        for _round in range(samples):
            for d in defs:
                t0 = time.perf_counter_ns()
                _ = entry_fns[d["name"]]()
                torch.cuda.synchronize(device)
                times_ns[d["name"]].append(time.perf_counter_ns() - t0)
    for d in defs:
        stats = _latency_percentiles(times_ns[d["name"]])
        latency_cache[d["name"]] = {
            **stats,
            "samples": samples, "warmup": warmup, "batch_size": 1, "device": str(device),
            "head_only": True, "includes_aggregation": True, "interleaved_rounds": True,
            "entries_measured_per_round": len(defs), "entry_order": [x["name"] for x in defs],
            "synchronize_after_each_timed_call": True,
            "probe": "first validation clean joint feature row dx[:1].contiguous() (shape [1,1536])",
            "aggregation": d["aggregation"],
            "measurement": "single interleaved timed round: %d warmup calls per entry, then %d rounds cycling through the %d comparison entries; each timed op executes all member head forwards on the batch=1 probe plus the entry aggregation (mean softmax probabilities, or mean logits then softmax), timed with perf_counter_ns and followed by torch.cuda.synchronize; head-only: excludes Whisper ASR encoder, DistilBERT text encoder, Whisper generate/decoding and feature extraction" % (warmup, samples, len(defs)),
            "noise_note": "Per-call CUDA synchronize overhead and GPU clock/state noise remain; interleaving reduces clock drift across entries but still compresses head-count latency scaling. Values are not a deployment latency guarantee.",
        }
    t_lat_end = time.perf_counter()

    # ---- build predeclared comparison entries ----
    student_member_by_name = {m["name"]: m for m in student_members}
    teacher_member_by_name = {m["name"]: m for m in teacher_members}
    all_member_by_name = {**student_member_by_name, **teacher_member_by_name}

    def entry_latency_block(d):
        stats = latency_cache[d["name"]]
        return stats

    entries = []
    for d in defs:
        indices = [head_index[n] for n in d["members"]]
        clean_probs = aggregate_probs(all_clean_logits, indices, d["aggregation"])
        corrupt_probs = aggregate_probs(all_corrupt_logits, indices, d["aggregation"])
        clean_block = metric_block(clean_probs, truth, non_idx, overlap_count)
        corrupt_block = metric_block(corrupt_probs, truth, non_idx, overlap_count)
        lat = entry_latency_block(d)
        bytes_per_head = []
        total_bytes = 0
        total_params = 0
        for n in d["members"]:
            m = all_member_by_name[n]
            b = int(m["bytes"])
            pc = int(m["parameter_count"]) if "parameter_count" in m else EXPECTED_PARAMETER_COUNT
            bytes_per_head.append({"name": n, "bytes": b, "parameter_count": pc})
            total_bytes += b
            total_params += pc
        entry = {
            "name": d["name"], "kind": d["kind"], "role": d["role"],
            "primary": bool(d.get("primary", False)), "predeclared": bool(d["predeclared"]),
            "diagnostic_only": bool(d["diagnostic_only"]),
            "subset_selection_on_validation": bool(d["subset_selection_on_validation"]),
            "members": list(d["members"]), "member_seeds": list(d["member_seeds"]),
            "head_count": int(d["head_count"]), "aggregation": d["aggregation"],
            "aggregation_description": d["aggregation_description"],
            "clean": clean_block, "corrupt": corrupt_block,
            "clean_accuracy": clean_block["accuracy"], "clean_macro_f1": clean_block["macro_f1"],
            "corrupt_accuracy": corrupt_block["accuracy"], "corrupt_macro_f1": corrupt_block["macro_f1"],
            "clean_non_overlap_accuracy": clean_block["non_overlap_accuracy"],
            "corrupt_non_overlap_accuracy": corrupt_block["non_overlap_accuracy"],
            "overlap_forced_abstain_rate": 1.0,
            "selective": {f"{t:.2f}": {"clean": clean_block["selective"][f"{t:.2f}"], "corrupt": corrupt_block["selective"][f"{t:.2f}"]} for t in THRESHOLDS},
            "threshold_grid": {"clean": clean_block["threshold_grid"], "corrupt": corrupt_block["threshold_grid"]},
            "corrupt_seed": args.corrupt_seed,
            "latency": lat,
            "p50_ms_head_only": lat["p50_ms"], "p95_ms_head_only": lat["p95_ms"], "p99_ms_head_only": lat["p99_ms"],
            "bytes_per_head": bytes_per_head,
            "total_checkpoint_bytes": total_bytes,
            "parameter_count": total_params,
            "eval_mode": True, "same_features_as_student": True, "same_eval_corrupt_seed": args.corrupt_seed,
        }
        if d["kind"] == "single_teacher":
            entry["family"] = teacher_member_by_name[d["members"][0]].get("family")
        if d["kind"] == "single_student":
            entry["family"] = "distilled_student"
        entries.append(entry)

    # teacher best single: post-hoc descriptive comparator among the 6 teacher single heads
    teacher_single_entries = [e for e in entries if e["kind"] == "single_teacher"]
    best_teacher = max(teacher_single_entries, key=lambda e: ((e["clean_accuracy"] + e["corrupt_accuracy"]) / 2.0, e["clean_accuracy"], e["corrupt_accuracy"], -int(e["member_seeds"][0])))
    derived = json.loads(json.dumps(best_teacher))
    derived.update({
        "name": "teacher_best_single",
        "kind": "derived_teacher_best_single",
        "role": "teacher_best_single_post_hoc_descriptive",
        "primary": False,
        "predeclared": False,
        "diagnostic_only": True,
        "subset_selection_on_validation": True,
        "selected_member": {"name": best_teacher["members"][0], "seed": int(best_teacher["member_seeds"][0]), "family": best_teacher.get("family"), "source_entry": best_teacher["name"]},
        "selection_rule": "post-hoc descriptive comparator among the 6 teacher single heads on the same validation rows: maximize mean(clean accuracy, corrupt accuracy); tie-break clean accuracy, corrupt accuracy, lower seed; not used for student tuning or the hypothesis assessment",
        "latency_reused_from": best_teacher["name"],
    })
    entries.append(derived)

    # ratios and gap comparators
    entry_by_name = {e["name"]: e for e in entries}
    teacher_top6_entry = entry_by_name["teacher_top6_mean_prob"]
    single_student_entries = [entry_by_name[f"student_single_seed{s}"] for s in EXPECTED_STUDENT_SEEDS]
    single_ref = {
        "definition": "mean across the six single-student entries (seeds 233-238) in this run; each single student has 1 head and 1,196,937 bytes",
        "head_count": 1,
        "total_checkpoint_bytes": EXPECTED_STUDENT_BYTES,
        "p50_ms_head_only": sum(e["p50_ms_head_only"] for e in single_student_entries) / 6.0,
        "p95_ms_head_only": sum(e["p95_ms_head_only"] for e in single_student_entries) / 6.0,
        "p99_ms_head_only": sum(e["p99_ms_head_only"] for e in single_student_entries) / 6.0,
    }
    four_single = [entry_by_name[f"student_single_seed{s}"] for s in (233, 234, 235, 236)]
    four_single_clean_mean = sum(e["clean_accuracy"] for e in four_single) / 4.0
    four_single_corrupt_mean = sum(e["corrupt_accuracy"] for e in four_single) / 4.0
    four_single_clean_f1_mean = sum(e["clean_macro_f1"] for e in four_single) / 4.0
    four_single_corrupt_f1_mean = sum(e["corrupt_macro_f1"] for e in four_single) / 4.0
    for e in entries:
        e["cost_vs_teacher_top6"] = {
            "teacher_top6_total_bytes": teacher_top6_entry["total_checkpoint_bytes"],
            "teacher_top6_head_count": 6,
            "bytes_ratio_entry_over_teacher": e["total_checkpoint_bytes"] / float(teacher_top6_entry["total_checkpoint_bytes"]),
            "bytes_saved_vs_teacher": int(teacher_top6_entry["total_checkpoint_bytes"] - e["total_checkpoint_bytes"]),
            "head_count_ratio_entry_over_teacher": e["head_count"] / 6.0,
            "p50_ms_ratio_entry_over_teacher": e["p50_ms_head_only"] / float(teacher_top6_entry["p50_ms_head_only"]),
            "p95_ms_ratio_entry_over_teacher": e["p95_ms_head_only"] / float(teacher_top6_entry["p95_ms_head_only"]),
            "p99_ms_ratio_entry_over_teacher": e["p99_ms_head_only"] / float(teacher_top6_entry["p99_ms_head_only"]),
            "p50_ms_difference_entry_minus_teacher": e["p50_ms_head_only"] - teacher_top6_entry["p50_ms_head_only"],
            "p95_ms_difference_entry_minus_teacher": e["p95_ms_head_only"] - teacher_top6_entry["p95_ms_head_only"],
            "p99_ms_difference_entry_minus_teacher": e["p99_ms_head_only"] - teacher_top6_entry["p99_ms_head_only"],
        }
        e["cost_vs_single_student"] = {
            "single_student_reference": single_ref,
            "bytes_ratio_entry_over_single_student": e["total_checkpoint_bytes"] / float(single_ref["total_checkpoint_bytes"]),
            "head_count_ratio_entry_over_single_student": e["head_count"] / 1.0,
            "p50_ms_ratio_entry_over_single_student_mean": e["p50_ms_head_only"] / float(single_ref["p50_ms_head_only"]),
            "p95_ms_ratio_entry_over_single_student_mean": e["p95_ms_head_only"] / float(single_ref["p95_ms_head_only"]),
            "p99_ms_ratio_entry_over_single_student_mean": e["p99_ms_head_only"] / float(single_ref["p99_ms_head_only"]),
        }
        e["teacher_top6_minus_entry"] = {
            "clean_accuracy": teacher_top6_entry["clean_accuracy"] - e["clean_accuracy"],
            "clean_macro_f1": teacher_top6_entry["clean_macro_f1"] - e["clean_macro_f1"],
            "corrupt_accuracy": teacher_top6_entry["corrupt_accuracy"] - e["corrupt_accuracy"],
            "corrupt_macro_f1": teacher_top6_entry["corrupt_macro_f1"] - e["corrupt_macro_f1"],
        }
        e["four_student_single_mean_same_run"] = {
            "members": ["student_single_seed233", "student_single_seed234", "student_single_seed235", "student_single_seed236"],
            "clean_accuracy": four_single_clean_mean, "corrupt_accuracy": four_single_corrupt_mean,
            "clean_macro_f1": four_single_clean_f1_mean, "corrupt_macro_f1": four_single_corrupt_f1_mean,
        }
        e["entry_minus_four_student_single_mean_same_run"] = {
            "clean_accuracy": e["clean_accuracy"] - four_single_clean_mean,
            "corrupt_accuracy": e["corrupt_accuracy"] - four_single_corrupt_mean,
        }
        e["quoted_four_student_mean"] = {"clean_accuracy": quoted_four_clean, "corrupt_accuracy": quoted_four_corrupt}
        e["entry_minus_quoted_four_student_mean"] = {
            "clean_accuracy": e["clean_accuracy"] - quoted_four_clean,
            "corrupt_accuracy": e["corrupt_accuracy"] - quoted_four_corrupt,
        }

    primary_entry = entry_by_name[PRIMARY_ENTRY]
    teacher_top6_gap_quoted = {
        "definition": "teacher_top6_minus_entry where positive means entry is below teacher top6 (accuracy gap); gap_vs_quoted_four_mean is teacher top6 minus quoted four-student single mean (.91875 corrupt, .955208 clean).",
        "quoted_four_student_mean": {"clean_accuracy": quoted_four_clean, "corrupt_accuracy": quoted_four_corrupt},
        "teacher_top6_gap_vs_quoted_four_mean": {
            "clean_accuracy": teacher_top6_entry["clean_accuracy"] - quoted_four_clean,
            "corrupt_accuracy": teacher_top6_entry["corrupt_accuracy"] - quoted_four_corrupt,
        },
        "primary_teacher_minus_entry": dict(primary_entry["teacher_top6_minus_entry"]),
        "primary_corrupt_gap_closed_fraction_vs_quoted_gap": (primary_entry["corrupt_accuracy"] - quoted_four_corrupt) / (teacher_top6_entry["corrupt_accuracy"] - quoted_four_corrupt) if (teacher_top6_entry["corrupt_accuracy"] - quoted_four_corrupt) > 1e-12 else None,
    }
    per_run_hypothesis = evaluate_hypothesis(
        primary_entry["clean_accuracy"], primary_entry["corrupt_accuracy"],
        teacher_top6_entry["clean_accuracy"], teacher_top6_entry["corrupt_accuracy"],
        quoted_four_clean, quoted_four_corrupt, four_single_clean_mean, four_single_corrupt_mean,
    )
    per_run_hypothesis["corrupt_seed"] = args.corrupt_seed
    per_run_hypothesis["per_run_only"] = True
    per_run_hypothesis["note"] = "This per-run classification is advisory-comparison only if the predeclared conditions hold for this corrupt seed; the hypothesis requires both corrupt-seed runs 701 and 702, so the combined classification is produced by the aggregate."

    # ---- result payload ----
    contract = {
        "query_or_none_only": True, "partial_status": "defer",
        "stale_status": "abstain", "cancelled_status": "abstain",
        "low_confidence_status": "abstain", "overlap_status": "abstain",
        "stop_mapping": "none", "redirect_mapping": "none",
        "stop_status": "none", "redirect_status": "none",
        "execution_authorized": False, "effect_free": True, "effect_invoked": False,
        "evaluation_only": True, "advisory_only": True,
        "training_performed": False, "new_checkpoints_created": False,
        "checkpoint_or_manifest_modified": False,
    }
    limitations = [
        "All six distilled students share the same teacher top6 ensemble and the same 500-row training split, corruptions and teacher soft labels; their errors are correlated, so ensembling them does not supply independent information and gains are not guaranteed to generalize.",
        "Corruptions are bounded synthetic transcript perturbations (random word deletion, neutral uh substitution, half-prefix truncation, local word repetition), not real microphone or streaming ASR recognition errors.",
        "The same 240-row validation split (194 non-overlap, 46 overlap forced abstain) is reused across all six student heads, all six teacher heads, both corrupt seeds and every comparison; there is no fresh held-out test set and no confidence interval or significance test is claimed.",
        "Head-only latency is a single interleaved round of batch=1, per-call CUDA-synchronized measurements over precomputed shared 1536-d features (20 warmup + 200 timed samples per entry); it includes the entry aggregation and excludes the Whisper ASR encoder, DistilBERT text encoder, Whisper generate/decoding and feature extraction. Per-call synchronize overhead and GPU clock/state noise remain, so latency ratios are empirical for this protocol, not pure FLOP ratios or deployment guarantees.",
        "This is a predeclared evaluation-only advisory comparison; no training was performed, no new checkpoint was created, and no checkpoint or manifest was modified. It does not authorize execution or deployment and is effect-free.",
        "The primary comparison students4_233_236_mean_prob uses the fixed same-protocol variants=3 seeds 233-236 (4 heads, 4,787,748 bytes). students2/3 and students6 are cumulative exploratory comparators (seed order 233..), and students6 includes the variants=5 seeds 237/238 as a secondary exploratory comparator; no 2^N subset search or cherry-picking was performed.",
        "teacher_best_single is selected post-hoc among the six teacher single heads on the same validation rows by mean clean/corrupt accuracy (tie-break clean accuracy, corrupt accuracy, lower seed); it is descriptive only and is not used for the hypothesis or for tuning.",
        "The advisory-comparison classification is a transparent predeclared check on reused validation rows, not a deployment permission, causal claim, or production-robustness guarantee; if either corrupt-seed run fails any condition, the classification is diagnostic.",
        "Historical student clean/corrupt metrics and teacher top6 pilot/student-run references are quoted from pre-existing local result.json files identified by SHA-256; the evaluator reports strict 1e-9 and tolerance-aware (<=2/240 accuracy rows, |delta macro-F1|<=0.01) reproduction checks per run, and does not hide differences.",
        "Thresholds 0.70/0.85 selective coverage/accuracy are evaluated over the 194 non-overlap rows and are fixed descriptive values; the 46 overlap rows are forced abstain (overlap_forced_abstain_rate=1.0). No threshold optimization was performed.",
        "The teacher top6 comparator is the same-run same-feature average-probability ensemble of the six calibrated 192-hidden teacher heads (7,182,774 bytes); the teacher single-head pilot comparisons are informational because the historical pilot used family-native text batching.",
        "Two corrupt seeds (701 on gpuhub-a, 702 on gpuhub-b) were evaluated; each seed is a single GPU run and no run-to-run latency or accuracy error bars are claimed beyond the reported latency sample percentiles.",
    ]
    timing = {
        "feature_extraction_seconds": t_feat_end - t_feat_start,
        "audio_encode_seconds": t_audio, "clean_text_encode_seconds": t_clean_text, "corrupt_text_encode_seconds": t_corrupt_text,
        "logits_inference_seconds": t_infer_end - t_infer_start,
        "reproduction_checks_seconds": t_repro_end - t_repro_start,
        "latency_measurement_seconds": t_lat_end - t_lat_start,
        "wall_seconds_total": time.perf_counter() - started,
    }
    device_info = {
        "device": str(device), "torch_version": torch.__version__,
        "torch_cuda_version": torch.version.cuda,
        "cuda_available": bool(torch.cuda.is_available()),
        "cuda_device_count": int(torch.cuda.device_count()) if torch.cuda.is_available() else 0,
        "cuda_device_name": torch.cuda.get_device_name(device) if device.type == "cuda" and torch.cuda.is_available() else None,
    }
    transcript_hashes = {
        "clean": [sha256_text(t) for t in transcripts],
        "corrupt": [sha256_text(t) for t in corrupted_transcripts],
        "dev_clean_joined_sha256": sha256_text("\n".join(transcripts)),
        "dev_corrupt_joined_sha256": sha256_text("\n".join(corrupted_transcripts)),
    }
    payload = {
        "schema": SCHEMA,
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley",
        "license": "CC BY 4.0",
        "purpose": "evaluation-only predeclared SLUE-HVB distilled-student seed-ensemble comparison; no training; no new checkpoints; advisory only",
        "audio_model": args.audio_model, "text_model": args.text_model,
        "device": device_info,
        "corrupt_seed": args.corrupt_seed,
        "classes": CLASSES,
        "rows_total": len(rows), "train_rows": len(train), "dev_rows": len(held),
        "non_overlap_rows": len(non_idx), "overlap_rows": overlap_count,
        "feature_dim": 1536,
        "feature_pipeline": {
            "audio": "WhisperFeatureExtractor(padding=max_length, truncation=True, max_length=480000, return_attention_mask=True); WhisperForConditionalGeneration.generate(max_new_tokens=64, language=english, task=transcribe); batch_decode(skip_special_tokens=True); asr.model.encoder(feats).last_hidden_state.mean(1).float()",
            "text": "AutoTokenizer(text_model); DistilBERT last_hidden_state attention-mask weighted mean pooling; max_length=128; text batch size=%d" % args.text_batch,
            "head": "LayerNorm(1536) -> Linear(1536,192) -> GELU -> Dropout(0.10) -> Linear(192,2), eval mode (all 6 students and all 6 teachers)",
            "joint": "[audio(768), text(768)] concatenation",
            "decode_batch": int(args.decode_batch), "text_batch": int(args.text_batch),
            "decoder_transcripts": "Whisper generate offline in batches, not streaming",
            "encoders_frozen": True,
            "shared_features": "one clean [240,1536] and one corrupt [240,1536] float32 feature tensor computed once and reused unchanged for all 12 heads; no per-model feature extraction",
        },
        "corruption": {
            "rng": "random.Random(corrupt_seed + 991)", "corrupt_seed": args.corrupt_seed, "kind_rule": "i % 4 by validation row order",
            "kinds": ["0=bounded random word deletion", "1=replace one word with uh", "2=half prefix", "3=local word repetition"],
            "one_word_rule": "append noise when kind%2 else unchanged",
            "eval_text_source": "Whisper-generated validation transcripts, same rows and order as historical student/teacher runs",
        },
        "shared_features": {
            "same_clean_and_corrupt_feature_tensors_used_for_all_models": True,
            "model_count": 12, "student_count": 6, "teacher_count": 6,
            "rows": len(held), "feature_dim": 1536, "feature_dtype": "float32",
            "clean_feature_sha256": clean_feature_sha, "corrupt_feature_sha256": corrupt_feature_sha,
            "feature_sha256_definition": "SHA-256 over float32 little-endian bytes of the CPU contiguous [240,1536] feature tensor",
            "logits_sha256_definition": "SHA-256 over float32 bytes of each head logits tensor derived from those shared feature tensors",
            "logits_sha256": logits_sha,
        },
        "audio_integrity": {**audio_integrity, "unique_audio_files": len({r["audio_path"] for r in held}), "scope": "validation rows only (240 wavs uploaded for this evaluation; train wavs not needed)"},
        "transcript_sha256": transcript_hashes,
        "asr_empty_rows": sum(not x.strip() for x in transcripts),
        "students": student_payload,
        "teachers": teacher_payload,
        "teacher_top6_same_run": {
            "name": "teacher_top6_mean_prob", "aggregation": "average_probabilities", "head_count": 6,
            "member_names": [m["name"] for m in teacher_members], "member_seeds": [int(m["seed"]) for m in teacher_members],
            "clean": teacher_top6_clean_block, "corrupt": teacher_top6_corrupt_block,
            "clean_accuracy": teacher_top6_clean_block["accuracy"], "clean_macro_f1": teacher_top6_clean_block["macro_f1"],
            "corrupt_accuracy": teacher_top6_corrupt_block["accuracy"], "corrupt_macro_f1": teacher_top6_corrupt_block["macro_f1"],
            "total_checkpoint_bytes": sum(int(m["bytes"]) for m in teacher_members),
            "parameter_count": sum(int(EXPECTED_PARAMETER_COUNT) for _ in teacher_members),
            "eval_mode": True, "same_features_as_student": True, "same_eval_corrupt_seed": args.corrupt_seed,
        },
        "pipeline_validation": pipeline_validation,
        "predeclared_comparisons": entries,
        "teacher_best_single": derived,
        "teacher_top6_gap_quoted": teacher_top6_gap_quoted,
        "per_run_hypothesis": per_run_hypothesis,
        "latency_measurement": {
            "protocol": "single interleaved timed round; %d warmup calls and %d timed samples per entry; batch_size=1; torch.cuda.synchronize after every timed op; CUDA device %s" % (warmup, samples, str(device)),
            "measured_entries": [d["name"] for d in defs],
            "measured_entry_count": len(defs),
            "derived_entries_with_reused_latency": ["teacher_best_single"],
            "head_only": True, "includes_aggregation": True, "excludes": ["Whisper ASR encoder", "DistilBERT text encoder", "Whisper generate/decoding", "feature extraction"],
            "noise_note": "Per-call CUDA synchronize overhead and GPU clock/state noise remain; interleaving reduces cross-entry clock drift but compresses head-count scaling; not a deployment latency guarantee.",
        },
        "contract": contract,
        "limitations": limitations,
        "timing": timing,
        "data_sha256": data_sha,
        "student_manifest_sha256": student_manifest_sha,
        "teacher_manifest_sha256": teacher_manifest_sha,
        "checkpoints_written": False,
        "new_checkpoints_created": False,
        "manifest_files_modified": False,
        "training_performed": False,
        "evaluation_only": True,
        "asr_empty_rows_note": "empty ASR transcripts on validation rows; same definition as historical runs",
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    summary = {
        "schema": SCHEMA, "out": str(args.out), "corrupt_seed": args.corrupt_seed,
        "pipeline_validation_passed": bool(pv_passed), "pipeline_validation_strict_1e-9_passed": bool(pv_strict),
        "within_tolerance_count": pipeline_validation["within_tolerance_count"], "evaluated_check_count": len(pass_scope),
        "max_abs_diff": pv_max_abs, "max_accuracy_diff_rows": pv_max_rows,
        "primary": {"name": PRIMARY_ENTRY, "clean_accuracy": primary_entry["clean_accuracy"], "corrupt_accuracy": primary_entry["corrupt_accuracy"],
                    "clean_macro_f1": primary_entry["clean_macro_f1"], "corrupt_macro_f1": primary_entry["corrupt_macro_f1"],
                    "head_count": primary_entry["head_count"], "total_checkpoint_bytes": primary_entry["total_checkpoint_bytes"],
                    "p50_ms_head_only": primary_entry["p50_ms_head_only"], "p95_ms_head_only": primary_entry["p95_ms_head_only"], "p99_ms_head_only": primary_entry["p99_ms_head_only"],
                    "clean_selective_0.70": primary_entry["selective"]["0.70"]["clean"], "corrupt_selective_0.70": primary_entry["selective"]["0.70"]["corrupt"],
                    "clean_selective_0.85": primary_entry["selective"]["0.85"]["clean"], "corrupt_selective_0.85": primary_entry["selective"]["0.85"]["corrupt"]},
        "teacher_top6": {"name": "teacher_top6_mean_prob", "clean_accuracy": teacher_top6_entry["clean_accuracy"], "corrupt_accuracy": teacher_top6_entry["corrupt_accuracy"],
                         "clean_macro_f1": teacher_top6_entry["clean_macro_f1"], "corrupt_macro_f1": teacher_top6_entry["corrupt_macro_f1"],
                         "head_count": 6, "total_checkpoint_bytes": teacher_top6_entry["total_checkpoint_bytes"],
                         "p50_ms_head_only": teacher_top6_entry["p50_ms_head_only"], "p95_ms_head_only": teacher_top6_entry["p95_ms_head_only"], "p99_ms_head_only": teacher_top6_entry["p99_ms_head_only"]},
        "teacher_best_single": {"name": derived["selected_member"]["name"], "seed": derived["selected_member"]["seed"],
                                "clean_accuracy": derived["clean_accuracy"], "corrupt_accuracy": derived["corrupt_accuracy"]},
        "per_run_hypothesis": {"passed": per_run_hypothesis["passed"], "classification": per_run_hypothesis["classification"],
                               "half_gap_target": per_run_hypothesis["condition_a_corrupt_gap_at_least_half_closed"]["half_gap_target_corrupt_accuracy"],
                               "teacher_clean_floor": per_run_hypothesis["condition_b_clean_accuracy_preserved"]["teacher_clean_floor"],
                               "corrupt_gap_closed_fraction": per_run_hypothesis["condition_a_corrupt_gap_at_least_half_closed"]["fraction_of_gap_closed"]},
        "shared_features": {"clean_feature_sha256": clean_feature_sha, "corrupt_feature_sha256": corrupt_feature_sha},
        "comparisons": [{"name": e["name"], "head_count": e["head_count"], "total_checkpoint_bytes": e["total_checkpoint_bytes"], "aggregation": e["aggregation"],
                         "clean_accuracy": e["clean_accuracy"], "corrupt_accuracy": e["corrupt_accuracy"], "clean_macro_f1": e["clean_macro_f1"], "corrupt_macro_f1": e["corrupt_macro_f1"],
                         "clean_non_overlap_accuracy": e["clean_non_overlap_accuracy"], "corrupt_non_overlap_accuracy": e["corrupt_non_overlap_accuracy"],
                         "p50_ms_head_only": e["p50_ms_head_only"], "p95_ms_head_only": e["p95_ms_head_only"], "p99_ms_head_only": e["p99_ms_head_only"]} for e in entries],
        "wall_seconds_total": timing["wall_seconds_total"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True), flush=True)
    if not pv_passed:
        print("pipeline validation FAILED: reproduction differs from published result.json / pilot references beyond row/numeric tolerance", file=sys.stderr, flush=True)
        raise SystemExit(3)


if __name__ == "__main__":
    main()
