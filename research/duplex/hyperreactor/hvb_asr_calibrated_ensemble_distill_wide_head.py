"""Wide single-head distillation from the predeclared SLUE-HVB top6 calibrated ensemble.

Capacity hypothesis wave: one GPU run trains two single-head width variants (hidden256 and
hidden384) from the same frozen feature pass and the same top6 average-probability teacher
soft labels. All non-width hyperparameters remain fixed at the base distill-head values.
"""
from __future__ import annotations
import argparse, hashlib, json, math, random, re, time, wave
from collections import Counter
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES = ["none", "query"]
SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-wide/1"
THRESHOLDS = [0.70, 0.85]
GRID = [0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.90]
TEACHER_FAMILIES = ["retry3", "consistency", "weight2"]
TEACHER_HIDDEN = 192
DEFAULT_WIDTHS = [256, 384]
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

def seed_all(seed):
    random.seed(seed)
    torch.manual_seed(seed)
    if torch.cuda.is_available():
        torch.cuda.manual_seed_all(seed)

def parse_widths(value):
    widths = []
    for part in str(value).split(","):
        part = part.strip()
        if not part:
            continue
        w = int(part)
        if w <= 0:
            raise RuntimeError(f"hidden width must be positive, got {w}")
        if w in widths:
            raise RuntimeError(f"duplicate hidden width: {w}")
        widths.append(w)
    if not widths:
        raise RuntimeError("at least one hidden width is required")
    return widths

def build_head(width, dropout):
    return nn.Sequential(
        nn.LayerNorm(1536),
        nn.Linear(1536, width),
        nn.GELU(),
        nn.Dropout(dropout),
        nn.Linear(width, 2),
    )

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

