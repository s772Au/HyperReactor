"""Offline calibrated SLUE-HVB ASR-head ensemble evaluation (advisory only)."""
from __future__ import annotations
import argparse
import hashlib
import itertools
import json
import math
import random
import re
import sys
import time
import wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES = ["none", "query"]
SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-eval/1"
THRESHOLDS = [0.70, 0.85]
GRID = [0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.90]
TOP6_FAMILIES = ["retry3", "consistency", "weight2"]
TEXT_BATCH_OVERRIDES = {"consistency": 128, "weight2": 128}
ACCURACY_TOLERANCE_ROWS = 2
MACRO_F1_TOLERANCE = 0.01
AGGREGATIONS = [
    ("average_logits_softmax", "average logits -> softmax"),
    ("average_probabilities", "average probabilities"),
]
EXPECTED_SHAPES = {
    "0.weight": (1536,), "0.bias": (1536,),
    "1.weight": (192, 1536), "1.bias": (192,),
    "4.weight": (2, 192), "4.bias": (2,),
}

def read_wav(path: Path):
    with wave.open(str(path), "rb") as f:
        if f.getnchannels() != 1 or f.getframerate() != 16000 or f.getsampwidth() != 2:
            raise ValueError(f"unsupported wav {path}")
        return torch.frombuffer(f.readframes(f.getnframes()), dtype=torch.int16).clone().float() / 32768.0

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

def corrupt(text: str, rng: random.Random, kind: int) -> str:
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

def metric_block(probs, truth, non_idx, overlap_count):
    arr = probs.detach().float().cpu()
    pred_idx = arr.argmax(-1).tolist()
    conf = arr.max(-1).values.tolist()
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

def aggregate_probs(logits, indices, aggregation):
    z = logits[indices]
    if aggregation == "average_logits_softmax":
        return z.mean(dim=0).softmax(-1)
    if aggregation == "average_probabilities":
        return z.softmax(-1).mean(dim=0)
    raise ValueError(f"unknown aggregation {aggregation}")

def native_text_batch(family, decode_batch):
    return int(TEXT_BATCH_OVERRIDES.get(family, decode_batch))

