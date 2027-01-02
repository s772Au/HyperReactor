"""Single-head distillation from the predeclared SLUE-HVB top6 calibrated ensemble."""
from __future__ import annotations
import argparse, hashlib, json, math, random, re, time, wave
from collections import Counter
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES = ["none", "query"]
SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill/1"
THRESHOLDS = [0.70, 0.85]
GRID = [0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.90]
TEACHER_FAMILIES = ["retry3", "consistency", "weight2"]
TEACHER_HIDDEN = 192
EXPECTED_TEACHER_SHAPES = {
    "0.weight": (1536,), "0.bias": (1536,),
    "1.weight": (TEACHER_HIDDEN, 1536), "1.bias": (TEACHER_HIDDEN,),
    "4.weight": (2, TEACHER_HIDDEN), "4.bias": (2,),
}

def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()

def sha256_text(text):
    return hashlib.sha256(text.encode()).hexdigest()

def resolve_path(value):
    p = Path(value)
    return p if p.is_absolute() else Path.cwd() / p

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

def measure_latency(fn, device, operation, includes_aggregation):
    with torch.inference_mode():
        for _ in range(20):
            _ = fn()
        if device.type == "cuda":
            torch.cuda.synchronize(device)
        times = []
        for _ in range(200):
            t0 = time.perf_counter_ns()
            _ = fn()
            if device.type == "cuda":
                torch.cuda.synchronize(device)
            times.append(time.perf_counter_ns() - t0)
    times.sort()
    def pct(p):
        return times[max(0, math.ceil(p / 100.0 * len(times)) - 1)] / 1e6
    return {
        "p50_ms": pct(50), "p95_ms": pct(95), "p99_ms": pct(99),
        "samples": 200, "warmup": 20, "batch_size": 1, "device": str(device),
        "head_only": True, "includes_aggregation": bool(includes_aggregation),
        "operation": operation,
        "measurement": "perf_counter_ns around one batch=1 operation with torch.cuda.synchronize; excludes ASR/text encoders and feature construction",
    }

def quantile_ns_to_ms(sorted_times, p):
    return sorted_times[max(0, math.ceil(p / 100.0 * len(sorted_times)) - 1)] / 1e6

def summary_stats_ns(times_ns):
    s = sorted(times_ns)
    n = len(s)
    return {
        "samples": n,
        "p50_ms": quantile_ns_to_ms(s, 50), "p95_ms": quantile_ns_to_ms(s, 95), "p99_ms": quantile_ns_to_ms(s, 99),
        "min_ms": s[0] / 1e6, "max_ms": s[-1] / 1e6, "mean_ms": (sum(s) / n) / 1e6,
    }