def add_quoted(path_value, key):
    if not path_value:
        return {"provided": False}
    raw = resolve_path(path_value).read_bytes()
    payload = json.loads(raw.decode("utf-8"))
    payload["provided"] = True
    payload["reference_file_sha256"] = sha256_bytes(raw)
    return payload

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--audio-model", required=True)
    ap.add_argument("--text-model", required=True)
    ap.add_argument("--audio-root", required=True)
    ap.add_argument("--jsonl", required=True)
    ap.add_argument("--teachers-manifest", required=True)
    ap.add_argument("--published-reference", default=None)
    ap.add_argument("--quoted-previous", default=None)
    ap.add_argument("--quoted-v5", default=None)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--device", default="cuda:0")
    ap.add_argument("--seed", type=int, default=239)
    ap.add_argument("--corrupt-seed", type=int, default=701)
    ap.add_argument("--epochs", type=int, default=35)
    ap.add_argument("--batch", type=int, default=32)
    ap.add_argument("--decode-batch", type=int, default=8)
    ap.add_argument("--text-batch", type=int, default=128)
    ap.add_argument("--variants", type=int, default=3)
    ap.add_argument("--hidden-widths", default="256,384")
    ap.add_argument("--dropout", type=float, default=0.10)
    ap.add_argument("--lr", type=float, default=0.002)
    ap.add_argument("--weight-decay", type=float, default=0.02)
    ap.add_argument("--query-weight", type=float, default=1.25)
    ap.add_argument("--label-smoothing", type=float, default=0.02)
    ap.add_argument("--corrupt-loss-weight", type=float, default=0.65)
    ap.add_argument("--kd-weight", type=float, default=1.0)
    ap.add_argument("--consistency-weight", type=float, default=0.25)
    args = ap.parse_args()
    if args.out.exists():
        raise SystemExit("output exists")
    widths = parse_widths(args.hidden_widths)
    widths = sorted(widths)
    if widths != DEFAULT_WIDTHS:
        raise RuntimeError(f"this wide hypothesis wave expects hidden widths {DEFAULT_WIDTHS}, got {widths}")
    device = torch.device(args.device)
    if device.type != "cuda" or not torch.cuda.is_available():
        raise RuntimeError(f"wide hypothesis wave requires CUDA device, got {device}")
    started = time.perf_counter()
    seed_all(args.seed)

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
        head = build_head(TEACHER_HIDDEN, 0.10).to(device).eval()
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

    heads = {}
    for width in widths:
        seed_all(args.seed)
        heads[width] = build_head(width, args.dropout).to(device)
    seed_all(args.seed)
    class_weight = torch.tensor([1.0, args.query_weight], device=device)
    loss_scale = 1.0 + args.kd_weight + args.variants * (args.corrupt_loss_weight + args.kd_weight + args.consistency_weight)
    per_width_training = {}
    t_train_start = time.perf_counter()
    for width in widths:
        head = heads[width]
        seed_all(args.seed)
        opt = torch.optim.AdamW(head.parameters(), lr=args.lr, weight_decay=args.weight_decay)
        width_t0 = time.perf_counter()
        steps = 0
        epochs_completed = 0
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
            epochs_completed += 1
        width_t1 = time.perf_counter()
        head.eval()
        if head.training:
            raise RuntimeError(f"student head hidden{width} was not switched to eval mode")
        assert not head.training, f"student head hidden{width} must be in eval mode before evaluation"
        per_width_training[width] = {
            "epochs": int(args.epochs), "epochs_completed": int(epochs_completed),
            "optimizer_steps": int(steps), "optimizer": "AdamW",
            "lr": float(args.lr), "weight_decay": float(args.weight_decay),
            "batch_size": int(args.batch), "training_seconds": width_t1 - width_t0,
            "train_rows": len(train), "variants_per_train_row": int(args.variants),
            "initialization_seed_reset": int(args.seed), "training_rng_reset": int(args.seed),
            "eval_mode_after_training": not head.training,
        }
        print(f"student hidden{width} trained: epochs={args.epochs} steps={steps} width={width} eval_mode={not head.training} seconds={width_t1 - width_t0:.3f}", flush=True)
    t_train_end = time.perf_counter()
    if any(head.training for head in heads.values()):
        raise RuntimeError("all student heads must be in eval mode before evaluation")

    t_eval_start = time.perf_counter()
    with torch.inference_mode():
        student_probs = {}
        for width in widths:
            student_probs[width] = {
                "clean": heads[width](dx).softmax(-1),
                "corrupt": heads[width](dev_cx).softmax(-1),
            }
        teacher_clean_dev_logits = torch.stack([h(dx) for h in teachers], dim=0)
        teacher_corrupt_dev_logits = torch.stack([h(dev_cx) for h in teachers], dim=0)
        teacher_top6_clean_probs = teacher_clean_dev_logits.softmax(-1).mean(0)
        teacher_top6_corrupt_probs = teacher_corrupt_dev_logits.softmax(-1).mean(0)
    t_eval_end = time.perf_counter()

    student_metrics = {}
    for width in widths:
        clean_block = metric_block(student_probs[width]["clean"], truth, non_idx, overlap_count)
        corrupt_block = metric_block(student_probs[width]["corrupt"], truth, non_idx, overlap_count)
        student_metrics[width] = {"clean": clean_block, "corrupt": corrupt_block}
        print(f"student hidden{width} clean acc={clean_block['accuracy']:.6f} f1={clean_block['macro_f1']:.6f} corrupt acc={corrupt_block['accuracy']:.6f} f1={corrupt_block['macro_f1']:.6f}", flush=True)
    top6_clean = metric_block(teacher_top6_clean_probs, truth, non_idx, overlap_count)
    top6_corrupt = metric_block(teacher_top6_corrupt_probs, truth, non_idx, overlap_count)
    print(f"teacher_top6 clean acc={top6_clean['accuracy']:.6f} corrupt acc={top6_corrupt['accuracy']:.6f}", flush=True)

    checkpoint_records = {}
    args.out.parent.mkdir(parents=True, exist_ok=True)
    for width in widths:
        head = heads[width]
        pt_path = args.out.parent / f"result_hidden{width}.pt"
        torch.save({
            "schema": SCHEMA, "classes": CLASSES,
            "state_dict": {k: v.detach().cpu() for k, v in head.state_dict().items()},
            "seed": int(args.seed), "hidden_units": int(width),
        }, pt_path)
        data = pt_path.read_bytes()
        checkpoint_records[width] = {
            "path": pt_path,
            "filename": pt_path.name,
            "bytes": len(data),
            "sha256": sha256_bytes(data),
            "keys": ["schema", "classes", "state_dict", "seed", "hidden_units"],
        }

    t_latency_start = time.perf_counter()
    probe = dx[:1].contiguous()
    student_latency = {}
    for width in widths:
        head = heads[width]
        student_latency[width] = measure_latency(lambda h=head: h(probe), device, f"student hidden{width} head.forward(batch=1)", False)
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
        "parameter_count": int(sum(m["parameter_count"] for m in teacher_meta)),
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

    quoted_previous = add_quoted(args.quoted_previous, "quoted_previous_4seed_192")
    quoted_v5 = add_quoted(args.quoted_v5, "quoted_v5_237_238")
    published_ref = {"provided": False}
    if args.published_reference:
        prp = resolve_path(args.published_reference)
        pr_raw = prp.read_bytes()
        published_ref = json.loads(pr_raw.decode("utf-8"))
        published_ref["provided"] = True
        published_ref["reference_file_sha256"] = sha256_bytes(pr_raw)

    def delta_summary(student_block, teacher_block, width):
        return {
            "hidden_units": int(width),
            "clean_accuracy_delta": student_block["clean"]["accuracy"] - teacher_block["clean_accuracy"],
            "clean_macro_f1_delta": student_block["clean"]["macro_f1"] - teacher_block["clean_macro_f1"],
            "corrupt_accuracy_delta": student_block["corrupt"]["accuracy"] - teacher_block["corrupt_accuracy"],
            "corrupt_macro_f1_delta": student_block["corrupt"]["macro_f1"] - teacher_block["corrupt_macro_f1"],
            "clean_selective_0.70_accuracy_delta": student_block["clean"]["selective"]["0.70"]["accuracy"] - top6_clean["selective"]["0.70"]["accuracy"],
            "corrupt_selective_0.70_accuracy_delta": student_block["corrupt"]["selective"]["0.70"]["accuracy"] - top6_corrupt["selective"]["0.70"]["accuracy"],
            "clean_selective_0.85_accuracy_delta": student_block["clean"]["selective"]["0.85"]["accuracy"] - top6_clean["selective"]["0.85"]["accuracy"],
            "corrupt_selective_0.85_accuracy_delta": student_block["corrupt"]["selective"]["0.85"]["accuracy"] - top6_corrupt["selective"]["0.85"]["accuracy"],
        }

    variants_payload = {}
    variant_comparison = {}
    for width in widths:
        head = heads[width]
        clean_block = student_metrics[width]["clean"]
        corrupt_block = student_metrics[width]["corrupt"]
        ck = checkpoint_records[width]
        lat = student_latency[width]
        param_count = int(sum(p.numel() for p in head.parameters()))
        state = head.state_dict()
        names = ["hidden256", "hidden384"]
        key = f"hidden{width}"
        variants_payload[key] = {
            "hidden_units": int(width),
            "architecture": f"LayerNorm(1536) -> Linear(1536,{width}) -> GELU -> Dropout({args.dropout:.2f}) -> Linear({width},2)",
            "dropout": float(args.dropout),
            "seed": int(args.seed),
            "parameter_count": param_count,
            "state_dict_parameter_count": int(sum(v.numel() for v in state.values() if torch.is_tensor(v))),
            "checkpoint_filename": ck["filename"],
            "checkpoint_bytes": int(ck["bytes"]),
            "checkpoint_sha256": ck["sha256"],
            "checkpoint_keys": ck["keys"],
            "state_dict_shapes": {k: list(v.shape) for k, v in state.items()},
            "eval_mode_before_metrics": not head.training,
            "training": per_width_training[width],
            "metrics": {
                "eval_mode": not head.training, "thresholds": THRESHOLDS, "threshold_grid_values": GRID,
                "clean": clean_block, "corrupt": corrupt_block,
                "clean_accuracy": clean_block["accuracy"], "clean_macro_f1": clean_block["macro_f1"],
                "corrupt_accuracy": corrupt_block["accuracy"], "corrupt_macro_f1": corrupt_block["macro_f1"],
                "clean_non_overlap_accuracy": clean_block["non_overlap_accuracy"],
                "corrupt_non_overlap_accuracy": corrupt_block["non_overlap_accuracy"],
                "non_overlap_rows": len(non_idx), "overlap_rows": overlap_count, "overlap_forced_abstain_rate": 1.0,
                "selective": {f"{t:.2f}": {"clean": clean_block["selective"][f"{t:.2f}"], "corrupt": corrupt_block["selective"][f"{t:.2f}"]} for t in THRESHOLDS},
                "threshold_grid": {"clean": clean_block["threshold_grid"], "corrupt": corrupt_block["threshold_grid"]},
                "latency": lat,
                "p50_ms_head_only": lat["p50_ms"], "p95_ms_head_only": lat["p95_ms"], "p99_ms_head_only": lat["p99_ms"],
            },
            "clean_accuracy": clean_block["accuracy"], "clean_macro_f1": clean_block["macro_f1"],
            "corrupt_accuracy": corrupt_block["accuracy"], "corrupt_macro_f1": corrupt_block["macro_f1"],
            "clean_non_overlap_accuracy": clean_block["non_overlap_accuracy"],
            "corrupt_non_overlap_accuracy": corrupt_block["non_overlap_accuracy"],
            "p50_ms_head_only": lat["p50_ms"], "p95_ms_head_only": lat["p95_ms"], "p99_ms_head_only": lat["p99_ms"],
            "latency": lat,
            "eval_mode": not head.training,
        }
        variant_comparison[key] = delta_summary(student_metrics[width], top6_entry, width)

    contrast = {
        "delta_definition": "student minus teacher_top6 (positive = student higher); teacher metrics are same-run, same-eval-corrupt-seed, same-shared-feature teacher top6 average probabilities",
        "teacher_top6": {"clean_accuracy": top6_entry["clean_accuracy"], "corrupt_accuracy": top6_entry["corrupt_accuracy"]},
        "variants": variant_comparison,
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
        "Teacher heads were trained on the same 500-row training split used to distill both wide students; teacher soft labels and students share the same training rows, so teacher-student comparisons are not independent and carry same-source bias.",
        "Corruptions are bounded synthetic transcript perturbations (word deletion, neutral uh substitution, half-prefix truncation, local word repetition), not real microphone or streaming ASR errors.",
        "Decoder transcripts are generated offline in batches by Whisper generate, not from streaming decoding; latency measures only the student head on precomputed 1536-d features and excludes ASR/text encoders and feature construction.",
        "No cross-dataset or out-of-domain generalization was evaluated; results are limited to this SLUE-HVB slice (240 validation rows: 194 non-overlap, 46 overlap forced abstain).",
        "Evaluation is deterministic eval-mode (both heads .eval(); Dropout(0.10) inactive; torch.inference_mode) on the same eval features and corrupt seed; training-time Dropout(0.10) is active only during optimization.",
        "Head-only latency is a single-process, single-GPU, single-run measurement per width (20 warmup and 200 timed batch=1 CUDA forwards with torch.cuda.synchronize; student forward logits only, no aggregation) on precomputed 1536-d features; p95 values are subject to GPU clock/state and run-to-run noise and are not a multi-GPU or multi-process latency guarantee.",
        "Capacity hypothesis wave is predeclared and restricted to two widths hidden256 and hidden384 with variants=3; both width heads share the same clean/corrupt features, teacher soft labels, training rows, corruption variants and all non-width hyperparameters. No validation-based hyperparameter search, early stopping, threshold optimization, or width selection was performed; thresholds 0.70/0.85 and the grid are descriptive and fixed.",
        "Both width heads are initialized and trained sequentially in the same process with the Python/Torch/CUDA RNG reset to the run seed before each head construction and before each width epoch loop; shared-prefix initialization makes capacity a controlled comparison, and reported training_seconds aggregates both widths.",
        "Only two seeds (239/240) are evaluated for the wide variants; each seed is a single GPU run, and no significance test or confidence interval is claimed. Findings are descriptive point estimates.",
        "Historical 192-hidden seeds 233-236 and v5 237/238 metrics in the quoted blocks are quoted from pre-existing local artifacts and are NOT recomputed by this run; SHAs identify each quoted result.json and checkpoint. The published 192 consistency heads were evaluated without head.eval() in their original artifacts and are not bitwise comparators here.",
        "The teacher best-single comparator is selected post-hoc by mean clean/corrupt accuracy among the 6 teacher heads on the same validation rows; it is not used for student tuning or deployment selection.",
        "Corrupt-gap shrinkage, if measured, is a descriptive point estimate on synthetic corruptions for these two seeds only; if the gap did not shrink, the capacity hypothesis is not supported by this wave. No causal or production-generalization claim is made.",
        "Outputs are offline, advisory, effect-free evidence for a single-head width/cost Pareto study only; no default model or contract was changed and execution is not authorized.",
        "Absolute preferences quoted from older waves (e.g. 4-seed mean 0.955208 clean / 0.918750 corrupt vs teacher 0.958333 / 0.929167) are citations for comparison only; this run evaluates a different capacity treatment.",
    ]
    timing = {
        "decode_rows": len(rows), "train_rows": len(train), "dev_rows": len(dev),
        "feature_extraction_seconds": t_features_end - t_features_start,
        "teacher_soft_label_seconds": t_soft_end - t_soft_start,
        "training_seconds": t_train_end - t_train_start,
        "training_seconds_by_width": {f"hidden{w}": per_width_training[w]["training_seconds"] for w in widths},
        "evaluation_seconds": t_eval_end - t_eval_start,
        "latency_measurement_seconds": t_latency_end - t_latency_start,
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
        "epochs": int(args.epochs), "epochs_completed": int(args.epochs),
        "optimizer_steps_per_width": {f"hidden{w}": per_width_training[w]["optimizer_steps"] for w in widths},
        "batch_size": int(args.batch),
        "hidden_widths": [int(w) for w in widths],
        "dropout": float(args.dropout),
        "class_weight": [1.0, float(args.query_weight)], "query_weight": float(args.query_weight),
        "label_smoothing": float(args.label_smoothing),
        "variants_per_train_row": int(args.variants),
        "variants_per_row": int(args.variants),
        "train_corruption": {
            "rng": "random.Random(seed + 991)", "base_seed": int(args.seed),
            "kind_rule": "j % 4 for j in range(variants) -> [0 deletion, 1 uh substitution, 2 half prefix, 3 local repetition]",
            "kinds": ["0=bounded random word deletion", "1=replace one word with uh", "2=half prefix", "3=local word repetition"],
            "one_word_rule": "append noise when kind%2 else unchanged",
            "corrupt_kind_cycle": "j % 4",
        },
        "eval_corruption": {
            "rng": "random.Random(corrupt_seed + 991)", "corrupt_seed": int(args.corrupt_seed),
            "kind_rule": "i % 4 by validation row order",
            "kinds": ["0=bounded random word deletion", "1=replace one word with uh", "2=half prefix", "3=local word repetition"],
            "one_word_rule": "append noise when kind%2 else unchanged",
            "corrupt_kind_cycle": "i % 4",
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
        "selection": "fixed predeclared hyperparameters; no validation-based hyperparameter/threshold/early-stopping selection; both widths trained completely",
        "teacher_head_count": len(teachers), "teacher_aggregation": "average_probabilities",
        "teacher_soft_labels": "average of 6 teacher softmax probability vectors on the same train features and train corruption variants; shared by hidden256 and hidden384 students",
        "teacher_eval_mode": all(not t.training for t in teachers),
        "teacher_load_weights_only": True,
        "student_train_mode_during_training": True,
        "student_eval_mode_before_metrics": True,
        "student_eval_mode": "all width heads .eval() before metrics",
        "shared_features_and_teacher_soft_labels": True,
        "width_training": "both width heads constructed and trained sequentially in one process (hidden256 then hidden384), each with seed_all(seed) before construction and before its epoch loop; same training rows, corruption variants and teacher soft labels; no width-specific data or hyperparameters",
        "width_initialization": "torch.manual_seed(seed) reset before each head construction; under identical RNG, lower-width weights are prefix-compatible with higher-width weights",
        "encoders_frozen": True,
        "random_seeding": {"python_random_seed": int(args.seed), "torch_seed": int(args.seed), "torch_cuda_manual_seed_all": int(args.seed) if torch.cuda.is_available() else None},
        "checkpoints": {f"hidden{w}": {"filename": checkpoint_records[w]["filename"], "bytes": int(checkpoint_records[w]["bytes"]), "sha256": checkpoint_records[w]["sha256"], "keys": checkpoint_records[w]["keys"]} for w in widths},
        "trainable_parameters": {**{f"student_head_hidden{w}": int(sum(p.numel() for p in heads[w].parameters())) for w in widths}, "audio_encoder": 0, "text_encoder": 0, "teacher_heads": 0},
    }
    features_payload = {
        "audio": "WhisperFeatureExtractor(padding=max_length, truncation=True, max_length=480000, return_attention_mask=True); WhisperForConditionalGeneration.generate(max_new_tokens=64, language=english, task=transcribe); batch_decode(skip_special_tokens=True); asr.model.encoder(feats).last_hidden_state.mean(1).float()",
        "text": f"AutoTokenizer(text_model); DistilBERT last_hidden_state attention-mask weighted mean pooling; max_length=128; text batch size={args.text_batch}",
        "head": {f"hidden{w}": f"LayerNorm(1536) -> Linear(1536,{w}) -> GELU -> Dropout({args.dropout:.2f}) -> Linear({w},2), eval mode at evaluation" for w in widths},
        "joint": "[audio(768), text(768)] concatenation",
        "feature_dim": 1536,
        "decode_batch": int(args.decode_batch), "text_batch": int(args.text_batch),
        "decoder_transcripts": "Whisper generate offline in batches, not streaming",
        "encoders_frozen": True,
        "teacher_soft_labels": "top6 average-probability soft labels computed once from the same clean and 3 training-corruption feature tensors and reused for both student widths",
    }
    payload = {
        "schema": SCHEMA,
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley",
        "license": "CC BY 4.0",
        "audio_model": args.audio_model, "text_model": args.text_model,
        "encoders_frozen": True,
        "seed": int(args.seed), "corrupt_seed": int(args.corrupt_seed),
        "hidden_widths": [int(w) for w in widths],
        "hidden_units": [int(w) for w in widths],
        "classes": CLASSES,
        "rows_total": len(rows), "train_rows": len(train), "dev_rows": len(dev),
        "non_overlap_rows": len(non_idx), "overlap_rows": overlap_count,
        "rows": {"total": len(rows), "train": len(train), "validation": len(dev), "non_overlap": len(non_idx), "overlap": overlap_count},
        "feature_dim": 1536,
        "features": features_payload,
        "feature_pipeline": features_payload,
        "variants_per_row": int(args.variants),
        "variants": variants_payload,
        "teacher_definition": {
            "aggregation": "average_probabilities", "aggregation_description": "mean over teacher softmax probability vectors (not logits)",
            "teacher_count": len(teacher_meta), "families": TEACHER_FAMILIES, "expected_hidden_units": TEACHER_HIDDEN,
            "members": teacher_meta, "all_eval_mode": all(not t.training for t in teachers),
            "all_loaded_with_weights_only": True,
            "manifest_schema": manifest.get("schema"), "manifest_sha256": sha256_bytes(manifest_raw),
        },
        "training": training_payload,
        "teacher_top6_metrics": top6_entry,
        "teacher_best_single_metrics": best_single_payload,
        "teacher_best_clean_single_metrics": best_clean_payload,
        "teacher_best_corrupt_single_metrics": best_corrupt_payload,
        "teacher_single_head_metrics": single_entries,
        "comparison": contrast,
        "quoted_previous_4seed_192": quoted_previous,
        "quoted_v5_237_238": quoted_v5,
        "published_reference": published_ref,
        "contract": contract,
        "limitations": limitations,
        "timing": timing,
        "device": device_info,
        "data_sha256": sha256_bytes(raw),
        "audio_integrity": {**audio_integrity, "jsonl_declared_audio_sha256_joined_sha256": sha256_text(audio_hashes_joined), "unique_audio_files": len({r["audio_path"] for r in rows})},
        "transcript_sha256": transcript_hashes,
        "asr_empty_rows": sum(not x.strip() for x in train_texts + dev_texts),
    }
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n")
    summary = {
        "schema": SCHEMA, "out": str(args.out), "seed": int(args.seed), "corrupt_seed": int(args.corrupt_seed),
        "variants": {
            f"hidden{w}": {
                "clean_accuracy": student_metrics[w]["clean"]["accuracy"], "clean_macro_f1": student_metrics[w]["clean"]["macro_f1"],
                "corrupt_accuracy": student_metrics[w]["corrupt"]["accuracy"], "corrupt_macro_f1": student_metrics[w]["corrupt"]["macro_f1"],
                "selective_0.70_clean": student_metrics[w]["clean"]["selective"]["0.70"],
                "selective_0.70_corrupt": student_metrics[w]["corrupt"]["selective"]["0.70"],
                "p95_ms": student_latency[w]["p95_ms"], "checkpoint_bytes": checkpoint_records[w]["bytes"],
                "checkpoint_sha256": checkpoint_records[w]["sha256"], "parameter_count": variants_payload[f"hidden{w}"]["parameter_count"],
                "eval_mode_before_metrics": variants_payload[f"hidden{w}"]["eval_mode_before_metrics"],
            } for w in widths
        },
        "teacher_top6": {"clean_accuracy": top6_clean["accuracy"], "corrupt_accuracy": top6_corrupt["accuracy"], "p95_ms": top6_latency["p95_ms"], "total_checkpoint_bytes": top6_total_bytes},
        "teacher_best_single": {"name": best_single["name"], "seed": best_single["seed"], "clean_accuracy": best_single["clean"]["accuracy"], "corrupt_accuracy": best_single["corrupt"]["accuracy"], "p95_ms": best_single["latency"]["p95_ms"]},
        "student_eval_mode_before_metrics": all(not h.training for h in heads.values()), "teacher_eval_mode": all(not t.training for t in teachers),
        "wall_seconds_total": timing["wall_seconds_total"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True), flush=True)

if __name__ == "__main__":
    main()