def published_values(payload):
    metrics = payload.get("metrics", {})
    if "clean_accuracy" in metrics and "clean_macro_f1" in metrics:
        return float(metrics["clean_accuracy"]), float(metrics["clean_macro_f1"]), {"accuracy": "clean_accuracy", "macro_f1": "clean_macro_f1"}
    if "all_accuracy" in metrics and "all_macro_f1" in metrics:
        return float(metrics["all_accuracy"]), float(metrics["all_macro_f1"]), {"accuracy": "all_accuracy", "macro_f1": "all_macro_f1"}
    raise RuntimeError("no published clean accuracy/macro-F1 in result.json")

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--audio-model", required=True)
    ap.add_argument("--text-model", required=True)
    ap.add_argument("--audio-root", required=True)
    ap.add_argument("--jsonl", required=True)
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--device", default="cuda:0")
    ap.add_argument("--seed", type=int, default=701)
    ap.add_argument("--decode-batch", type=int, default=8)
    args = ap.parse_args()
    device = torch.device(args.device)
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    started = time.perf_counter()

    raw = Path(args.jsonl).read_bytes()
    rows = [json.loads(x) for x in raw.decode().splitlines() if x.strip()]
    train = [r for r in rows if r["split"] == "train"]
    held = [r for r in rows if r["split"] == "validation"]
    truth = [r["query_label"] for r in held]
    non_idx = [i for i, r in enumerate(held) if not r["overlap"]]
    overlap_count = len(held) - len(non_idx)
    manifest = json.loads(Path(args.manifest).read_text())
    manifest_skipped = list(manifest.get("skipped", []))

    heads = []
    members_meta = []
    skipped_members = []
    for meta in manifest.get("members", []):
        name = meta["name"]
        ckpt_path = Path(meta["checkpoint_path"])
        if not ckpt_path.is_absolute():
            ckpt_path = Path.cwd() / ckpt_path
        actual_bytes = ckpt_path.stat().st_size
        data = ckpt_path.read_bytes()
        actual_sha = hashlib.sha256(data).hexdigest()
        expected_sha = meta.get("checkpoint_sha256")
        if actual_sha != expected_sha:
            raise RuntimeError(f"checkpoint_sha256 mismatch for {name}: {actual_sha} != {expected_sha}")
        expected_bytes = int(meta.get("bytes", actual_bytes))
        if actual_bytes != expected_bytes:
            raise RuntimeError(f"checkpoint bytes mismatch for {name}: {actual_bytes} != {expected_bytes}")
        loaded = torch.load(str(ckpt_path), map_location="cpu", weights_only=False)
        state = loaded.get("state_dict") if isinstance(loaded, dict) else None
        if not isinstance(state, dict) or set(state.keys()) != set(EXPECTED_SHAPES.keys()):
            reason = "incompatible state_dict keys/schema"
            skipped_members.append({"name": name, "seed": meta.get("seed"), "checkpoint_sha256": actual_sha, "reason": reason})
            continue
        shape_bad = [k for k, shape in EXPECTED_SHAPES.items() if tuple(state[k].shape) != shape]
        if shape_bad:
            reason = "incompatible state_dict shapes: " + ",".join(f"{k}={tuple(state[k].shape)}" for k in shape_bad)
            skipped_members.append({"name": name, "seed": meta.get("seed"), "checkpoint_sha256": actual_sha, "reason": reason})
            continue
        schema = loaded.get("schema") or meta.get("schema")
        if loaded.get("classes") is not None and list(loaded.get("classes")) != CLASSES:
            skipped_members.append({"name": name, "seed": meta.get("seed"), "checkpoint_sha256": actual_sha, "reason": "incompatible classes"})
            continue
        # Published result provenance and clean-accuracy/F1 reference.
        rj = meta.get("result_json_path")
        if rj:
            rjp = Path(rj)
            if not rjp.is_absolute():
                rjp = Path.cwd() / rjp
            published_payload = json.loads(rjp.read_text())
            result_json_sha = hashlib.sha256(rjp.read_bytes()).hexdigest()
        else:
            published_payload = None
            result_json_sha = None
        if published_payload is not None:
            if int(published_payload.get("seed", -1)) != int(meta["seed"]):
                raise RuntimeError(f"published seed mismatch for {name}")
            pub_sha = published_payload.get("checkpoint_sha256")
            if pub_sha is not None and pub_sha != actual_sha:
                raise RuntimeError(f"published checkpoint_sha256 mismatch for {name}")
            p_acc, p_f1, pub_keys = published_values(published_payload)
        else:
            p_acc = float(meta["published_clean_accuracy"]); p_f1 = float(meta["published_clean_macro_f1"])
            pub_keys = meta.get("published_metric_keys", {})
        head = nn.Sequential(nn.LayerNorm(1536), nn.Linear(1536, 192), nn.GELU(), nn.Dropout(0.10), nn.Linear(192, 2)).to(device).eval()
        head.load_state_dict(state, strict=True)
        for p in head.parameters():
            p.requires_grad_(False)
        heads.append(head)
        members_meta.append({**meta, "checkpoint_sha256": actual_sha, "bytes": actual_bytes, "schema": schema, "parameter_count": int(sum(v.numel() for v in state.values() if torch.is_tensor(v))), "published_accuracy": p_acc, "published_macro_f1": p_f1, "published_metric_keys": pub_keys, "published_result_json_sha256": result_json_sha})
    if not heads:
        raise RuntimeError("no compatible checkpoints")
    print(f"loaded {len(heads)} compatible calibration heads; skipped={len(manifest_skipped) + len(skipped_members)}", flush=True)

    extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True)
    processor = WhisperProcessor.from_pretrained(args.audio_model, local_files_only=True)
    asr = WhisperForConditionalGeneration.from_pretrained(args.audio_model, local_files_only=True).to(device).eval()
    tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True)
    textenc = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for enc in (asr, textenc):
        for p in enc.parameters():
            p.requires_grad_(False)

    def encode_audio(items):
        texts, audio_vecs = [], []
        with torch.inference_mode():
            for st in range(0, len(items), args.decode_batch):
                group = items[st:st + args.decode_batch]
                waves = [read_wav(Path(args.audio_root) / r["audio_path"]) for r in group]
                batch = extractor([w.numpy() for w in waves], sampling_rate=16000, return_tensors="pt", padding="max_length", truncation=True, max_length=480000, return_attention_mask=True)
                feats = batch.input_features.to(device)
                attn = batch.get("attention_mask")
                attn = attn.to(device) if attn is not None else None
                ids = asr.generate(feats, attention_mask=attn, max_new_tokens=64, language="english", task="transcribe")
                texts.extend(processor.batch_decode(ids, skip_special_tokens=True))
                audio_vecs.append(asr.model.encoder(feats).last_hidden_state.mean(1).float())
        return texts, torch.cat(audio_vecs)

    def encode_text(texts, text_batch):
        out = []
        with torch.inference_mode():
            for st in range(0, len(texts), text_batch):
                ti = tokenizer(texts[st:st + text_batch], padding=True, truncation=True, max_length=128, return_tensors="pt")
                ti = {k: v.to(device) for k, v in ti.items()}
                th = textenc(**ti).last_hidden_state
                mask = ti["attention_mask"].unsqueeze(-1).float()
                out.append(((th * mask).sum(1) / mask.sum(1).clamp_min(1)).float())
        return torch.cat(out)

    transcripts, audio_vec = encode_audio(held)
    native_text_batches = sorted({native_text_batch(meta.get("family"), args.decode_batch) for meta in members_meta})
    clean_text_by_batch = {bs: encode_text(transcripts, bs) for bs in native_text_batches}
    rng = random.Random(args.seed + 991)
    corrupted_transcripts = [corrupt(t, rng, i % 4) for i, t in enumerate(transcripts)]
    corrupt_text_by_batch = {bs: encode_text(corrupted_transcripts, bs) for bs in native_text_batches}
    dx_by_batch = {bs: torch.cat([audio_vec, clean_text_by_batch[bs]], 1) for bs in native_text_batches}
    cx_by_batch = {bs: torch.cat([audio_vec, corrupt_text_by_batch[bs]], 1) for bs in native_text_batches}
    for bs in native_text_batches:
        if dx_by_batch[bs].shape[-1] != 1536:
            raise RuntimeError(f"unexpected fusion feature dimension {dx_by_batch[bs].shape[-1]}")
        if dx_by_batch[bs].shape[0] != len(held) or cx_by_batch[bs].shape[0] != len(held):
            raise RuntimeError("feature row count mismatch")
    print(f"features ready: rows={len(held)} non_overlap={len(non_idx)} dim=1536 native_text_batches={native_text_batches}", flush=True)

    with torch.inference_mode():
        clean_logits = torch.stack([head(dx_by_batch[native_text_batch(meta.get("family"), args.decode_batch)]) for head, meta in zip(heads, members_meta)], dim=0)
        corrupt_logits = torch.stack([head(cx_by_batch[native_text_batch(meta.get("family"), args.decode_batch)]) for head, meta in zip(heads, members_meta)], dim=0)

    members_payload = []
    for i, meta in enumerate(members_meta):
        clean_probs = aggregate_probs(clean_logits, [i], "average_logits_softmax")
        corrupt_probs = aggregate_probs(corrupt_logits, [i], "average_logits_softmax")
        members_payload.append({
            "name": meta["name"],
            "seed": int(meta["seed"]),
            "family": meta.get("family"),
            "checkpoint_sha256": meta["checkpoint_sha256"],
            "bytes": int(meta["bytes"]),
            "schema": meta["schema"],
            "parameter_count": meta["parameter_count"],
            "clean_metrics": metric_block(clean_probs, truth, non_idx, overlap_count),
            "corrupt_metrics": metric_block(corrupt_probs, truth, non_idx, overlap_count),
            "published_clean_accuracy": meta["published_accuracy"],
            "published_clean_macro_f1": meta["published_macro_f1"],
            "published_metric_keys": meta["published_metric_keys"],
            "published_result_json_sha256": meta.get("published_result_json_sha256"),
        })

    pv_members = []
    accuracy_tol = ACCURACY_TOLERANCE_ROWS / len(held)
    for member in members_payload:
        obs_acc = member["clean_metrics"]["accuracy"]
        obs_f1 = member["clean_metrics"]["macro_f1"]
        d_acc = abs(obs_acc - member["published_clean_accuracy"])
        d_f1 = abs(obs_f1 - member["published_clean_macro_f1"])
        acc_rows = d_acc * len(held)
        within_tol = bool(d_acc <= accuracy_tol + 1e-12 and d_f1 <= MACRO_F1_TOLERANCE)
        pv_members.append({
            "name": member["name"],
            "seed": member["seed"],
            "published": {"accuracy": member["published_clean_accuracy"], "macro_f1": member["published_clean_macro_f1"], "metric_keys": member["published_metric_keys"]},
            "observed": {"accuracy": obs_acc, "macro_f1": obs_f1},
            "abs_diff": {"accuracy": d_acc, "macro_f1": d_f1},
            "accuracy_diff_rows": acc_rows,
            "within_1e-9": bool(d_acc <= 1e-9 and d_f1 <= 1e-9),
            "within_tolerance": within_tol,
        })
    strict_passed = all(x["within_1e-9"] for x in pv_members)
    pv_passed = all(x["within_tolerance"] for x in pv_members)
    pipeline_validation = {
        "passed": pv_passed,
        "strict_1e-9_passed": strict_passed,
        "exact_match_count": sum(1 for x in pv_members if x["within_1e-9"]),
        "within_tolerance_count": sum(1 for x in pv_members if x["within_tolerance"]),
        "evaluated_member_count": len(pv_members),
        "tolerance": {
            "accuracy_diff_rows": ACCURACY_TOLERANCE_ROWS,
            "accuracy_abs": accuracy_tol,
            "macro_f1_abs": MACRO_F1_TOLERANCE,
            "strict_1e-9_also_reported": True,
            "published_mode": "train mode / Dropout(0.10) active",
            "observed_mode": "eval mode",
            "reason": "The historical calibrated_small/stability/consistency/weight2 training scripts evaluated and saved published metrics without calling head.eval(); nn.Dropout(0.10) was therefore active and stochastic during published metric computation. This evaluator uses deterministic eval-mode deployment heads and family-native text batching, so bitwise 1e-9 equality is not expected. Differences are reported per member and accepted only within row/numeric tolerance.",
            "note": "Tolerance-aware reproduction check accepts at most 2/240 row-level accuracy differences and |delta macro-F1| <= 0.01; strict 1e-9 equality is recorded per member for transparency but is not required to pass.",
        },
        "evaluated_members": len(pv_members),
        "members": pv_members,
        "max_abs_diff": max([max(x["abs_diff"]["accuracy"], x["abs_diff"]["macro_f1"]) for x in pv_members] or [0.0]),
        "max_accuracy_diff_rows": max([x["accuracy_diff_rows"] for x in pv_members] or [0.0]),
    }

    name_to_index = {meta["name"]: i for i, meta in enumerate(members_meta)}
    names = list(name_to_index.keys())
    family_names = {fam: [n for n in names if members_meta[name_to_index[n]].get("family") == fam] for fam in TOP6_FAMILIES}
    top6_names = [n for fam in TOP6_FAMILIES for n in family_names[fam]]
    if len(top6_names) != 6:
        raise RuntimeError(f"top6 requires 6 compatible heads, got {len(top6_names)}")

    predeclared = []
    for name in names:
        predeclared.append({"name": f"single_{name}", "kind": "single_head", "family": members_meta[name_to_index[name]].get("family"), "members": [name], "predeclared": True, "diagnostic_only": False, "subset_selection_on_validation": False})
    for fam in TOP6_FAMILIES:
        predeclared.append({"name": f"family_pair_mean_{fam}", "kind": "family_pair_mean", "family": fam, "members": family_names[fam], "predeclared": True, "diagnostic_only": False, "subset_selection_on_validation": False})
    predeclared.append({"name": "top6_three_family_mean", "kind": "top6_three_family_mean", "family": "retry3+consistency+weight2", "members": top6_names, "predeclared": True, "diagnostic_only": False, "subset_selection_on_validation": False})
    cross_specs = [
        ("retry3_consistency", ["retry3", "consistency"]),
        ("consistency_weight2", ["consistency", "weight2"]),
        ("retry3_weight2", ["retry3", "weight2"]),
    ]
    for label, fams in cross_specs:
        predeclared.append({"name": f"top6_cross_{label}", "kind": "top6_cross_combination", "family": "+".join(fams), "members": [n for fam in fams for n in family_names[fam]], "predeclared": True, "diagnostic_only": False, "subset_selection_on_validation": False})
    predeclared.append({"name": "all14_mean", "kind": "all_members_mean", "family": "all", "members": names, "predeclared": True, "diagnostic_only": False, "subset_selection_on_validation": False})

    diagnostics = []
    for r in range(1, len(top6_names) + 1):
        for combo in itertools.combinations(top6_names, r):
            diagnostics.append({"name": "diag_top6_" + "_".join(combo), "kind": "top6_subset_diagnostic", "family": "top6", "members": list(combo), "predeclared": False, "diagnostic_only": True, "subset_selection_on_validation": True})
    if len(diagnostics) != 63:
        raise RuntimeError(f"expected 63 top6 diagnostic subsets, got {len(diagnostics)}")

    latency_cache = {}
    probe = dx_by_batch[native_text_batch(members_meta[0].get("family"), args.decode_batch)][:1]
    def measure_latency(indices, aggregation):
        key = (tuple(indices), aggregation)
        if key in latency_cache:
            return latency_cache[key]
        def once():
            z = torch.stack([head(probe) for head in [heads[i] for i in indices]], dim=0)
            if aggregation == "average_logits_softmax":
                return z.mean(dim=0).softmax(-1)
            return z.softmax(-1).mean(dim=0)
        with torch.inference_mode():
            for _ in range(20):
                _ = once()
            if device.type == "cuda":
                torch.cuda.synchronize(device)
            times = []
            for _ in range(200):
                t0 = time.perf_counter_ns()
                _ = once()
                if device.type == "cuda":
                    torch.cuda.synchronize(device)
                times.append(time.perf_counter_ns() - t0)
        times.sort()
        def pct(p):
            return times[max(0, math.ceil(p / 100.0 * len(times)) - 1)] / 1e6
        result = {
            "p50_ms": pct(50), "p95_ms": pct(95), "p99_ms": pct(99),
            "samples": 200, "warmup": 20, "batch_size": 1, "device": str(device),
            "aggregation": aggregation, "head_only": True,
            "measurement": "perf_counter_ns around head forward(s)+aggregation with CUDA synchronize; excludes ASR/text encoders",
        }
        latency_cache[key] = result
        return result

    def make_entry(defn, aggregation):
        indices = [name_to_index[n] for n in defn["members"]]
        clean_probs = aggregate_probs(clean_logits, indices, aggregation)
        corrupt_probs = aggregate_probs(corrupt_logits, indices, aggregation)
        lat = measure_latency(indices, aggregation)
        return {
            "name": defn["name"],
            "kind": defn["kind"],
            "family": defn.get("family"),
            "predeclared": defn["predeclared"],
            "diagnostic_only": defn["diagnostic_only"],
            "subset_selection_on_validation": defn["subset_selection_on_validation"],
            "members": list(defn["members"]),
            "member_seeds": [int(members_meta[name_to_index[n]]["seed"]) for n in defn["members"]],
            "head_count": len(indices),
            "aggregation": aggregation,
            "aggregation_description": dict(AGGREGATIONS)[aggregation],
            "clean": metric_block(clean_probs, truth, non_idx, overlap_count),
            "corrupt": metric_block(corrupt_probs, truth, non_idx, overlap_count),
            "corrupt_seed": args.seed,
            "p50_ms_head_only": lat["p50_ms"],
            "p95_ms_head_only": lat["p95_ms"],
            "p99_ms_head_only": lat["p99_ms"],
            "latency": lat,
            "bytes_per_head": [{"name": n, "bytes": int(members_meta[name_to_index[n]]["bytes"]), "parameter_count": members_meta[name_to_index[n]]["parameter_count"]} for n in defn["members"]],
            "total_checkpoint_bytes": int(sum(members_meta[name_to_index[n]]["bytes"] for n in defn["members"])),
        }

    ensembles = []
    for defn in predeclared:
        for agg, _ in AGGREGATIONS:
            ensembles.append(make_entry(defn, agg))
    n_predeclared_entries = len(ensembles)
    for defn in diagnostics:
        for agg, _ in AGGREGATIONS:
            ensembles.append(make_entry(defn, agg))
    print(f"ensembles evaluated: {len(ensembles)} entries ({len(predeclared)} predeclared definitions, {len(diagnostics)} diagnostic subsets x 2 aggregations)", flush=True)

    limitations = [
        "Same 240-row validation split is reused across all 14 heads and all ensemble/subset diagnostics; no fresh held-out test set was collected.",
        "Small sample: 240 validation rows total (194 non-overlap, 46 overlap); accuracy/F1 estimates carry wide uncertainty.",
        "Corruptions are synthetic transcript perturbations (bounded deletion, neutral uh substitution, half prefix, local repetition), not real microphone or streaming ASR errors.",
        "No new training was performed and no default candidate/model was changed; outputs are offline, advisory evaluation only.",
        "The 63 top-6 non-empty subset ensembles use subset selection on validation and are diagnostic only; they are not predeclared deployment candidates.",
        "Historical head result.json files were emitted by training scripts that did not call head.eval() (dropout active) and used different native text batch sizes (calibrated-small: decode_batch=8; consistency/weight2: 128); this evaluation uses eval-mode deployment heads with family-native text batching. Pipeline validation records both strict 1e-9 and tolerance-aware comparisons (<=2/240 accuracy rows, |delta macro-F1|<=0.01).",
    ]
    contract = {
        "query_or_none_only": True,
        "partial_status": "defer",
        "stale_status": "abstain",
        "cancelled_status": "abstain",
        "low_confidence_status": "abstain",
        "overlap_status": "abstain",
        "execution_authorized": False,
        "effect_free": True,
        "effect_invoked": False,
    }
    payload = {
        "schema": SCHEMA,
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley",
        "license": "CC BY 4.0",
        "audio_model": args.audio_model,
        "text_model": args.text_model,
        "device": str(device),
        "corrupt_seed": args.seed,
        "rows_total": len(rows),
        "train_rows": len(train),
        "dev_rows": len(held),
        "non_overlap_rows": len(non_idx),
        "overlap_rows": overlap_count,
        "classes": CLASSES,
        "feature_dim": 1536,
        "feature_pipeline": {
            "audio": "WhisperFeatureExtractor(padding=max_length, truncation=True, max_length=480000, return_attention_mask=True); WhisperForConditionalGeneration.generate(max_new_tokens=64, language=english, task=transcribe); batch_decode(skip_special_tokens=True); asr.model.encoder(feats).last_hidden_state.mean(1).float()",
            "text": f"AutoTokenizer(text_model); DistilBERT last_hidden_state attention-mask weighted mean pooling; max_length=128; family-native text batching: calibrated-small heads use decode_batch={args.decode_batch}, consistency/weight2 heads use 128",
            "head": "LayerNorm(1536) -> Linear(1536,192) -> GELU -> Dropout(0.10) -> Linear(192,2), eval mode",
            "joint": "[audio(768), text(768)] concatenation",
            "decode_batch": args.decode_batch,
        },
        "corruption": {
            "rng": "random.Random(seed + 991)",
            "seed": args.seed,
            "kind_rule": "i % 4 by validation row order",
            "kinds": ["0=bounded random word deletion", "1=replace one word with uh", "2=half prefix", "3=local word repetition"],
            "one_word_rule": "append noise when kind%2 else unchanged",
        },
        "members": members_payload,
        "skipped_members": manifest_skipped + skipped_members,
        "pipeline_validation": pipeline_validation,
        "ensemble_summary": {
            "predeclared_definition_count": len(predeclared),
            "predeclared_entry_count": n_predeclared_entries,
            "diagnostic_subset_definition_count": len(diagnostics),
            "diagnostic_subset_entry_count": len(diagnostics) * len(AGGREGATIONS),
            "total_entry_count": len(ensembles),
            "subset_diagnostics": "63 top-6 non-empty subsets, both aggregations, subset selection on validation, diagnostic only",
            "aggregations": [a for a, _ in AGGREGATIONS],
            "latency_definition": "batch=1 CUDA head-only forward(s)+aggregation; 20 warmup then 200 timed runs with torch.cuda.synchronize; p50/p95/p99 in ms",
        },
        "ensembles": ensembles,
        "contract": contract,
        "limitations": limitations,
        "data_sha256": hashlib.sha256(raw).hexdigest(),
        "transcript_sha256": {
            "clean": [hashlib.sha256(x.encode()).hexdigest() for x in transcripts],
            "corrupt": [hashlib.sha256(x.encode()).hexdigest() for x in corrupted_transcripts],
        },
        "asr_empty_rows": sum(not x.strip() for x in transcripts),
        "timing": {"wall_seconds_total": time.perf_counter() - started},
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n")
    summary = {
        "schema": SCHEMA,
        "out": str(args.out),
        "corrupt_seed": args.seed,
        "compatible_members": len(members_payload),
        "skipped_members": payload["skipped_members"],
        "pipeline_validation_passed": pv_passed,
        "pipeline_validation_strict_1e-9_passed": strict_passed,
        "pipeline_validation_exact_match_count": pipeline_validation["exact_match_count"],
        "pipeline_validation_max_abs_diff": pipeline_validation["max_abs_diff"],
        "predeclared_entries": n_predeclared_entries,
        "diagnostic_subset_entries": len(diagnostics) * len(AGGREGATIONS),
        "total_entries": len(ensembles),
        "wall_seconds_total": payload["timing"]["wall_seconds_total"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True), flush=True)
    if not pv_passed:
        print("pipeline validation FAILED: clean accuracy/F1 differs from published result.json beyond row/numeric tolerance", file=sys.stderr, flush=True)
        raise SystemExit(3)

if __name__ == "__main__":
    main()