def _median(values):
    s = sorted(values)
    n = len(s)
    if n % 2:
        return s[n // 2]
    return (s[n // 2 - 1] + s[n // 2]) / 2.0

def parse_extra_student_specs(values):
    specs = []
    seen = set()
    for chunk in values or []:
        for part in chunk.split(","):
            part = part.strip()
            if not part:
                continue
            if "=" not in part:
                raise RuntimeError(f"--extra-student-checkpoints entry must be name=path, got {part!r}")
            name, path = part.split("=", 1)
            name, path = name.strip(), path.strip()
            if not name or not path:
                raise RuntimeError(f"invalid --extra-student-checkpoints entry: {part!r}")
            if name in seen:
                raise RuntimeError(f"duplicate extra student checkpoint name: {name}")
            seen.add(name)
            specs.append((name, path))
    return specs

def load_extra_student_head(name, value, device, hidden, dropout, expected_shapes):
    ckpt_path = resolve_path(value)
    if not ckpt_path.exists():
        raise RuntimeError(f"extra student checkpoint not found for {name}: {ckpt_path}")
    data = ckpt_path.read_bytes()
    actual_sha = sha256_bytes(data)
    loaded = torch.load(str(ckpt_path), map_location="cpu", weights_only=True)
    if not isinstance(loaded, dict):
        raise RuntimeError(f"extra student checkpoint must be a dict for {name}")
    if loaded.get("schema") != SCHEMA:
        raise RuntimeError(f"extra student schema mismatch for {name}: {loaded.get('schema')} != {SCHEMA}")
    if loaded.get("classes") is None or list(loaded.get("classes")) != CLASSES:
        raise RuntimeError(f"extra student classes mismatch for {name}: {loaded.get('classes')}")
    if loaded.get("hidden_units") is None or int(loaded.get("hidden_units")) != int(hidden):
        raise RuntimeError(f"extra student hidden_units mismatch for {name}: {loaded.get('hidden_units')} != {hidden}")
    if loaded.get("seed") is None:
        raise RuntimeError(f"extra student checkpoint missing seed for {name}")
    state = loaded.get("state_dict")
    if not isinstance(state, dict) or set(state.keys()) != set(expected_shapes.keys()):
        raise RuntimeError(f"extra student state_dict keys mismatch for {name}: {sorted(state.keys()) if isinstance(state, dict) else type(state)}")
    for k, shape in expected_shapes.items():
        if tuple(state[k].shape) != tuple(shape):
            raise RuntimeError(f"extra student state_dict shape mismatch for {name} key {k}: {tuple(state[k].shape)} != {tuple(shape)}")
    model = nn.Sequential(nn.LayerNorm(1536), nn.Linear(1536, hidden), nn.GELU(), nn.Dropout(dropout), nn.Linear(hidden, 2)).to(device)
    model.load_state_dict(state, strict=True)
    model.eval()
    if model.training:
        raise RuntimeError(f"extra student head was not switched to eval mode: {name}")
    for p in model.parameters():
        p.requires_grad_(False)
    return model, {
        "name": name, "seed": int(loaded.get("seed")), "hidden_units": int(loaded.get("hidden_units")),
        "schema": loaded.get("schema"), "classes": list(loaded.get("classes")),
        "checkpoint_path": value, "checkpoint_sha256": actual_sha, "checkpoint_bytes": len(data),
        "parameter_count": int(sum(v.numel() for v in state.values() if torch.is_tensor(v))),
        "eval_mode": not model.training, "load_weights_only": True,
    }

def measure_controlled_latency(objects, device, rounds, samples, warmup, shuffle_seed):
    if rounds <= 0 or samples <= 0 or warmup < 0:
        raise RuntimeError("controlled latency requires rounds>0, samples>0, warmup>=0")
    with torch.inference_mode():
        for obj in objects:
            for _ in range(warmup):
                _ = obj["fn"]()
        if device.type == "cuda":
            torch.cuda.synchronize(device)
        rng = random.Random(shuffle_seed)
        round_records = []
        all_ns = {obj["name"]: [] for obj in objects}
        for rnd in range(rounds):
            order = list(range(len(objects)))
            rng.shuffle(order)
            order_names = [objects[i]["name"] for i in order]
            entries = []
            for pos, idx in enumerate(order):
                obj = objects[idx]
                ns = []
                for _ in range(samples):
                    t0 = time.perf_counter_ns()
                    _ = obj["fn"]()
                    if device.type == "cuda":
                        torch.cuda.synchronize(device)
                    ns.append(time.perf_counter_ns() - t0)
                all_ns[obj["name"]].extend(ns)
                entries.append({"position": pos, "name": obj["name"], **summary_stats_ns(ns), "samples_ns": ns})
            round_records.append({"round": rnd, "order": order_names, "entries": entries})
    per_object = []
    for obj in objects:
        per_round = []
        for rr in round_records:
            e = next(x for x in rr["entries"] if x["name"] == obj["name"])
            per_round.append({
                "round": rr["round"], "position": e["position"], "samples": e["samples"],
                "p50_ms": e["p50_ms"], "p95_ms": e["p95_ms"], "p99_ms": e["p99_ms"],
                "mean_ms": e["mean_ms"], "min_ms": e["min_ms"], "max_ms": e["max_ms"],
                "samples_ns": e["samples_ns"],
            })
        def across(metric):
            vals = [x[metric] for x in per_round]
            return {"median": _median(vals), "min": min(vals), "max": max(vals)}
        pooled = summary_stats_ns(all_ns[obj["name"]])
        per_object.append({
            "name": obj["name"], "kind": obj["kind"],
            "seed": obj.get("seed"), "family": obj.get("family"),
            "checkpoint_path": obj.get("checkpoint_path"), "checkpoint_sha256": obj.get("checkpoint_sha256"),
            "checkpoint_bytes": obj.get("checkpoint_bytes"), "parameter_count": obj.get("parameter_count"),
            "head_count": obj["head_count"], "includes_aggregation": bool(obj["includes_aggregation"]),
            "includes_softmax": bool(obj.get("includes_softmax", False)),
            "aggregation": obj["aggregation"], "operation": obj["operation"],
            "batch_size": 1, "head_only": True, "eval_mode": obj.get("eval_mode", True),
            "per_round": per_round,
            "across_rounds": {"p50_ms": across("p50_ms"), "p95_ms": across("p95_ms"), "p99_ms": across("p99_ms")},
            "pooled_all_rounds": {**pooled, "samples_total": len(all_ns[obj["name"]])},
        })
    gpu_name = torch.cuda.get_device_name(device) if device.type == "cuda" and torch.cuda.is_available() else None
    return {
        "protocol": {
            "rounds": int(rounds), "samples_per_round": int(samples), "total_samples_per_object": int(rounds * samples),
            "warmup_per_object": int(warmup), "interleaved_rounds": True, "shuffle_seed": int(shuffle_seed),
            "order_randomization": f"per-round random.Random({int(shuffle_seed)}) shuffle over the full object list; measured order recorded per round",
            "batch_size": 1, "head_only": True,
            "includes_aggregation": "per object: teacher_top6 includes 6x head.forward + torch.stack + softmax + mean probabilities; student/single/extra objects measure single head.forward logits only (no aggregation, no softmax)",
            "synchronize": "torch.cuda.synchronize(device) after every timed forward" if device.type == "cuda" else "n/a (cpu)",
            "timing": "time.perf_counter_ns around one batch=1 forward (+CUDA synchronize); every per-sample ns timing recorded in per_round[].samples_ns",
            "excludes": "ASR/text encoders and feature construction",
            "device": str(device), "gpu_name": gpu_name,
            "torch_version": torch.__version__, "torch_cuda_version": torch.version.cuda,
            "measurement_uncertainty": "single process on one GPU; round-level medians still depend on GPU clock/state; 5 interleaved rounds with recorded shuffled order and cross-round min/median/max plus pooled 1000-sample quantiles are descriptive, not a multi-GPU or multi-process latency guarantee",
        },
        "round_order": [{"round": rr["round"], "order": rr["order"]} for rr in round_records],
        "objects": per_object,
    }

def delta_block(s_clean, s_corrupt, r_clean, r_corrupt, s_lat, r_lat, s_bytes, r_bytes):
    def selective_delta(s_block, r_block):
        out = {}
        for t in [f"{x:.2f}" for x in THRESHOLDS]:
            s_sel, r_sel = s_block["selective"][t], r_block["selective"][t]
            out[t] = {
                "coverage_delta": (s_sel["coverage"] - r_sel["coverage"]) if s_sel["coverage"] is not None and r_sel["coverage"] is not None else None,
                "accuracy_delta": (s_sel["accuracy"] - r_sel["accuracy"]) if s_sel["accuracy"] is not None and r_sel["accuracy"] is not None else None,
                "coverage": s_sel["coverage"], "accuracy": s_sel["accuracy"],
                "reference_coverage": r_sel["coverage"], "reference_accuracy": r_sel["accuracy"],
            }
        return out
    return {
        "clean_accuracy_delta": s_clean["accuracy"] - r_clean["accuracy"],
        "clean_macro_f1_delta": s_clean["macro_f1"] - r_clean["macro_f1"],
        "clean_non_overlap_accuracy_delta": s_clean["non_overlap_accuracy"] - r_clean["non_overlap_accuracy"],
        "corrupt_accuracy_delta": s_corrupt["accuracy"] - r_corrupt["accuracy"],
        "corrupt_macro_f1_delta": s_corrupt["macro_f1"] - r_corrupt["macro_f1"],
        "corrupt_non_overlap_accuracy_delta": s_corrupt["non_overlap_accuracy"] - r_corrupt["non_overlap_accuracy"],
        "clean_selective_delta": selective_delta(s_clean, r_clean),
        "corrupt_selective_delta": selective_delta(s_corrupt, r_corrupt),
        "latency_delta_ms": {"p50": s_lat["p50_ms"] - r_lat["p50_ms"], "p95": s_lat["p95_ms"] - r_lat["p95_ms"], "p99": s_lat["p99_ms"] - r_lat["p99_ms"]},
        "checkpoint_bytes_delta": int(s_bytes - r_bytes),
        "checkpoint_bytes_ratio": (float(s_bytes) / float(r_bytes)) if r_bytes else None,
        "sizes": {"left_checkpoint_bytes": int(s_bytes), "right_checkpoint_bytes": int(r_bytes)},
        "latencies_ms": {"left_p50": s_lat["p50_ms"], "left_p95": s_lat["p95_ms"], "left_p99": s_lat["p99_ms"], "right_p50": r_lat["p50_ms"], "right_p95": r_lat["p95_ms"], "right_p99": r_lat["p99_ms"]},
    }

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--audio-model", required=True)
    ap.add_argument("--text-model", required=True)
    ap.add_argument("--audio-root", required=True)
    ap.add_argument("--jsonl", required=True)
    ap.add_argument("--teachers-manifest", required=True)
    ap.add_argument("--published-reference", default=None)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--device", default="cuda:0")
    ap.add_argument("--seed", type=int, default=233)
    ap.add_argument("--corrupt-seed", type=int, default=701)
    ap.add_argument("--epochs", type=int, default=35)
    ap.add_argument("--batch", type=int, default=32)
    ap.add_argument("--decode-batch", type=int, default=8)
    ap.add_argument("--text-batch", type=int, default=128)
    ap.add_argument("--variants", type=int, default=3)
    ap.add_argument("--hidden", type=int, default=192)
    ap.add_argument("--dropout", type=float, default=0.10)
    ap.add_argument("--lr", type=float, default=0.002)
    ap.add_argument("--weight-decay", type=float, default=0.02)
    ap.add_argument("--query-weight", type=float, default=1.25)
    ap.add_argument("--label-smoothing", type=float, default=0.02)
    ap.add_argument("--corrupt-loss-weight", type=float, default=0.65)
    ap.add_argument("--kd-weight", type=float, default=1.0)
    ap.add_argument("--consistency-weight", type=float, default=0.25)
    ap.add_argument("--extra-student-checkpoints", action="append", default=[])
    ap.add_argument("--controlled-rounds", type=int, default=5)
    ap.add_argument("--controlled-samples", type=int, default=200)
    ap.add_argument("--controlled-warmup", type=int, default=20)
    ap.add_argument("--controlled-shuffle-seed", type=int, default=20270102)
    args = ap.parse_args()
    if args.out.exists():
        raise SystemExit("output exists")
    device = torch.device(args.device)
    started = time.perf_counter()
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    if torch.cuda.is_available():
        torch.cuda.manual_seed_all(args.seed)

    manifest_path = resolve_path(args.teachers_manifest)
    manifest_raw = manifest_path.read_bytes()
    manifest = json.loads(manifest_raw.decode("utf-8"))
    agg = manifest.get("aggregation")
    if agg != "average_probabilities":
        raise RuntimeError(f"teacher aggregation must be average_probabilities, got {agg}")
    manifest_members = manifest.get("members", [])
    if len(manifest_members) != 6:
        raise RuntimeError(f"expected exactly 6 teachers, got {len(manifest_members)}")
    family_counts = Counter(m.get("family") for m in manifest_members)
    if family_counts != Counter({"retry3": 2, "consistency": 2, "weight2": 2}):
        raise RuntimeError(f"unexpected teacher family composition: {dict(family_counts)}")

    batch_teacher = lambda: nn.Sequential(nn.LayerNorm(1536), nn.Linear(1536, TEACHER_HIDDEN), nn.GELU(), nn.Dropout(0.10), nn.Linear(TEACHER_HIDDEN, 2))
    teachers, teacher_meta = [], []
    for meta in manifest_members:
        ckpt_path = resolve_path(meta["checkpoint_path"])
        data = ckpt_path.read_bytes()
        actual_sha = sha256_bytes(data)
        expected_sha = meta.get("checkpoint_sha256")
        if expected_sha is not None and actual_sha != expected_sha:
            raise RuntimeError(f"checkpoint_sha256 mismatch for {meta.get('name')}: {actual_sha} != {expected_sha}")
        expected_bytes = int(meta.get("bytes", len(data)))
        if len(data) != expected_bytes:
            raise RuntimeError(f"checkpoint bytes mismatch for {meta.get('name')}: {len(data)} != {expected_bytes}")
        loaded = torch.load(str(ckpt_path), map_location="cpu", weights_only=True)
        state = loaded.get("state_dict") if isinstance(loaded, dict) else None
        if not isinstance(state, dict) or set(state.keys()) != set(EXPECTED_TEACHER_SHAPES.keys()):
            raise RuntimeError(f"incompatible teacher state_dict keys for {meta.get('name')}: {sorted(state.keys()) if isinstance(state, dict) else type(state)}")
        bad = [k for k, shape in EXPECTED_TEACHER_SHAPES.items() if tuple(state[k].shape) != shape]
        if bad:
            raise RuntimeError(f"incompatible teacher state_dict shapes for {meta.get('name')}: {bad}")
        if loaded.get("classes") is not None and list(loaded.get("classes")) != CLASSES:
            raise RuntimeError(f"incompatible teacher classes for {meta.get('name')}")
        head = batch_teacher().to(device).eval()
        head.load_state_dict(state, strict=True)
        for p in head.parameters():
            p.requires_grad_(False)
        teachers.append(head)
        teacher_meta.append({
            "name": meta["name"], "family": meta.get("family"), "seed": int(meta["seed"]),
            "checkpoint_path": meta["checkpoint_path"], "checkpoint_sha256": actual_sha,
            "checkpoint_bytes": len(data),
            "schema": loaded.get("schema") if isinstance(loaded, dict) else None,
            "classes": list(loaded.get("classes")) if isinstance(loaded, dict) and loaded.get("classes") is not None else None,
            "parameter_count": int(sum(v.numel() for v in state.values() if torch.is_tensor(v))),
            "hidden_units": TEACHER_HIDDEN, "dropout": 0.10,
            "load_weights_only": True, "eval_mode": not head.training,
            "state_dict_shapes": {k: list(v.shape) for k, v in state.items()},
        })
    if any(t.training for t in teachers):
        raise RuntimeError("teacher head not in eval mode")
    print(f"loaded {len(teachers)} teacher heads in eval mode (weights_only=True, aggregation={agg})", flush=True)

    raw = Path(args.jsonl).read_bytes()
    rows = [json.loads(x) for x in raw.decode().splitlines() if x.strip()]
    train = [r for r in rows if r["split"] == "train"]
    dev = [r for r in rows if r["split"] == "validation"]
    if len(rows) != 740 or len(train) != 500 or len(dev) != 240:
        raise RuntimeError(f"unexpected row counts in jsonl: total={len(rows)} train={len(train)} dev={len(dev)}")
    truth = [r["query_label"] for r in dev]
    non_idx = [i for i, r in enumerate(dev) if not r["overlap"]]
    overlap_count = len(dev) - len(non_idx)
    if len(non_idx) != 194 or overlap_count != 46:
        raise RuntimeError(f"unexpected overlap split: non_overlap={len(non_idx)} overlap={overlap_count}")
    if any(t not in CLASSES for t in truth):
        raise RuntimeError("unexpected validation label")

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
                    waves.append(read_wav(path))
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

    t_features_start = time.perf_counter()
    train_texts, train_audio = encode_audio(train)
    dev_texts, dev_audio = encode_audio(dev)
    train_text = encode_text(train_texts)
    dev_text = encode_text(dev_texts)
    rng_train = random.Random(args.seed + 991)
    train_variant_texts = []
    for t in train_texts:
        vv = [corrupt(t, rng_train, j % 4) for j in range(args.variants)]
        train_variant_texts.extend(vv)
    rng_eval = random.Random(args.corrupt_seed + 991)
    dev_variant_texts = [corrupt(t, rng_eval, i % 4) for i, t in enumerate(dev_texts)]
    train_corrupt = encode_text(train_variant_texts).reshape(len(train), args.variants, -1)
    dev_corrupt = encode_text(dev_variant_texts)
    tx = torch.cat([train_audio, train_text], 1)
    dx = torch.cat([dev_audio, dev_text], 1)
    dev_cx = torch.cat([dev_audio, dev_corrupt], 1)
    train_corrupt_feats = torch.stack([torch.cat([train_audio, train_corrupt[:, vi]], 1) for vi in range(args.variants)], dim=1)
    if tx.shape[-1] != 1536 or dx.shape[-1] != 1536 or dev_cx.shape[-1] != 1536 or train_corrupt_feats.shape[-1] != 1536:
        raise RuntimeError("unexpected feature dimension")
    if tx.shape[0] != len(train) or dx.shape[0] != len(dev) or train_corrupt_feats.shape[1] != args.variants:
        raise RuntimeError("feature row count mismatch")
    if audio_integrity["files_read"] != len(rows) or audio_integrity["declared_sha_verified"] != len(rows):
        raise RuntimeError(f"audio integrity check incomplete: {audio_integrity}")
    ty = torch.tensor([CLASSES.index(r["query_label"]) for r in train], device=device)
    t_features_end = time.perf_counter()
    print(f"features ready: rows={len(rows)} non_overlap={len(non_idx)} dim=1536 train_variants={train_corrupt_feats.shape} audio_verified={audio_integrity['declared_sha_verified']}", flush=True)

    t_soft_start = time.perf_counter()
    with torch.no_grad():
        teacher_clean_probs = torch.stack([h(tx) for h in teachers], dim=0).softmax(-1).mean(0)
        teacher_corrupt_probs = torch.stack([
            torch.stack([h(train_corrupt_feats[:, vi]) for h in teachers], dim=0).softmax(-1).mean(0)
            for vi in range(args.variants)
        ], dim=1)
        teacher_clean_probs = teacher_clean_probs.detach().clone()
        teacher_corrupt_probs = teacher_corrupt_probs.detach().clone()
    t_soft_end = time.perf_counter()

    head = nn.Sequential(nn.LayerNorm(1536), nn.Linear(1536, args.hidden), nn.GELU(), nn.Dropout(args.dropout), nn.Linear(args.hidden, 2)).to(device)
    opt = torch.optim.AdamW(head.parameters(), lr=args.lr, weight_decay=args.weight_decay)
    class_weight = torch.tensor([1.0, args.query_weight], device=device)
    loss_scale = 1.0 + args.kd_weight + args.variants * (args.corrupt_loss_weight + args.kd_weight + args.consistency_weight)
    t_train_start = time.perf_counter()
    steps = 0
    for epoch in range(args.epochs):
        head.train()
        for idx in torch.randperm(len(ty), device=device).split(args.batch):
            opt.zero_grad(set_to_none=True)
            clean_logits = head(tx[idx])
            loss = nn.functional.cross_entropy(clean_logits, ty[idx], weight=class_weight, label_smoothing=args.label_smoothing)
            loss = loss + args.kd_weight * nn.functional.kl_div(clean_logits.log_softmax(-1), teacher_clean_probs[idx], reduction="batchmean")
            for vi in range(args.variants):
                corrupt_logits = head(train_corrupt_feats[idx, vi])
                loss = loss + args.corrupt_loss_weight * nn.functional.cross_entropy(corrupt_logits, ty[idx], weight=class_weight, label_smoothing=args.label_smoothing)
                loss = loss + args.kd_weight * nn.functional.kl_div(corrupt_logits.log_softmax(-1), teacher_corrupt_probs[idx, vi], reduction="batchmean")
                loss = loss + args.consistency_weight * nn.functional.kl_div(corrupt_logits.log_softmax(-1), clean_logits.detach().softmax(-1), reduction="batchmean")
            (loss / loss_scale).backward()
            opt.step()
            steps += 1
    t_train_end = time.perf_counter()
    head.eval()
    if head.training:
        raise RuntimeError("student head was not switched to eval mode")
    assert not head.training, "student head must be in eval mode before evaluation"
    print(f"student trained: epochs={args.epochs} steps={steps} output_dim={args.hidden} eval_mode={not head.training}", flush=True)

    t_eval_start = time.perf_counter()
    with torch.inference_mode():
        student_clean_probs = head(dx).softmax(-1)
        student_corrupt_probs = head(dev_cx).softmax(-1)
        teacher_clean_dev_logits = torch.stack([h(dx) for h in teachers], dim=0)
        teacher_corrupt_dev_logits = torch.stack([h(dev_cx) for h in teachers], dim=0)
        teacher_top6_clean_probs = teacher_clean_dev_logits.softmax(-1).mean(0)
        teacher_top6_corrupt_probs = teacher_corrupt_dev_logits.softmax(-1).mean(0)
    t_eval_end = time.perf_counter()

    student_clean = metric_block(student_clean_probs, truth, non_idx, overlap_count)
    student_corrupt = metric_block(student_corrupt_probs, truth, non_idx, overlap_count)
    top6_clean = metric_block(teacher_top6_clean_probs, truth, non_idx, overlap_count)
    top6_corrupt = metric_block(teacher_top6_corrupt_probs, truth, non_idx, overlap_count)
    print(f"student clean acc={student_clean['accuracy']:.6f} f1={student_clean['macro_f1']:.6f} corrupt acc={student_corrupt['accuracy']:.6f} f1={student_corrupt['macro_f1']:.6f}; teacher_top6 clean acc={top6_clean['accuracy']:.6f} corrupt acc={top6_corrupt['accuracy']:.6f}", flush=True)

    t_latency_start = time.perf_counter()
    probe = dx[:1].contiguous()
    student_latency = measure_latency(lambda: head(probe), device, "student head.forward(batch=1)", False)
    single_entries = []
    for i, meta in enumerate(teacher_meta):
        teacher = teachers[i]
        clean_probs = teacher_clean_dev_logits[i].softmax(-1)
        corrupt_probs = teacher_corrupt_dev_logits[i].softmax(-1)
        clean_block = metric_block(clean_probs, truth, non_idx, overlap_count)
        corrupt_block = metric_block(corrupt_probs, truth, non_idx, overlap_count)
        lat = measure_latency(lambda t=teacher: t(probe), device, "teacher single head.forward(batch=1)", False)
        single_entries.append({
            "name": meta["name"], "family": meta["family"], "seed": meta["seed"],
            "checkpoint_sha256": meta["checkpoint_sha256"], "checkpoint_bytes": meta["checkpoint_bytes"],
            "parameter_count": meta["parameter_count"], "head_count": 1,
            "aggregation": "single_head_softmax",
            "eval_mode": not teacher.training, "same_features_as_student": True, "same_eval_corrupt_seed": args.corrupt_seed,
            "clean": clean_block, "corrupt": corrupt_block,
            "clean_accuracy": clean_block["accuracy"], "clean_macro_f1": clean_block["macro_f1"],
            "corrupt_accuracy": corrupt_block["accuracy"], "corrupt_macro_f1": corrupt_block["macro_f1"],
            "latency": lat, "p50_ms_head_only": lat["p50_ms"], "p95_ms_head_only": lat["p95_ms"], "p99_ms_head_only": lat["p99_ms"],
        })
    top6_latency = measure_latency(lambda: torch.stack([h(probe) for h in teachers], dim=0).softmax(-1).mean(0), device, "6x teacher head.forward(batch=1) -> stack -> softmax -> mean probabilities", True)
    t_latency_end = time.perf_counter()
    top6_total_bytes = int(sum(m["checkpoint_bytes"] for m in teacher_meta))
    top6_entry = {
        "aggregation": "average_probabilities",
        "head_count": 6,
        "member_names": [m["name"] for m in teacher_meta],
        "member_seeds": [m["seed"] for m in teacher_meta],
        "member_checkpoint_sha256": [m["checkpoint_sha256"] for m in teacher_meta],
        "total_checkpoint_bytes": top6_total_bytes,
        "eval_mode": all(not t.training for t in teachers),
        "same_features_as_student": True, "same_eval_corrupt_seed": args.corrupt_seed,
        "clean": top6_clean, "corrupt": top6_corrupt,
        "clean_accuracy": top6_clean["accuracy"], "clean_macro_f1": top6_clean["macro_f1"],
        "corrupt_accuracy": top6_corrupt["accuracy"], "corrupt_macro_f1": top6_corrupt["macro_f1"],
        "latency": top6_latency, "p50_ms_head_only": top6_latency["p50_ms"], "p95_ms_head_only": top6_latency["p95_ms"], "p99_ms_head_only": top6_latency["p99_ms"],
    }
    best_single = max(single_entries, key=lambda e: ((e["clean"]["accuracy"] + e["corrupt"]["accuracy"]) / 2.0, e["clean"]["accuracy"], e["corrupt"]["accuracy"], -e["seed"]))
    best_clean = max(single_entries, key=lambda e: (e["clean"]["accuracy"], e["clean"]["macro_f1"], -e["seed"]))
    best_corrupt = max(single_entries, key=lambda e: (e["corrupt"]["accuracy"], e["corrupt"]["macro_f1"], -e["seed"]))
    best_single_payload = dict(best_single)
    best_single_payload.update({
        "selection_rule": "post-hoc descriptive comparator among the 6 teacher single heads: maximize mean(clean accuracy, corrupt accuracy), tie-break clean accuracy, corrupt accuracy, lower seed; not used to tune the student or select a deployment model",
        "selection_is_validation_post_hoc": True, "selection_used_for_student_hyperparameters": False,
        "all_single_heads_reported": True,
        "all_single_head_names": [e["name"] for e in single_entries],
    })
    best_clean_payload = dict(best_clean)
    best_clean_payload.update({"selection_rule": "post-hoc descriptive comparator among the 6 teacher single heads by clean accuracy/macro-F1 on the same validation rows; not used for student tuning"})
    best_corrupt_payload = dict(best_corrupt)
    best_corrupt_payload.update({"selection_rule": "post-hoc descriptive comparator among the 6 teacher single heads by corrupt accuracy/macro-F1 on the same validation rows; not used for student tuning"})

    pt_path = args.out.with_suffix(".pt")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    torch.save({
        "schema": SCHEMA, "classes": CLASSES,
        "state_dict": {k: v.detach().cpu() for k, v in head.state_dict().items()},
        "seed": int(args.seed), "hidden_units": int(args.hidden),
    }, pt_path)
    ckpt_bytes = pt_path.stat().st_size
    ckpt_sha = sha256_bytes(pt_path.read_bytes())
    param_count = int(sum(p.numel() for p in head.parameters()))

    t_controlled_start = time.perf_counter()
    extra_specs = parse_extra_student_specs(args.extra_student_checkpoints)
    reserved_names = {f"student_seed{args.seed}", "teacher_top6"} | {m["name"] for m in teacher_meta}
    expected_student_shapes = {k: tuple(v.shape) for k, v in head.state_dict().items()}
    extra_models = []
    for name, value in extra_specs:
        if name in reserved_names:
            raise RuntimeError(f"extra student checkpoint name collides with existing object name: {name}")
        extra_model, extra_meta = load_extra_student_head(name, value, device, args.hidden, args.dropout, expected_student_shapes)
        extra_models.append((extra_model, extra_meta))
    if any(m.training for m, _ in extra_models):
        raise RuntimeError("extra student head not in eval mode")
    controlled_objects = [
        {
            "name": f"student_seed{args.seed}", "kind": "student", "seed": int(args.seed),
            "checkpoint_path": str(pt_path), "checkpoint_sha256": ckpt_sha, "checkpoint_bytes": int(ckpt_bytes),
            "parameter_count": param_count, "head_count": 1, "includes_aggregation": False, "includes_softmax": False,
            "aggregation": "single_head_forward_logits", "operation": "student head.forward(batch=1)",
            "eval_mode": not head.training, "fn": lambda h=head: h(probe),
        },
        {
            "name": "teacher_top6", "kind": "teacher_top6", "seed": None, "family": "ensemble",
            "checkpoint_path": None, "checkpoint_sha256": None,
            "checkpoint_bytes": top6_total_bytes, "parameter_count": int(sum(m["parameter_count"] for m in teacher_meta)),
            "head_count": len(teachers), "includes_aggregation": True, "includes_softmax": True,
            "aggregation": "average_probabilities (6 heads: torch.stack -> softmax(-1) -> mean(0))",
            "operation": "6x teacher head.forward(batch=1) -> stack -> softmax -> mean probabilities",
            "eval_mode": all(not t.training for t in teachers),
            "fn": lambda ts=teachers: torch.stack([h(probe) for h in ts], dim=0).softmax(-1).mean(0),
        },
    ]
    required_controlled_teachers = ["consistency_seed227", "consistency_seed228", "retry3_seed213"]
    by_name = {m["name"]: (teachers[i], m) for i, m in enumerate(teacher_meta)}
    for req_name in required_controlled_teachers:
        if req_name not in by_name:
            raise RuntimeError(f"required teacher single head missing from manifest for controlled latency: {req_name}")
        teacher, meta = by_name[req_name]
        controlled_objects.append({
            "name": req_name, "kind": "teacher_single", "seed": int(meta["seed"]), "family": meta["family"],
            "checkpoint_path": meta["checkpoint_path"], "checkpoint_sha256": meta["checkpoint_sha256"],
            "checkpoint_bytes": meta["checkpoint_bytes"], "parameter_count": meta["parameter_count"],
            "head_count": 1, "includes_aggregation": False, "includes_softmax": False,
            "aggregation": "single_head_forward_logits", "operation": "teacher single head.forward(batch=1)",
            "eval_mode": not teacher.training, "fn": lambda t=teacher: t(probe),
        })
    for model, meta in extra_models:
        controlled_objects.append({
            "name": meta["name"], "kind": "extra_student", "seed": meta["seed"], "family": "student",
            "checkpoint_path": meta["checkpoint_path"], "checkpoint_sha256": meta["checkpoint_sha256"],
            "checkpoint_bytes": meta["checkpoint_bytes"], "parameter_count": meta["parameter_count"],
            "head_count": 1, "includes_aggregation": False, "includes_softmax": False,
            "aggregation": "single_head_forward_logits", "operation": f"extra student head.forward(batch=1) [{meta['name']}]",
            "eval_mode": not model.training, "fn": lambda m=model: m(probe),
        })
    controlled_latency = measure_controlled_latency(
        controlled_objects, device, args.controlled_rounds, args.controlled_samples,
        args.controlled_warmup, args.controlled_shuffle_seed,
    )
    controlled_latency["extra_student_sources"] = [
        {k: meta[k] for k in ["name", "seed", "hidden_units", "schema", "classes", "checkpoint_path", "checkpoint_sha256", "checkpoint_bytes", "parameter_count", "eval_mode", "load_weights_only"]}
        for _, meta in extra_models
    ]
    t_controlled_end = time.perf_counter()
    print(f"controlled latency done: rounds={args.controlled_rounds} samples_per_round={args.controlled_samples} warmup={args.controlled_warmup} objects={[o['name'] for o in controlled_latency['objects']]}", flush=True)

    published_ref = {"provided": False}
    if args.published_reference:
        prp = resolve_path(args.published_reference)
        pr_raw = prp.read_bytes()
        published_ref = json.loads(pr_raw.decode("utf-8"))
        published_ref["provided"] = True
        published_ref["reference_file_sha256"] = sha256_bytes(pr_raw)

    comparison = {
        "delta_definition": "student minus reference (positive = student higher/larger; checkpoint_bytes_delta positive = student larger)",
        "student_vs_teacher_top6": {"reference": "teacher_top6_average_probabilities", **delta_block(student_clean, student_corrupt, top6_clean, top6_corrupt, student_latency, top6_latency, ckpt_bytes, top6_total_bytes)},
        "student_vs_teacher_best_single": {"reference_name": best_single["name"], "reference_seed": best_single["seed"], **delta_block(student_clean, student_corrupt, best_single["clean"], best_single["corrupt"], student_latency, best_single["latency"], ckpt_bytes, best_single["checkpoint_bytes"])},
        "student_vs_best_clean_single": {"reference_name": best_clean["name"], "reference_seed": best_clean["seed"], **delta_block(student_clean, student_corrupt, best_clean["clean"], best_clean["corrupt"], student_latency, best_clean["latency"], ckpt_bytes, best_clean["checkpoint_bytes"])},
        "student_vs_best_corrupt_single": {"reference_name": best_corrupt["name"], "reference_seed": best_corrupt["seed"], **delta_block(student_clean, student_corrupt, best_corrupt["clean"], best_corrupt["corrupt"], student_latency, best_corrupt["latency"], ckpt_bytes, best_corrupt["checkpoint_bytes"])},
        "teacher_top6_vs_best_single": {"left": "teacher_top6_average_probabilities", "right_name": best_single["name"], "right_seed": best_single["seed"], **delta_block(top6_clean, top6_corrupt, best_single["clean"], best_single["corrupt"], top6_latency, best_single["latency"], top6_total_bytes, best_single["checkpoint_bytes"])},
        "reference_identities": {
            "teacher_top6": {"aggregation": "average_probabilities", "head_count": 6, "member_names": [m["name"] for m in teacher_meta], "total_checkpoint_bytes": top6_total_bytes},
            "teacher_best_single": {"name": best_single["name"], "seed": best_single["seed"], "checkpoint_bytes": best_single["checkpoint_bytes"]},
            "best_clean_single": {"name": best_clean["name"], "seed": best_clean["seed"]},
            "best_corrupt_single": {"name": best_corrupt["name"], "seed": best_corrupt["seed"]},
        },
    }

    contract = {
        "query_or_none_only": True, "partial_status": "defer",
        "stale_status": "abstain", "cancelled_status": "abstain",
        "low_confidence_status": "abstain", "overlap_status": "abstain",
        "stop_mapping": "none", "redirect_mapping": "none",
        "stop_status": "none", "redirect_status": "none",
        "execution_authorized": False, "effect_free": True, "effect_invoked": False,
        "consistency_augmentation": True,
        "low_confidence_thresholds": THRESHOLDS,
    }
    limitations = [
        "The same 240-row validation split is reused for evaluation and teacher/single-head comparison; no fresh held-out test set was collected; there is no new calibration-training conclusion.",
        "Teacher heads were trained on the same 500-row training split used to distill the student; teacher soft labels and student share the same training rows, so teacher-student comparisons are not independent and carry same-source bias.",
        "Corruptions are bounded synthetic transcript perturbations (word deletion, neutral uh substitution, half-prefix truncation, local word repetition), not real microphone or streaming ASR errors.",
        "Decoder transcripts are generated offline in batches by Whisper generate, not from streaming decoding; latency measures only the student head on precomputed 1536-d features and excludes ASR/text encoders.",
        "No cross-dataset or out-of-domain generalization was evaluated; results are limited to this SLUE-HVB slice (240 validation rows: 194 non-overlap, 46 overlap forced abstain).",
        "Evaluation is deterministic eval-mode (head.eval(); Dropout(0.10) inactive; torch.inference_mode) on the same eval features and corrupt seed; training-time Dropout(0.10) is active only during optimization.",
        "Historical published 192 consistency heads were evaluated without head.eval() (train mode, dropout active); compact hidden-128 heads use a different hidden size and 803145-byte checkpoint and seed-derived corruption; those published numbers are cited only with these caveats and are not bitwise comparators here.",
        "No early stopping, validation-based hyperparameter search, threshold optimization, or other validation-based selection was used; epochs=35, batch=32, lr=0.002, weight_decay=0.02, class weights [1,1.25], label smoothing 0.02, query_weight 1.25, corrupt CE 0.65, KD 1.0, consistency 0.25 and thresholds 0.70/0.85 plus the grid were predeclared.",
        "Teacher single-head metrics are recomputed on the student shared feature pass (text batch 128) rather than family-native text batch sizes; this can differ slightly from the PR #1208 ensemble-eval numbers.",
        "The best-single teacher is a descriptive post-hoc comparator among 6 teacher heads chosen by mean clean/corrupt accuracy on the same validation rows; it is not used for student tuning or deployment selection.",
        "Outputs are offline, advisory, effect-free evidence for a single-head cost/Pareto study only; no default model or contract was changed and execution is not authorized.",
        "Controlled latency is a single-process single-GPU interleaved benchmark (5 shuffled rounds x 200 batch=1 head-only forwards per object, 20 warmup forwards per object) on precomputed 1536-d features; it excludes ASR/text encoders and feature construction, includes aggregation only for teacher_top6, and round-level medians can still vary with GPU clock/state; every per-sample ns timing and per-round order is recorded. Extra student checkpoints are loaded only as latency comparators and are not re-evaluated on metrics.",
    ]
    timing = {
        "decode_rows": len(rows), "train_rows": len(train), "dev_rows": len(dev),
        "feature_extraction_seconds": t_features_end - t_features_start,
        "teacher_soft_label_seconds": t_soft_end - t_soft_start,
        "training_seconds": t_train_end - t_train_start,
        "evaluation_seconds": t_eval_end - t_eval_start,
        "latency_measurement_seconds": t_latency_end - t_latency_start,
        "controlled_latency_seconds": t_controlled_end - t_controlled_start,
        "wall_seconds_total": time.perf_counter() - started,
    }
    device_info = {
        "device": str(device), "torch_version": torch.__version__,
        "torch_cuda_version": torch.version.cuda,
        "cuda_available": bool(torch.cuda.is_available()),
        "cuda_device_count": int(torch.cuda.device_count()) if torch.cuda.is_available() else 0,
        "cuda_device_name": torch.cuda.get_device_name(device) if device.type == "cuda" and torch.cuda.is_available() else None,
    }
    audio_hashes_joined = "\n".join(str(r.get("audio_sha256", "")) for r in rows)
    transcript_hashes = {
        "clean": [sha256_text(t) for t in dev_texts],
        "corrupt": [sha256_text(t) for t in dev_variant_texts],
        "train_clean": [sha256_text(t) for t in train_texts],
        "train_corrupt": [[sha256_text(t) for t in train_variant_texts[i * args.variants:(i + 1) * args.variants]] for i in range(len(train_texts))],
        "dev_clean_joined_sha256": sha256_text("\n".join(dev_texts)),
        "dev_corrupt_joined_sha256": sha256_text("\n".join(dev_variant_texts)),
        "train_clean_joined_sha256": sha256_text("\n".join(train_texts)),
        "train_corrupt_joined_sha256": sha256_text("\n".join(train_variant_texts)),
    }
    training_payload = {
        "optimizer": "AdamW", "lr": float(args.lr), "weight_decay": float(args.weight_decay),
        "epochs": int(args.epochs), "epochs_completed": int(args.epochs), "optimizer_steps": int(steps),
        "batch_size": int(args.batch), "hidden_units": int(args.hidden), "dropout": float(args.dropout),
        "class_weight": [1.0, float(args.query_weight)], "query_weight": float(args.query_weight),
        "label_smoothing": float(args.label_smoothing),
        "variants_per_train_row": int(args.variants),
        "train_corruption": {
            "rng": "random.Random(seed + 991)", "base_seed": int(args.seed),
            "kind_rule": "j % 4 for j in range(variants) -> [0 deletion, 1 uh substitution, 2 half prefix]",
            "kinds": ["0=bounded random word deletion", "1=replace one word with uh", "2=half prefix", "3=local word repetition"],
            "one_word_rule": "append noise when kind%2 else unchanged",
        },
        "eval_corruption": {
            "rng": "random.Random(corrupt_seed + 991)", "corrupt_seed": int(args.corrupt_seed),
            "kind_rule": "i % 4 by validation row order",
            "kinds": ["0=bounded random word deletion", "1=replace one word with uh", "2=half prefix", "3=local word repetition"],
            "one_word_rule": "append noise when kind%2 else unchanged",
        },
        "loss": {
            "components": ["clean_ground_truth_ce", "corrupt_ground_truth_ce", "teacher_ensemble_kl_clean", "teacher_ensemble_kl_corrupt", "student_clean_corrupt_consistency_kl"],
            "clean_gt_ce_weight": 1.0, "corrupt_gt_ce_weight": float(args.corrupt_loss_weight),
            "kd_weight": float(args.kd_weight), "consistency_weight": float(args.consistency_weight),
            "kd_direction": "KL(teacher top6 average probability || student predictive probability), teacher detached, reduction=batchmean",
            "consistency_direction": "KL(student corrupt predictive probability || student clean.detach probability), reduction=batchmean",
            "per_variant_total_weight": float(args.corrupt_loss_weight + args.kd_weight + args.consistency_weight),
            "loss_scale_normalizer": float(loss_scale),
            "formula": "(CE_clean + kd*KL_clean + sum_v[corrupt_ce*CE_v + kd*KL_teacher_v + consistency*KL_student_v]) / (1 + kd + variants*(corrupt_ce + kd + consistency))",
        },
        "early_stopping": False, "validation_used_for_selection": False,
        "selection": "fixed predeclared hyperparameters; no validation-based hyperparameter/threshold/early-stopping selection",
        "teacher_head_count": len(teachers), "teacher_aggregation": "average_probabilities",
        "teacher_soft_labels": "average of 6 teacher softmax probability vectors on the same train features and train corruption variants",
        "teacher_eval_mode": all(not t.training for t in teachers),
        "teacher_load_weights_only": True,
        "student_train_mode_during_training": True,
        "student_eval_mode_before_metrics": True,
        "student_eval_mode": not head.training,
        "encoders_frozen": True,
        "random_seeding": {"python_random_seed": int(args.seed), "torch_seed": int(args.seed), "torch_cuda_manual_seed_all": int(args.seed) if torch.cuda.is_available() else None},
        "checkpoint": {"filename": pt_path.name, "bytes": int(ckpt_bytes), "sha256": ckpt_sha, "keys": ["schema", "classes", "state_dict", "seed", "hidden_units"]},
        "trainable_parameters": {"student_head": param_count, "audio_encoder": 0, "text_encoder": 0, "teacher_heads": 0},
    }
    payload = {
        "schema": SCHEMA,
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley",
        "license": "CC BY 4.0",
        "audio_model": args.audio_model, "text_model": args.text_model,
        "encoders_frozen": True,
        "seed": int(args.seed), "corrupt_seed": int(args.corrupt_seed),
        "hidden_units": int(args.hidden), "classes": CLASSES,
        "rows_total": len(rows), "train_rows": len(train), "dev_rows": len(dev),
        "non_overlap_rows": len(non_idx), "overlap_rows": overlap_count,
        "feature_dim": 1536,
        "feature_pipeline": {
            "audio": "WhisperFeatureExtractor(padding=max_length, truncation=True, max_length=480000, return_attention_mask=True); WhisperForConditionalGeneration.generate(max_new_tokens=64, language=english, task=transcribe); batch_decode(skip_special_tokens=True); asr.model.encoder(feats).last_hidden_state.mean(1).float()",
            "text": f"AutoTokenizer(text_model); DistilBERT last_hidden_state attention-mask weighted mean pooling; max_length=128; text batch size={args.text_batch}",
            "head": f"LayerNorm(1536) -> Linear(1536,{args.hidden}) -> GELU -> Dropout({args.dropout:.2f}) -> Linear({args.hidden},2), eval mode at evaluation",
            "joint": "[audio(768), text(768)] concatenation",
            "decode_batch": int(args.decode_batch), "text_batch": int(args.text_batch),
            "decoder_transcripts": "Whisper generate offline in batches, not streaming",
            "encoders_frozen": True,
        },
        "corruption": {
            "function": "same corrupt(text, rng, kind) as consistency head: deletion, uh substitution, half prefix, local repetition; one-word rule append noise when kind%2 else unchanged",
            "train_rng": "random.Random(seed + 991)", "train_seed": int(args.seed), "train_variants_per_row": int(args.variants),
            "train_kind_rule": "j % 4 for j in range(variants)",
            "eval_rng": "random.Random(corrupt_seed + 991)", "eval_seed": int(args.corrupt_seed), "eval_kind_rule": "i % 4 by validation row order",
        },
        "student": {
            "architecture": f"LayerNorm(1536) -> Linear(1536,{args.hidden}) -> GELU -> Dropout({args.dropout:.2f}) -> Linear({args.hidden},2)",
            "hidden_units": int(args.hidden), "dropout": float(args.dropout),
            "parameter_count": param_count, "checkpoint_bytes": int(ckpt_bytes), "checkpoint_sha256": ckpt_sha,
            "checkpoint_keys": ["schema", "classes", "state_dict", "seed", "hidden_units"],
            "eval_mode_before_metrics": not head.training,
            "state_dict_shapes": {k: list(v.shape) for k, v in head.state_dict().items()},
        },
        "teacher_definition": {
            "aggregation": "average_probabilities", "aggregation_description": "mean over teacher softmax probability vectors (not logits)",
            "teacher_count": len(teacher_meta), "families": TEACHER_FAMILIES, "expected_hidden_units": TEACHER_HIDDEN,
            "members": teacher_meta, "all_eval_mode": all(not t.training for t in teachers),
            "all_loaded_with_weights_only": True,
            "manifest_schema": manifest.get("schema"), "manifest_sha256": sha256_bytes(manifest_raw),
        },
        "training": training_payload,
        "metrics": {
            "eval_mode": not head.training, "thresholds": THRESHOLDS, "threshold_grid_values": GRID,
            "clean": student_clean, "corrupt": student_corrupt,
            "clean_accuracy": student_clean["accuracy"], "clean_macro_f1": student_clean["macro_f1"],
            "corrupt_accuracy": student_corrupt["accuracy"], "corrupt_macro_f1": student_corrupt["macro_f1"],
            "non_overlap_rows": len(non_idx), "overlap_rows": overlap_count, "overlap_forced_abstain_rate": 1.0,
            "selective": {f"{t:.2f}": {"clean": student_clean["selective"][f"{t:.2f}"], "corrupt": student_corrupt["selective"][f"{t:.2f}"]} for t in THRESHOLDS},
            "threshold_grid": {"clean": student_clean["threshold_grid"], "corrupt": student_corrupt["threshold_grid"]},
            "latency": student_latency,
            "p50_ms_head_only": student_latency["p50_ms"], "p95_ms_head_only": student_latency["p95_ms"], "p99_ms_head_only": student_latency["p99_ms"],
        },
        "teacher_top6_metrics": top6_entry,
        "teacher_best_single_metrics": best_single_payload,
        "teacher_best_clean_single_metrics": best_clean_payload,
        "teacher_best_corrupt_single_metrics": best_corrupt_payload,
        "teacher_single_head_metrics": single_entries,
        "controlled_latency": controlled_latency,
        "comparison": comparison,
        "published_reference": published_ref,
        "contract": contract,
        "limitations": limitations,
        "timing": timing,
        "device": device_info,
        "data_sha256": sha256_bytes(raw),
        "audio_integrity": {**audio_integrity, "jsonl_declared_audio_sha256_joined_sha256": sha256_text(audio_hashes_joined), "unique_audio_files": len({r["audio_path"] for r in rows})},
        "transcript_sha256": transcript_hashes,
        "asr_empty_rows": sum(not x.strip() for x in train_texts + dev_texts),
        "checkpoint_sha256": ckpt_sha, "checkpoint_bytes": int(ckpt_bytes),
    }
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n")
    summary = {
        "schema": SCHEMA, "out": str(args.out), "seed": int(args.seed), "corrupt_seed": int(args.corrupt_seed),
        "student": {"clean_accuracy": student_clean["accuracy"], "clean_macro_f1": student_clean["macro_f1"], "corrupt_accuracy": student_corrupt["accuracy"], "corrupt_macro_f1": student_corrupt["macro_f1"], "p95_ms": student_latency["p95_ms"], "checkpoint_bytes": ckpt_bytes, "checkpoint_sha256": ckpt_sha},
        "teacher_top6": {"clean_accuracy": top6_clean["accuracy"], "corrupt_accuracy": top6_corrupt["accuracy"], "p95_ms": top6_latency["p95_ms"], "total_checkpoint_bytes": top6_total_bytes},
        "teacher_best_single": {"name": best_single["name"], "seed": best_single["seed"], "clean_accuracy": best_single["clean"]["accuracy"], "corrupt_accuracy": best_single["corrupt"]["accuracy"], "p95_ms": best_single["latency"]["p95_ms"]},
        "student_eval_mode_before_metrics": not head.training, "teacher_eval_mode": all(not t.training for t in teachers),
        "controlled_latency": {
            "rounds": controlled_latency["protocol"]["rounds"], "samples_per_round": controlled_latency["protocol"]["samples_per_round"],
            "warmup_per_object": controlled_latency["protocol"]["warmup_per_object"],
            "shuffle_seed": controlled_latency["protocol"]["shuffle_seed"], "gpu_name": controlled_latency["protocol"]["gpu_name"],
            "round_order": controlled_latency["round_order"],
            "objects": {
                o["name"]: {
                    "kind": o["kind"], "head_count": o["head_count"], "includes_aggregation": o["includes_aggregation"],
                    "median_round_p50_ms": o["across_rounds"]["p50_ms"]["median"],
                    "median_round_p95_ms": o["across_rounds"]["p95_ms"]["median"],
                    "median_round_p99_ms": o["across_rounds"]["p99_ms"]["median"],
                    "pooled_p50_ms": o["pooled_all_rounds"]["p50_ms"],
                    "pooled_p95_ms": o["pooled_all_rounds"]["p95_ms"],
                    "pooled_p99_ms": o["pooled_all_rounds"]["p99_ms"],
                } for o in controlled_latency["objects"]
            },
        },
        "wall_seconds_total": timing["wall_seconds_total"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True), flush=True)

if __name__ == "__main__":
    main()
