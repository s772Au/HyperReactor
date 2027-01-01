"""Train a rank-32 AMI fusion head with held-out coverage-constrained calibration.

The frozen Whisper-small and multilingual DistilBERT encoders produce a 1536-dimensional
feature. Training uses ES2008a only, scalar temperature and threshold calibration use
IS1000a, and ES2008b is a completely meeting-held-out evaluation. The head remains
query/none only, overlap rows abstain, and no Host effect is authorized.
"""
from __future__ import annotations
import argparse, hashlib, json, math, random, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperModel

CLASSES = ["none", "query"]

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

def choose_threshold(probs, rows, truth, target_coverage):
    # Constrain calibration to retain at least the requested non-overlap coverage.
    # Among feasible thresholds, maximize selective accuracy, then choose the closest
    # achieved coverage to the target. This makes the coverage/quality trade-off explicit.
    non = [i for i, r in enumerate(rows) if not r["overlap"]]
    pred = [CLASSES[int(x)] for x in probs.argmax(1).cpu().tolist()]
    conf = probs.max(1).values.cpu().tolist()
    candidates = []
    for threshold in [0.50 + 0.01 * i for i in range(50)]:
        kept = [i for i in non if conf[i] >= threshold]
        score = accuracy(kept, truth, pred)
        coverage = len(kept) / len(non) if non else 0.0
        if coverage + 1e-12 >= target_coverage:
            candidates.append((score if score is not None else -1.0, -abs(coverage-target_coverage), -threshold, threshold, score, coverage, len(kept)))
    if not candidates:
        threshold = 0.50
        kept = [i for i in non if conf[i] >= threshold]
        return threshold, accuracy(kept, truth, pred), len(kept)/len(non) if non else 0.0, len(kept)
    best = max(candidates)
    return best[3], best[4], best[5], best[6]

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
    p.add_argument("--target-coverage", type=float, default=0.50)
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
    head = nn.Sequential(nn.LayerNorm(tx.shape[-1]), nn.Linear(tx.shape[-1], 32), nn.GELU(), nn.Dropout(.10), nn.Linear(32, 2)).to(device)
    opt = torch.optim.AdamW(head.parameters(), lr=.002, weight_decay=.02)
    for _ in range(args.epochs):
        for idx in torch.randperm(len(ty), device=device).split(32):
            opt.zero_grad(set_to_none=True)
            loss = nn.functional.cross_entropy(head(tx[idx]), ty[idx], label_smoothing=.02)
            loss.backward()
            opt.step()
    with torch.inference_mode():
        calibration_logits = head(cx)
        eval_logits = head(ex)
    temperature = calibrate_temperature(calibration_logits.detach(), cy)
    with torch.inference_mode():
        calibration_probs = (calibration_logits / temperature).softmax(-1)
        eval_probs = (eval_logits / temperature).softmax(-1)
    calibration_truth = [r["decision_label"] for r in calibration]
    threshold, cal_sel_acc, cal_cov, cal_sel_rows = choose_threshold(calibration_probs, calibration, calibration_truth, args.target_coverage)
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
        "schema": "hyperreactor.ami-real-duplex-rank32-coverage50-tempcal-heldout/1",
        "source": "AMI manual annotations v1.6.2 plus Mix-Headset WAV; meeting-held-out rank32 bottleneck scalar temperature plus coverage-constrained threshold calibration",
        "license": "CC BY 4.0", "audio_model": args.audio_model, "text_model": args.text_model, "seed": args.seed,
        "rows_total": len(rows), "train_rows": len(train), "calibration_rows": len(calibration), "eval_rows": len(evaluation), "classes": CLASSES,
        "meeting_split": {"train": train_meetings, "calibration": calibration_meetings, "eval": eval_meetings},
        "calibration": {"temperature": temperature, "threshold": threshold, "target_coverage": args.target_coverage, "selective_accuracy": cal_sel_acc, "selective_coverage_over_non_overlap": cal_cov, "selective_rows": cal_sel_rows},
        "metrics": {"all_accuracy": accuracy(range(len(evaluation)), eval_truth, eval_pred), "all_macro_f1": macro_f1(eval_truth, eval_pred), "non_overlap_rows": len(non), "non_overlap_accuracy": accuracy(non, eval_truth, eval_pred), "overlap_rows": len(ov), "overlap_forced_abstain_rate": 1.0, "threshold": threshold, "selective_rows": len(kept), "selective_coverage_over_non_overlap": len(kept) / len(non) if non else None, "selective_accuracy": accuracy(kept, eval_truth, eval_pred), "confusion": [[sum(eval_truth[i] == a and eval_pred[i] == b for i in range(len(evaluation))) for b in CLASSES] for a in CLASSES], "p95_ms_head_only": ts[int(.95 * len(ts)) - 1] / 1e6},
        "contract": {"query_or_none_only": True, "overlap_status": "abstain", "fusion_head": "rank32 bottleneck dropout0.10 scalar temperature plus coverage-constrained threshold calibration", "stop_mapping": "none", "redirect_mapping": "none", "execution_authorized": False, "effect_invoked": False, "trigger_replay": "not run in this head-only wave"},
        "data_sha256": hashlib.sha256(raw).hexdigest(), "source_audio_sha256": {m: hashlib.sha256((Path(args.audio_root) / m / "audio" / f"{m}.Mix-Headset.wav").read_bytes()).hexdigest() for m in meetings}, "train_seconds": time.perf_counter() - started, "device": str(device),
        "limitations": ["Training, temperature and coverage-constrained threshold calibration and evaluation use disjoint AMI meetings (ES2008a, IS1000a, ES2008b).", "AMI acts are conservatively mapped to query/none and do not represent HyperReactor stop or redirect labels.", "Whisper decoding and feature extraction are offline and batched.", "This head-only wave does not run a separate Trigger replay or measure receipt ordering."]
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    torch.save({"schema": payload["schema"], "classes": CLASSES, "temperature": temperature, "threshold": threshold, "state_dict": head.state_dict()}, args.out.with_suffix(".pt"))
    payload["checkpoint_sha256"] = hashlib.sha256(args.out.with_suffix(".pt").read_bytes()).hexdigest()
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))

if __name__ == "__main__":
    main()



