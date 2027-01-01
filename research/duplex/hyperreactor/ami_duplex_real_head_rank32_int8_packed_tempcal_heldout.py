"""Train a rank-32 bottleneck AMI fusion head with held-out temperature calibration.

The frozen Whisper-small and multilingual DistilBERT encoders produce a 1536-dimensional
feature. Training uses ES2008a only, scalar temperature and threshold calibration use
IS1000a, and ES2008b is a completely meeting-held-out evaluation. The head remains
query/none only, overlap rows abstain, and no Host effect is authorized.
"""
from __future__ import annotations
import argparse, hashlib, json, math, random, time, wave
from pathlib import Path
import torch
import torch.nn.functional as F
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperModel

CLASSES = ["none", "query"]

class PackedLinear(nn.Module):
    """Packed int8 linear using torch._int_mm with per-row activation scales."""
    def __init__(self, in_features, out_features, device=None):
        super().__init__()
        self.in_features = in_features
        self.out_features = out_features
        self.padded_out = ((out_features + 7) // 8) * 8
        self.register_buffer("qweight", torch.zeros((self.padded_out, in_features), dtype=torch.int8, device=device))
        self.register_buffer("scale", torch.ones(self.padded_out, dtype=torch.float32, device=device))
        self.register_buffer("bias", torch.zeros(self.padded_out, dtype=torch.float32, device=device))
    @classmethod
    def from_linear(cls, linear):
        out_features, in_features = linear.weight.shape
        layer = cls(in_features, out_features, linear.weight.device)
        weight = linear.weight.detach().float()
        scale = weight.abs().amax(dim=1).clamp_min(1e-8) / 127.0
        layer.qweight[:out_features].copy_(torch.round(weight / scale.unsqueeze(1)).clamp(-127, 127).to(torch.int8))
        layer.scale[:out_features].copy_(scale)
        if linear.bias is not None:
            layer.bias[:out_features].copy_(linear.bias.detach().float())
        return layer
    def forward(self, x):
        x2 = x.reshape(-1, self.in_features)
        if not hasattr(torch, "_int_mm"):
            weight = self.qweight.float() * self.scale.unsqueeze(1)
            y = F.linear(x2, weight[:self.out_features].to(dtype=x.dtype), self.bias[:self.out_features].to(dtype=x.dtype))
            return y.reshape(*x.shape[:-1], self.out_features)
        a_scale = x2.abs().amax(dim=1, keepdim=True).clamp_min(1e-8) / 127.0
        qx = torch.round(x2 / a_scale).clamp(-127, 127).to(torch.int8)
        rows = qx.shape[0]
        if rows < 17:
            padded = torch.zeros((17, qx.shape[1]), dtype=torch.int8, device=qx.device)
            padded[:rows] = qx
            qi = torch._int_mm(padded, self.qweight.t().contiguous())[:rows]
        else:
            qi = torch._int_mm(qx, self.qweight.t().contiguous())
        y = qi.float() * a_scale * self.scale.unsqueeze(0) + self.bias.unsqueeze(0)
        return y[:, :self.out_features].to(dtype=x.dtype).reshape(*x.shape[:-1], self.out_features)

def load_waves(root: Path, meetings):
    out = {}
    for meeting in meetings:
        p = root / meeting / "audio" / f"{meeting}.Mix-Headset.wav"
        with wave.open(str(p), "rb") as f:
            if f.getnchannels() != 1 or f.getframerate() != 16000 or f.getsampwidth() != 2:
                raise ValueError(f"unsupported wav {p}")
            data = f.readframes(f.getnframes())
        out[meeting] = torch.frombuffer(data, dtype=torch.int16).clone().float() / 32768.0
    return out

def macro_f1(truth, pred):
    scores = []
    for c in CLASSES:
        tp = sum(a == c and b == c for a, b in zip(truth, pred))
        fp = sum(a != c and b == c for a, b in zip(truth, pred))
        fn = sum(a == c and b != c for a, b in zip(truth, pred))
        precision = tp / max(1, tp + fp)
        recall = tp / max(1, tp + fn)
        scores.append(2 * precision * recall / max(1e-12, precision + recall))
    return sum(scores) / len(scores)

def accuracy(ix, truth, pred):
    return sum(truth[i] == pred[i] for i in ix) / len(ix) if ix else None

def calibrate_temperature(logits, labels):
    # Materialize normal tensors because encoder outputs were made under inference_mode.
    logits = logits.detach().clone()
    labels = labels.detach().clone()
    # Fit a scalar temperature on the disjoint calibration meeting only.
    log_temp = nn.Parameter(torch.zeros((), device=logits.device))
    opt = torch.optim.LBFGS([log_temp], lr=0.25, max_iter=80, line_search_fn="strong_wolfe")
    def closure():
        opt.zero_grad(set_to_none=True)
        loss = nn.functional.cross_entropy(logits / log_temp.exp().clamp(0.05, 20.0), labels)
        loss.backward()
        return loss
    opt.step(closure)
    return float(log_temp.exp().clamp(0.05, 20.0).detach().cpu())

def choose_threshold(probs, rows, truth):
    non = [i for i, r in enumerate(rows) if not r["overlap"]]
    best = None
    for threshold in [0.50 + 0.01 * i for i in range(46)]:
        conf = probs.max(1).values.cpu().tolist()
        kept = [i for i in non if conf[i] >= threshold]
        score = accuracy(kept, truth, [CLASSES[int(x)] for x in probs.argmax(1).cpu().tolist()])
        coverage = len(kept) / len(non) if non else 0.0
        key = (-1.0 if score is None else score, coverage, -threshold)
        if best is None or key > best[0]:
            best = (key, threshold, score, coverage, len(kept))
    return best[1], best[2], best[3], best[4]

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--audio-model", required=True)
    p.add_argument("--text-model", required=True)
    p.add_argument("--audio-root", required=True)
    p.add_argument("--jsonl", required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--device", default="cuda:0")
    p.add_argument("--seed", type=int, default=231)
    p.add_argument("--epochs", type=int, default=45)
    p.add_argument("--batch", type=int, default=8)
    p.add_argument("--train-meetings", default="ES2008a")
    p.add_argument("--calibration-meeting", default="IS1000a")
    p.add_argument("--eval-meeting", default="ES2008b")
    args = p.parse_args()
    if args.out.exists():
        raise SystemExit("output exists")
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    device = torch.device(args.device)
    started = time.perf_counter()
    raw = Path(args.jsonl).read_bytes()
    rows = [json.loads(x) for x in raw.decode("utf-8").splitlines() if x.strip()]
    train_meetings = [x for x in args.train_meetings.split(",") if x]
    calibration_meetings = [x for x in args.calibration_meeting.split(",") if x]
    eval_meetings = [x for x in args.eval_meeting.split(",") if x]
    groups = [set(train_meetings), set(calibration_meetings), set(eval_meetings)]
    if any(not x for x in groups) or groups[0] & groups[1] or groups[0] & groups[2] or groups[1] & groups[2]:
        raise ValueError("train/calibration/eval meetings must be non-empty and disjoint")
    train = [r for r in rows if r["meeting"] in groups[0]]
    calibration = [r for r in rows if r["meeting"] in groups[1]]
    evaluation = [r for r in rows if r["meeting"] in groups[2]]
    if not train or not calibration or not evaluation:
        raise ValueError("meeting split produced an empty partition")
    meetings = sorted({r["meeting"] for r in rows})
    waves = load_waves(Path(args.audio_root), meetings)
    extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True)
    audio = WhisperModel.from_pretrained(args.audio_model, local_files_only=True).to(device).eval()
    tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True)
    textenc = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for enc in (audio, textenc):
        for q in enc.parameters():
            q.requires_grad_(False)
    def embed(items):
        vals = []
        with torch.inference_mode():
            for st in range(0, len(items), args.batch):
                group = items[st:st + args.batch]
                waves_batch = []
                for r in group:
                    x = waves[r["meeting"]]
                    a = max(0, int(float(r["start_sec"]) * 16000) - 1600)
                    b = min(len(x), int(float(r["end_sec"]) * 16000) + 1600)
                    clip = x[a:b] if b > a else torch.zeros(1600)
                    waves_batch.append(clip.numpy())
                ai = extractor(waves_batch, sampling_rate=16000, return_tensors="pt").input_features.to(device)
                ah = audio.encoder(ai).last_hidden_state.mean(1).float()
                ti = tokenizer([r["text"] for r in group], padding=True, truncation=True, max_length=128, return_tensors="pt")
                ti = {k: v.to(device) for k, v in ti.items()}
                th = textenc(**ti).last_hidden_state
                mask = ti["attention_mask"].unsqueeze(-1).float()
                th = ((th * mask).sum(1) / mask.sum(1).clamp_min(1)).float()
                vals.append(torch.cat([ah, th], dim=-1))
        return torch.cat(vals)
    tx, cx, ex = embed(train), embed(calibration), embed(evaluation)
    ty = torch.tensor([CLASSES.index(r["decision_label"]) for r in train], device=device)
    cy = torch.tensor([CLASSES.index(r["decision_label"]) for r in calibration], device=device)
    float_head = nn.Sequential(nn.LayerNorm(tx.shape[-1]), nn.Linear(tx.shape[-1], 32), nn.GELU(), nn.Dropout(.10), nn.Linear(32, 2)).to(device)
    opt = torch.optim.AdamW(float_head.parameters(), lr=.002, weight_decay=.02)
    for _ in range(args.epochs):
        for idx in torch.randperm(len(ty), device=device).split(32):
            opt.zero_grad(set_to_none=True)
            loss = nn.functional.cross_entropy(float_head(tx[idx]), ty[idx], label_smoothing=.02)
            loss.backward()
            opt.step()
    quant_head = nn.Sequential(nn.LayerNorm(tx.shape[-1]), PackedLinear.from_linear(float_head[1]), nn.GELU(), nn.Dropout(.10), PackedLinear.from_linear(float_head[4])).to(device)
    quant_head[0].load_state_dict(float_head[0].state_dict())
    quant_head.train(float_head.training)
    checkpoint_state = {k: v.detach().cpu() for k, v in quant_head.state_dict().items()}
    # Keep packed int8 layers resident for the runtime path.
    head = quant_head
    with torch.inference_mode():
        calibration_logits = head(cx)
        eval_logits = head(ex)
    temperature = calibrate_temperature(calibration_logits.detach(), cy)
    with torch.inference_mode():
        calibration_probs = (calibration_logits / temperature).softmax(-1)
        eval_probs = (eval_logits / temperature).softmax(-1)
    calibration_truth = [r["decision_label"] for r in calibration]
    threshold, cal_sel_acc, cal_cov, cal_sel_rows = choose_threshold(calibration_probs, calibration, calibration_truth)
    eval_truth = [r["decision_label"] for r in evaluation]
    eval_pred = [CLASSES[int(x)] for x in eval_probs.argmax(1).cpu().tolist()]
    eval_conf = eval_probs.max(1).values.cpu().tolist()
    non = [i for i, r in enumerate(evaluation) if not r["overlap"]]
    ov = [i for i, r in enumerate(evaluation) if r["overlap"]]
    kept = [i for i in non if eval_conf[i] >= threshold]
    probe = ex[:1]
    for _ in range(20):
        head(probe)
    if device.type == "cuda":
        torch.cuda.synchronize(device)
    ts = []
    for _ in range(200):
        t = time.perf_counter_ns(); head(probe)
        if device.type == "cuda": torch.cuda.synchronize(device)
        ts.append(time.perf_counter_ns() - t)
    ts.sort()
    payload = {
        "schema": "hyperreactor.ami-real-duplex-rank32-int8-packed-tempcal-heldout/1",
        "source": "AMI manual annotations v1.6.2 plus Mix-Headset WAV; meeting-held-out rank32 per-channel packed int8 torch._int_mm scalar temperature calibration",
        "license": "CC BY 4.0", "audio_model": args.audio_model, "text_model": args.text_model, "seed": args.seed,
        "rows_total": len(rows), "train_rows": len(train), "calibration_rows": len(calibration), "eval_rows": len(evaluation), "classes": CLASSES,
        "meeting_split": {"train": train_meetings, "calibration": calibration_meetings, "eval": eval_meetings},
        "calibration": {"temperature": temperature, "threshold": threshold, "selective_accuracy": cal_sel_acc, "selective_coverage_over_non_overlap": cal_cov, "selective_rows": cal_sel_rows},
        "metrics": {"all_accuracy": accuracy(range(len(evaluation)), eval_truth, eval_pred), "all_macro_f1": macro_f1(eval_truth, eval_pred), "non_overlap_rows": len(non), "non_overlap_accuracy": accuracy(non, eval_truth, eval_pred), "overlap_rows": len(ov), "overlap_forced_abstain_rate": 1.0, "threshold": threshold, "selective_rows": len(kept), "selective_coverage_over_non_overlap": len(kept) / len(non) if non else None, "selective_accuracy": accuracy(kept, eval_truth, eval_pred), "confusion": [[sum(eval_truth[i] == a and eval_pred[i] == b for i in range(len(evaluation))) for b in CLASSES] for a in CLASSES], "p95_ms_head_only": ts[int(.95 * len(ts)) - 1] / 1e6},
        "contract": {"query_or_none_only": True, "overlap_status": "abstain", "fusion_head": "rank32 per-channel packed int8 torch._int_mm dropout0.10 scalar temperature calibration", "stop_mapping": "none", "redirect_mapping": "none", "execution_authorized": False, "effect_invoked": False, "trigger_replay": "not run in this head-only wave"},
        "data_sha256": hashlib.sha256(raw).hexdigest(), "source_audio_sha256": {m: hashlib.sha256((Path(args.audio_root) / m / "audio" / f"{m}.Mix-Headset.wav").read_bytes()).hexdigest() for m in meetings}, "train_seconds": time.perf_counter() - started, "device": str(device),
        "packed_backend": "torch._int_mm" if hasattr(torch, "_int_mm") else "float_fallback",
        "limitations": ["Training, temperature and threshold calibration and evaluation use disjoint AMI meetings (ES2008a, IS1000a, ES2008b).", "AMI acts are conservatively mapped to query/none and do not represent HyperReactor stop or redirect labels.", "Whisper decoding and feature extraction are offline and batched.", "This head-only wave does not run a separate Trigger replay or measure receipt ordering."]
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    torch.save({"schema": payload["schema"], "classes": CLASSES, "temperature": temperature, "threshold": threshold, "state_dict": checkpoint_state}, args.out.with_suffix(".pt"))
    payload["checkpoint_sha256"] = hashlib.sha256(args.out.with_suffix(".pt").read_bytes()).hexdigest()
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))

if __name__ == "__main__":
    main()







