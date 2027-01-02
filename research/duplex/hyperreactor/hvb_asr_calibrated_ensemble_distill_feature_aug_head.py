"""Training-time fused-feature augmentation hypothesis wave for SLUE-HVB top6 distillation.

Predeclared variants (both fixed to 192-hidden single heads, variants=3, all base
distill hyperparameters unchanged):
  - feat_noise_005: additive zero-mean isotropic Gaussian noise std=0.05 on the
    1536-d fused feature input before the head, resampled per minibatch/view.
  - feat_dropout_010: elementwise feature dropout p=0.10 with inverted scaling
    mask/(1-p) on the same 1536-d fused feature input, resampled per minibatch/view.
Augmentation is active only in training (head.train()) on both clean and corrupt
training views; inference/evaluation runs in .eval() with no augmentation.
One GPU run trains both variants sequentially from shared features and shared
teacher soft labels, saving one checkpoint per variant.
"""
from __future__ import annotations
import argparse, hashlib, json, math, random, re, time, wave
from collections import Counter
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES = ["none", "query"]
SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-feature-aug/1"
THRESHOLDS = [0.70, 0.85]
GRID = [0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.90]
TEACHER_FAMILIES = ["retry3", "consistency", "weight2"]
TEACHER_HIDDEN = 192
HIDDEN_UNITS = 192
PARAMETER_COUNT_192 = 298562
AUG_VARIANTS = ["feat_noise_005", "feat_dropout_010"]
AUG_SEED_OFFSETS = {"feat_noise_005": 501, "feat_dropout_010": 502}
EXPECTED_TEACHER_SHAPES = {
    "0.weight": (1536,), "0.bias": (1536,),
    "1.weight": (TEACHER_HIDDEN, 1536), "1.bias": (TEACHER_HIDDEN,),
    "4.weight": (2, TEACHER_HIDDEN), "4.bias": (2,),
}
EXPECTED_STUDENT_KEYS = ["0.weight", "0.bias", "1.weight", "1.bias", "4.weight", "4.bias"]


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


def build_head(hidden, dropout):
    return nn.Sequential(
        nn.LayerNorm(1536),
        nn.Linear(1536, hidden),
        nn.GELU(),
        nn.Dropout(dropout),
        nn.Linear(hidden, 2),
    )


def augmentation_config(name):
    location = "student head input: fused 1536-d audio+text feature vector concatenation, before LayerNorm(1536) and Linear(1536,192)"
    views = ["clean", "corrupt_0", "corrupt_1", "corrupt_2"]
    base = {
        "name": name,
        "location": location,
        "applied_to": "student input fused feature vector (1536-d) before head LayerNorm",
        "applied_views": views,
        "applied_during_training_only": True,
        "applied_at_eval": False,
        "teacher_soft_labels_unaffected": True,
        "feature_extraction_unaffected": True,
        "resampled": "fresh i.i.d. random draw per student head input per minibatch, independently for the clean view and each of the 3 corrupt training views",
        "resampled_each_minibatch": True,
        "draws_per_minibatch": 4,
        "fresh_draw_per_view": True,
    }
    if name == "feat_noise_005":
        base.update({
            "kind": "gaussian_noise",
            "distribution": "zero-mean isotropic Gaussian N(0, std^2) per element",
            "mean": 0.0,
            "std": 0.05,
            "dropout_p": None,
            "keep_probability": None,
            "scaling": False,
            "scaling_formula": None,
            "implementation": "x_aug = x + std * torch.randn(x.shape, generator=dedicated_rng, device=x.device, dtype=x.dtype)",
            "scaling_note": "additive noise; no multiplicative scaling",
        })
    elif name == "feat_dropout_010":
        base.update({
            "kind": "feature_dropout",
            "distribution": "elementwise Bernoulli keep mask, keep probability 1-p=0.90",
            "mean": None,
            "std": None,
            "dropout_p": 0.10,
            "keep_probability": 0.90,
            "scaling": True,
            "scaling_description": "inverted dropout scaling mask/(1-p)",
            "scaling_formula": "mask/(1-p) with p=0.10, mask=(torch.rand(x.shape) >= p).to(x.dtype)",
            "implementation": "mask = (torch.rand(x.shape, generator=dedicated_rng, device=x.device, dtype=x.dtype) >= p).to(x.dtype); x_aug = x * mask / (1.0 - p)",
            "scaling_note": "Explicit elementwise feature dropout with inverted scaling mask/(1-p); torch.nn.functional.dropout is NOT called. In train mode this is equivalent to F.dropout(p=0.10) applied directly to the 1536-d fused feature input (expected magnitude preserved). Dropping without rescaling (x*mask) would scale the mean by 0.90; this wave uses mask/(1-p). The model's separate Dropout(0.10) layer after GELU is unchanged and inactive in eval mode.",
        })
    else:
        raise RuntimeError(f"unknown augmentation variant: {name}")
    return base


def augment_fused_features(x, cfg, generator):
    if cfg["kind"] == "gaussian_noise":
        noise = torch.randn(x.shape, generator=generator, device=x.device, dtype=x.dtype)
        return x + noise * float(cfg["std"])
    if cfg["kind"] == "feature_dropout":
        p = float(cfg["dropout_p"])
        mask = (torch.rand(x.shape, generator=generator, device=x.device, dtype=x.dtype) >= p).to(x.dtype)
        return x * mask / (1.0 - p)
    raise RuntimeError(f"unsupported augmentation kind: {cfg['kind']}")


def tensor_bytes_sha256(t):
    return hashlib.sha256(t.detach().cpu().contiguous().numpy().tobytes()).hexdigest()


def state_dict_sha256(state):
    h = hashlib.sha256()
    for k in sorted(state.keys()):
        h.update(k.encode())
        h.update(state[k].detach().cpu().contiguous().numpy().tobytes())
    return h.hexdigest()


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
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--device", default="cuda:0")
    ap.add_argument("--seed", type=int, default=241)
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
    args = ap.parse_args()
    if args.out.exists():
        raise SystemExit("output exists")
    if int(args.hidden) != HIDDEN_UNITS:
        raise RuntimeError(f"feature-aug hypothesis wave expects hidden={HIDDEN_UNITS}, got {args.hidden}")
    if int(args.variants) != 3:
        raise RuntimeError(f"feature-aug hypothesis wave expects variants=3, got {args.variants}")
    if int(args.epochs) != 35 or int(args.batch) != 32:
        raise RuntimeError(f"feature-aug hypothesis wave expects epochs=35 batch=32, got {args.epochs}/{args.batch}")
    device = torch.device(args.device)
    if device.type != "cuda" or not torch.cuda.is_available():
        raise RuntimeError(f"feature-aug hypothesis wave requires CUDA device, got {device}")
    started = time.perf_counter()
    seed_all(args.seed)
    variant_cfgs = {name: augmentation_config(name) for name in AUG_VARIANTS}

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
    for name in AUG_VARIANTS:
        seed_all(args.seed)
        heads[name] = build_head(args.hidden, args.dropout).to(device)
    seed_all(args.seed)
    initial_state = {name: {k: v.detach().cpu().clone() for k, v in heads[name].state_dict().items()} for name in AUG_VARIANTS}
    initial_sha = {name: state_dict_sha256(initial_state[name]) for name in AUG_VARIANTS}
    initial_identical = all(torch.equal(initial_state[AUG_VARIANTS[0]][k], initial_state[AUG_VARIANTS[1]][k]) for k in initial_state[AUG_VARIANTS[0]])
    if not initial_identical or initial_sha[AUG_VARIANTS[0]] != initial_sha[AUG_VARIANTS[1]]:
        raise RuntimeError("variant heads were not initialized identically")
    class_weight = torch.tensor([1.0, args.query_weight], device=device)
    loss_scale = 1.0 + args.kd_weight + args.variants * (args.corrupt_loss_weight + args.kd_weight + args.consistency_weight)
    per_variant_training = {}
    t_train_start = time.perf_counter()
    batches_per_epoch = (len(ty) + args.batch - 1) // args.batch
    expected_calls = args.epochs * batches_per_epoch * (1 + args.variants)
    expected_elements = args.epochs * len(ty) * (1 + args.variants) * 1536
    for name in AUG_VARIANTS:
        cfg = variant_cfgs[name]
        head = heads[name]
        seed_all(args.seed)
        opt = torch.optim.AdamW(head.parameters(), lr=args.lr, weight_decay=args.weight_decay)
        aug_seed = int(args.seed) * 1000 + int(AUG_SEED_OFFSETS[name])
        aug_gen = torch.Generator(device=device)
        aug_gen.manual_seed(aug_seed)
        rng_initial_sha = tensor_bytes_sha256(aug_gen.get_state())
        view_names = ["clean"] + [f"corrupt_{i}" for i in range(args.variants)]
        counts = {"calls": 0, "elements": 0, "by_view": {v: 0 for v in view_names}, "elements_by_view": {v: 0 for v in view_names}}
        def note_aug(x, view):
            counts["calls"] += 1
            counts["elements"] += int(x.numel())
            counts["by_view"][view] += 1
            counts["elements_by_view"][view] += int(x.numel())
        variant_t0 = time.perf_counter()
        steps = 0
        epochs_completed = 0
        for epoch in range(args.epochs):
            head.train()
            for idx in torch.randperm(len(ty), device=device).split(args.batch):
                opt.zero_grad(set_to_none=True)
                clean_in = augment_fused_features(tx[idx], cfg, aug_gen)
                note_aug(clean_in, "clean")
                clean_logits = head(clean_in)
                loss = nn.functional.cross_entropy(clean_logits, ty[idx], weight=class_weight, label_smoothing=args.label_smoothing)
                loss = loss + args.kd_weight * nn.functional.kl_div(clean_logits.log_softmax(-1), teacher_clean_probs[idx], reduction="batchmean")
                for vi in range(args.variants):
                    corrupt_in = augment_fused_features(train_corrupt_feats[idx, vi], cfg, aug_gen)
                    note_aug(corrupt_in, f"corrupt_{vi}")
                    corrupt_logits = head(corrupt_in)
                    loss = loss + args.corrupt_loss_weight * nn.functional.cross_entropy(corrupt_logits, ty[idx], weight=class_weight, label_smoothing=args.label_smoothing)
                    loss = loss + args.kd_weight * nn.functional.kl_div(corrupt_logits.log_softmax(-1), teacher_corrupt_probs[idx, vi], reduction="batchmean")
                    loss = loss + args.consistency_weight * nn.functional.kl_div(corrupt_logits.log_softmax(-1), clean_logits.detach().softmax(-1), reduction="batchmean")
                (loss / loss_scale).backward()
                opt.step()
                steps += 1
            epochs_completed += 1
        variant_t1 = time.perf_counter()
        head.eval()
        if head.training:
            raise RuntimeError(f"student head {name} was not switched to eval mode")
        rng_final_sha = tensor_bytes_sha256(aug_gen.get_state())
        if counts["calls"] != expected_calls or counts["elements"] != expected_elements:
            raise RuntimeError(f"augmentation draw count mismatch for {name}: calls={counts['calls']} expected={expected_calls}; elements={counts['elements']} expected={expected_elements}")
        if any(counts["by_view"][v] != args.epochs * batches_per_epoch for v in view_names):
            raise RuntimeError(f"augmentation per-view draw count mismatch for {name}: {counts['by_view']}")
        if rng_final_sha == rng_initial_sha:
            raise RuntimeError(f"augmentation RNG state did not advance for {name}")
        per_variant_training[name] = {
            "epochs": int(args.epochs), "epochs_completed": int(epochs_completed),
            "optimizer_steps": int(steps), "optimizer": "AdamW",
            "lr": float(args.lr), "weight_decay": float(args.weight_decay),
            "batch_size": int(args.batch), "training_seconds": variant_t1 - variant_t0,
            "batch_count_per_epoch": int(batches_per_epoch),
            "train_rows": len(train), "variants_per_train_row": int(args.variants),
            "initialization_seed_reset": int(args.seed), "training_rng_reset": int(args.seed),
            "eval_mode_after_training": not head.training,
            "augmentation": {
                **cfg,
                "teacher_soft_labels_modified": False,
                "feature_computation_modified": False,
                "rng_source": "dedicated torch.Generator on " + str(device) + " (independent from global Python/Torch/CUDA RNG streams used for initialization, minibatch permutations and model-internal Dropout)",
                "rng_seed": int(aug_seed),
                "rng_seed_formula": "seed * 1000 + offset; offset 501 for feat_noise_005, offset 502 for feat_dropout_010",
                "rng_initial_state_sha256": rng_initial_sha,
                "rng_final_state_sha256": rng_final_sha,
                "rng_state_advanced": rng_final_sha != rng_initial_sha,
                "draws_per_training_minibatch": 1 + int(args.variants),
                "views_drawn_per_minibatch": view_names,
                "fresh_draw_per_view_per_minibatch": True,
                "augmentation_calls": int(counts["calls"]),
                "augmented_elements": int(counts["elements"]),
                "augmentation_calls_by_view": dict(counts["by_view"]),
                "augmented_elements_by_view": dict(counts["elements_by_view"]),
                "expected_calls": int(expected_calls),
                "expected_elements": int(expected_elements),
                "calls_count_matches_expected": True,
                "eval_augmentation_applied": False,
            },
        }
        print(f"student {name} trained: epochs={args.epochs} steps={steps} hidden={args.hidden} eval_mode={not head.training} aug_calls={counts['calls']} aug_elements={counts['elements']} seconds={variant_t1 - variant_t0:.3f}", flush=True)
    t_train_end = time.perf_counter()
    if any(head.training for head in heads.values()):
        raise RuntimeError("all student heads must be in eval mode before evaluation")
    eval_aug_snapshot = {name: per_variant_training[name]["augmentation"]["augmentation_calls"] for name in AUG_VARIANTS}

    t_eval_start = time.perf_counter()
    with torch.inference_mode():
        student_probs = {}
        for name in AUG_VARIANTS:
            head = heads[name]
            if head.training:
                raise RuntimeError(f"student head {name} must be in eval mode before evaluation")
            assert not head.training, f"student head {name} must be in eval mode before metrics"
            # Evaluation uses the raw fused feature tensor directly; augment_fused_features is never called.
            student_probs[name] = {
                "clean": head(dx).softmax(-1),
                "corrupt": head(dev_cx).softmax(-1),
            }
        teacher_clean_dev_logits = torch.stack([h(dx) for h in teachers], dim=0)
        teacher_corrupt_dev_logits = torch.stack([h(dev_cx) for h in teachers], dim=0)
        teacher_top6_clean_probs = teacher_clean_dev_logits.softmax(-1).mean(0)
        teacher_top6_corrupt_probs = teacher_corrupt_dev_logits.softmax(-1).mean(0)
    t_eval_end = time.perf_counter()
    if any(head.training for head in heads.values()):
        raise RuntimeError("all student heads must remain in eval mode at metrics")
    for name in AUG_VARIANTS:
        if per_variant_training[name]["augmentation"]["augmentation_calls"] != eval_aug_snapshot[name]:
            raise RuntimeError(f"augmentation was unexpectedly invoked during evaluation for {name}")

    student_metrics = {}
    for name in AUG_VARIANTS:
        head = heads[name]
        assert not head.training, f"student head {name} must be in eval mode before metric computation"
        clean_block = metric_block(student_probs[name]["clean"], truth, non_idx, overlap_count)
        corrupt_block = metric_block(student_probs[name]["corrupt"], truth, non_idx, overlap_count)
        student_metrics[name] = {"clean": clean_block, "corrupt": corrupt_block}
        print(f"student {name} clean acc={clean_block['accuracy']:.6f} f1={clean_block['macro_f1']:.6f} corrupt acc={corrupt_block['accuracy']:.6f} f1={corrupt_block['macro_f1']:.6f}", flush=True)
    top6_clean = metric_block(teacher_top6_clean_probs, truth, non_idx, overlap_count)
    top6_corrupt = metric_block(teacher_top6_corrupt_probs, truth, non_idx, overlap_count)
    print(f"teacher_top6 clean acc={top6_clean['accuracy']:.6f} corrupt acc={top6_corrupt['accuracy']:.6f}", flush=True)

    checkpoint_records = {}
    args.out.parent.mkdir(parents=True, exist_ok=True)
    for name in AUG_VARIANTS:
        head = heads[name]
        assert not head.training
        pt_path = args.out.parent / f"result_{name}.pt"
        torch.save({
            "schema": SCHEMA, "classes": CLASSES,
            "state_dict": {k: v.detach().cpu() for k, v in head.state_dict().items()},
            "seed": int(args.seed), "hidden_units": int(args.hidden),
            "augmentation_variant": name,
            "augmentation_applied_at_inference": False,
        }, pt_path)
        data = pt_path.read_bytes()
        checkpoint_records[name] = {
            "path": pt_path,
            "filename": pt_path.name,
            "bytes": len(data),
            "sha256": sha256_bytes(data),
            "keys": ["schema", "classes", "state_dict", "seed", "hidden_units", "augmentation_variant", "augmentation_applied_at_inference"],
        }

    t_latency_start = time.perf_counter()
    probe = dx[:1].contiguous()
    student_latency = {}
    for name in AUG_VARIANTS:
        head = heads[name]
        assert not head.training
        student_latency[name] = measure_latency(lambda h=head: h(probe), device, f"student {name} head.forward(batch=1) in eval mode, no feature augmentation", False)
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
    published_ref = {"provided": False}
    if args.published_reference:
        prp = resolve_path(args.published_reference)
        pr_raw = prp.read_bytes()
        published_ref = json.loads(pr_raw.decode("utf-8"))
        published_ref["provided"] = True
        published_ref["reference_file_sha256"] = sha256_bytes(pr_raw)

    def delta_summary(student_block, teacher_block, name):
        return {
            "hidden_units": int(args.hidden),
            "augmentation_variant": name,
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
    for name in AUG_VARIANTS:
        head = heads[name]
        clean_block = student_metrics[name]["clean"]
        corrupt_block = student_metrics[name]["corrupt"]
        ck = checkpoint_records[name]
        lat = student_latency[name]
        param_count = int(sum(p.numel() for p in head.parameters()))
        state = head.state_dict()
        variants_payload[name] = {
            "augmentation_variant": name,
            "augmentation": per_variant_training[name]["augmentation"],
            "hidden_units": int(args.hidden),
            "architecture": f"LayerNorm(1536) -> Linear(1536,{args.hidden}) -> GELU -> Dropout({args.dropout:.2f}) -> Linear({args.hidden},2)",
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
            "eval_augmentation_applied": False,
            "training": per_variant_training[name],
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
        variant_comparison[name] = delta_summary(student_metrics[name], top6_entry, name)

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
        "Teacher heads were trained on the same 500-row training split used to distill both students; teacher soft labels and students share the same training rows, so teacher-student comparisons are not independent and carry same-source bias.",
        "Corruptions are bounded synthetic transcript perturbations (word deletion, neutral uh substitution, half-prefix truncation, local word repetition), not real microphone or streaming ASR errors.",
        "Decoder transcripts are generated offline in batches by Whisper generate, not from streaming decoding; latency measures only the student head on precomputed 1536-d features and excludes ASR/text encoders and feature construction.",
        "No cross-dataset or out-of-domain generalization was evaluated; results are limited to this SLUE-HVB slice (240 validation rows: 194 non-overlap, 46 overlap forced abstain).",
        "Evaluation is deterministic eval-mode (both variant heads .eval(); feature augmentation disabled; Dropout(0.10) inactive; torch.inference_mode) on the same eval features and corrupt seed; training-time feature augmentation and Dropout(0.10) are active only during optimization.",
        "Head-only latency is a single-process, single-GPU, single-run measurement per variant (20 warmup and 200 timed batch=1 CUDA forwards with torch.cuda.synchronize; student forward logits only, no augmentation, no aggregation) on precomputed 1536-d features; p95 values are subject to GPU clock/state and run-to-run noise and are not a multi-GPU or multi-process latency guarantee.",
        "Feature-augmentation hypothesis wave is predeclared and restricted to two variants feat_noise_005 (Gaussian noise std=0.05) and feat_dropout_010 (elementwise feature dropout p=0.10 with inverted scaling mask/(1-p)) applied to the shared 1536-d fused feature input; both heads are 192-hidden with variants=3, 35 epochs and all other hyperparameters fixed. No validation-based hyperparameter search, early stopping, threshold optimization, or variant selection was performed; thresholds 0.70/0.85 and the grid are descriptive and fixed.",
        "Both variant heads are initialized and trained sequentially in the same process from identical initial weights (Python/Torch/CUDA RNG reset to the run seed before each construction and before each variant epoch loop); augmentation draws use a separate dedicated seeded torch.Generator per variant so minibatch permutations and model-internal Dropout(0.10) streams stay controlled; reported training_seconds aggregates both variants.",
        "Only two seeds (241/242) are evaluated for each augmentation variant; each seed is a single GPU run, and no significance test or confidence interval is claimed. Findings are descriptive point estimates.",
        "Historical 192-hidden seeds 233-236 metrics in the quoted block are quoted from pre-existing local artifacts and are NOT recomputed by this run; SHAs identify each quoted result.json and checkpoint. The published 192 consistency heads were evaluated without head.eval() in their original artifacts and are not bitwise comparators here.",
        "The teacher best-single comparator is selected post-hoc by mean clean/corrupt accuracy among the 6 teacher heads on the same validation rows; it is not used for student tuning or deployment selection.",
        "Feature augmentation perturbs the 1536-d fused feature vector after audio/text encoding, not raw waveform or token inputs; only the two predeclared settings (noise std=0.05, dropout p=0.10 with mask/(1-p)) are evaluated and no other std/p value or augmentation type is claimed.",
        "Corrupt-gap shrinkage and candidate_standard/mixed_diagnostic labels are descriptive outcomes of a fixed post-hoc rule on the same validation split; if a gap did not shrink or the rule fails, the corresponding augmentation hypothesis is not supported by this wave. No causal or production-generalization claim is made.",
        "Outputs are offline, advisory, effect-free evidence for single-head feature-augmentation robustness only; no default model or contract was changed and execution is not authorized.",
        "Absolute preferences quoted from older waves (e.g. 4-seed mean 0.955208 clean / 0.918750 corrupt vs teacher 0.958333 / 0.929167) are citations for comparison only; this wave evaluates a training-time feature-augmentation treatment.",
    ]
    timing = {
        "decode_rows": len(rows), "train_rows": len(train), "dev_rows": len(dev),
        "feature_extraction_seconds": t_features_end - t_features_start,
        "teacher_soft_label_seconds": t_soft_end - t_soft_start,
        "training_seconds": t_train_end - t_train_start,
        "training_seconds_by_variant": {name: per_variant_training[name]["training_seconds"] for name in AUG_VARIANTS},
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
    aug_summary = {
        "enabled_during_training": True,
        "enabled_during_eval": False,
        "disabled_at_eval": True,
        "applied_to": "student input fused feature vector (1536-d audio+text concatenation) before LayerNorm(1536)/head; both clean and every corrupt training view",
        "not_applied_to": ["teacher inputs", "teacher soft labels", "feature extraction", "validation/evaluation features"],
        "teacher_soft_labels_unaffected": True,
        "feature_extraction_unaffected": True,
        "resampled_each_minibatch": True,
        "variants": {name: variant_cfgs[name] for name in AUG_VARIANTS},
        "rng": {
            "source": "dedicated torch.Generator per variant on " + str(device) + "; independent from global Python/Torch/CUDA RNG streams used for initialization, minibatch permutations and model-internal Dropout",
            "seed_formula": "seed * 1000 + offset; offset 501 for feat_noise_005, offset 502 for feat_dropout_010",
            "seeds_by_variant": {name: int(args.seed) * 1000 + int(AUG_SEED_OFFSETS[name]) for name in AUG_VARIANTS},
            "fresh_draw_per_head_input_per_minibatch": True,
            "views_per_minibatch": ["clean", "corrupt_0", "corrupt_1", "corrupt_2"],
            "draws_per_minibatch": 4,
        },
        "scaling_details": {
            "feat_noise_005": {"scaling": False, "note": "additive zero-mean Gaussian noise, no scaling"},
            "feat_dropout_010": {"scaling": True, "formula": "mask/(1-p)", "note": "inverted dropout scaling; equivalent to F.dropout(p=0.10) applied to the input feature tensor, F.dropout not called; zeroing without rescaling would scale the mean by 0.90"},
        },
        "initial_state_dict_identical_across_variants": bool(initial_identical),
        "initial_state_dict_sha256_by_variant": initial_sha,
        "variant_difference_only_augmentation": True,
        "control_design": "Both heads are 192-hidden with identical architecture and all non-augmentation hyperparameters; each is built after seed_all(seed) (identical initial weights) and its training loop begins after seed_all(seed); augmentation uses a variant-specific dedicated generator so global RNG streams are not shifted by augmentation draws.",
    }
    training_payload = {
        "optimizer": "AdamW", "lr": float(args.lr), "weight_decay": float(args.weight_decay),
        "epochs": int(args.epochs), "epochs_completed": int(args.epochs),
        "optimizer_steps_per_variant": {name: per_variant_training[name]["optimizer_steps"] for name in AUG_VARIANTS},
        "batch_size": int(args.batch),
        "hidden_units": int(args.hidden),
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
        "selection": "fixed predeclared hyperparameters; no validation-based hyperparameter/threshold/early-stopping/variant-selection; both variants trained completely",
        "teacher_head_count": len(teachers), "teacher_aggregation": "average_probabilities",
        "teacher_soft_labels": "average of 6 teacher softmax probability vectors on the same train features and train corruption variants; computed once and shared by feat_noise_005 and feat_dropout_010 students; unaffected by student feature augmentation",
        "teacher_eval_mode": all(not t.training for t in teachers),
        "teacher_load_weights_only": True,
        "student_train_mode_during_training": True,
        "student_eval_mode_before_metrics": True,
        "student_eval_mode": "both variant heads .eval() before metrics; feature augmentation disabled during evaluation; Dropout(0.10) inactive",
        "shared_features_and_teacher_soft_labels": True,
        "feature_augmentation": aug_summary,
        "variant_training": "both 192-hidden heads constructed and trained sequentially in one process (feat_noise_005 then feat_dropout_010), each with seed_all(seed) before construction and before its epoch loop; same training rows, corruption variants, features and teacher soft labels; only the training-time feature augmentation transform differs",
        "variant_initialization": "torch.manual_seed(seed) reset before each head construction; both heads start from identical weights (verified bitwise equal before training)",
        "encoders_frozen": True,
        "random_seeding": {
            "python_random_seed": int(args.seed), "torch_seed": int(args.seed),
            "torch_cuda_manual_seed_all": int(args.seed) if torch.cuda.is_available() else None,
            "augmentation_generators": {name: int(args.seed) * 1000 + int(AUG_SEED_OFFSETS[name]) for name in AUG_VARIANTS},
        },
        "checkpoints": {name: {"filename": checkpoint_records[name]["filename"], "bytes": int(checkpoint_records[name]["bytes"]), "sha256": checkpoint_records[name]["sha256"], "keys": checkpoint_records[name]["keys"]} for name in AUG_VARIANTS},
        "trainable_parameters": {**{f"student_head_{name}": int(sum(p.numel() for p in heads[name].parameters())) for name in AUG_VARIANTS}, "audio_encoder": 0, "text_encoder": 0, "teacher_heads": 0},
    }
    features_payload = {
        "audio": "WhisperFeatureExtractor(padding=max_length, truncation=True, max_length=480000, return_attention_mask=True); WhisperForConditionalGeneration.generate(max_new_tokens=64, language=english, task=transcribe); batch_decode(skip_special_tokens=True); asr.model.encoder(feats).last_hidden_state.mean(1).float()",
        "text": f"AutoTokenizer(text_model); DistilBERT last_hidden_state attention-mask weighted mean pooling; max_length=128; text batch size={args.text_batch}",
        "head": {name: f"LayerNorm(1536) -> Linear(1536,{args.hidden}) -> GELU -> Dropout({args.dropout:.2f}) -> Linear({args.hidden},2), eval mode at evaluation, no feature augmentation at evaluation" for name in AUG_VARIANTS},
        "joint": "[audio(768), text(768)] concatenation",
        "feature_dim": 1536,
        "decode_batch": int(args.decode_batch), "text_batch": int(args.text_batch),
        "decoder_transcripts": "Whisper generate offline in batches, not streaming",
        "encoders_frozen": True,
        "teacher_soft_labels": "top6 average-probability soft labels computed once from the same clean and 3 training-corruption feature tensors and reused for both student variants; student feature augmentation does not modify them",
        "feature_augmentation": aug_summary,
    }
    payload = {
        "schema": SCHEMA,
        "source": "ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley",
        "license": "CC BY 4.0",
        "audio_model": args.audio_model, "text_model": args.text_model,
        "encoders_frozen": True,
        "seed": int(args.seed), "corrupt_seed": int(args.corrupt_seed),
        "hidden_units": int(args.hidden),
        "classes": CLASSES,
        "rows_total": len(rows), "train_rows": len(train), "dev_rows": len(dev),
        "non_overlap_rows": len(non_idx), "overlap_rows": overlap_count,
        "rows": {"total": len(rows), "train": len(train), "validation": len(dev), "non_overlap": len(non_idx), "overlap": overlap_count},
        "feature_dim": 1536,
        "features": features_payload,
        "feature_pipeline": features_payload,
        "variants_per_row": int(args.variants),
        "augmentation": aug_summary,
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
        "schema": SCHEMA, "out": args.out.name, "seed": int(args.seed), "corrupt_seed": int(args.corrupt_seed),
        "hidden_units": int(args.hidden),
        "variants": {
            name: {
                "augmentation_variant": name,
                "clean_accuracy": student_metrics[name]["clean"]["accuracy"], "clean_macro_f1": student_metrics[name]["clean"]["macro_f1"],
                "corrupt_accuracy": student_metrics[name]["corrupt"]["accuracy"], "corrupt_macro_f1": student_metrics[name]["corrupt"]["macro_f1"],
                "selective_0.70_clean": student_metrics[name]["clean"]["selective"]["0.70"],
                "selective_0.70_corrupt": student_metrics[name]["corrupt"]["selective"]["0.70"],
                "selective_0.85_clean": student_metrics[name]["clean"]["selective"]["0.85"],
                "selective_0.85_corrupt": student_metrics[name]["corrupt"]["selective"]["0.85"],
                "p95_ms": student_latency[name]["p95_ms"], "p95_ms_head_only": student_latency[name]["p95_ms"],
                "checkpoint_bytes": checkpoint_records[name]["bytes"],
                "checkpoint_sha256": checkpoint_records[name]["sha256"],
                "parameter_count": variants_payload[name]["parameter_count"],
                "eval_mode_before_metrics": variants_payload[name]["eval_mode_before_metrics"],
                "augmentation_calls": per_variant_training[name]["augmentation"]["augmentation_calls"],
                "augmentation_elements": per_variant_training[name]["augmentation"]["augmented_elements"],
            } for name in AUG_VARIANTS
        },
        "teacher_top6": {"clean_accuracy": top6_clean["accuracy"], "corrupt_accuracy": top6_corrupt["accuracy"], "p95_ms": top6_latency["p95_ms"], "total_checkpoint_bytes": top6_total_bytes},
        "teacher_best_single": {"name": best_single["name"], "seed": best_single["seed"], "clean_accuracy": best_single["clean"]["accuracy"], "corrupt_accuracy": best_single["corrupt"]["accuracy"], "p95_ms": best_single["latency"]["p95_ms"]},
        "student_eval_mode_before_metrics": all(not h.training for h in heads.values()), "teacher_eval_mode": all(not t.training for t in teachers),
        "initial_state_dict_identical_across_variants": bool(initial_identical),
        "wall_seconds_total": timing["wall_seconds_total"],
    }
    print(json.dumps(summary, ensure_ascii=False, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
