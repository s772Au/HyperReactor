"""Train a frozen Whisper-small/DistilBERT compact hidden-128 head with transcript corruption consistency.

This private experiment keeps both encoders frozen and trains only a small
query/none fusion head.  Decoder transcripts are augmented with bounded word
drop, substitution, truncation and duplication variants.  The head is trained
to preserve its clean prediction under those perturbations, then evaluated on
clean and corrupted held-out transcripts.  It remains advisory-only.
"""
from __future__ import annotations
import argparse, hashlib, json, random, re, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES = ["none", "query"]

def read_wav(path: Path):
    with wave.open(str(path), "rb") as f:
        if f.getnchannels() != 1 or f.getframerate() != 16000 or f.getsampwidth() != 2:
            raise ValueError(f"unsupported wav {path}")
        return torch.frombuffer(f.readframes(f.getnframes()), dtype=torch.int16).clone().float() / 32768.0

def macro_f1(truth, pred):
    vals = []
    for c in CLASSES:
        tp = sum(a == c and b == c for a, b in zip(truth, pred)); fp = sum(a != c and b == c for a, b in zip(truth, pred)); fn = sum(a == c and b != c for a, b in zip(truth, pred))
        p = tp / max(1, tp + fp); r = tp / max(1, tp + fn); vals.append(2 * p * r / max(1e-12, p + r))
    return sum(vals) / len(vals)

def corrupt(text: str, rng: random.Random, kind: int) -> str:
    words = re.findall(r"\S+", text.strip())
    if not words:
        return text
    if len(words) == 1:
        return words[0] + (" noise" if kind % 2 else "")
    if kind == 0:  # bounded deletion
        keep = [w for i, w in enumerate(words) if i != rng.randrange(len(words))]
    elif kind == 1:  # substitute a neutral decoder-like token
        keep = list(words); keep[rng.randrange(len(keep))] = "uh"
    elif kind == 2:  # partial prefix
        keep = words[:max(1, len(words) // 2)]
    else:  # local repetition common in partial decoding
        i = rng.randrange(len(words)); keep = words[:i + 1] + [words[i]] + words[i + 1:]
    return " ".join(keep)

def main():
    ap = argparse.ArgumentParser(); ap.add_argument('--audio-model', required=True); ap.add_argument('--text-model', required=True); ap.add_argument('--audio-root', required=True); ap.add_argument('--jsonl', required=True); ap.add_argument('--out', type=Path, required=True); ap.add_argument('--device', default='cuda:0'); ap.add_argument('--seed', type=int, default=141); ap.add_argument('--epochs', type=int, default=35); ap.add_argument('--batch', type=int, default=32); ap.add_argument('--decode-batch', type=int, default=8); ap.add_argument('--threshold', type=float, default=.70); ap.add_argument('--variants', type=int, default=3); ap.add_argument('--query-weight', type=float, default=1.25); ap.add_argument('--hidden', type=int, default=128); args = ap.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); rng = random.Random(args.seed + 991); device = torch.device(args.device); started = time.perf_counter()
    raw = Path(args.jsonl).read_bytes(); rows = [json.loads(x) for x in raw.decode().splitlines() if x.strip()]; train = [r for r in rows if r['split'] == 'train']; dev = [r for r in rows if r['split'] == 'validation']
    extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True); processor = WhisperProcessor.from_pretrained(args.audio_model, local_files_only=True)
    asr = WhisperForConditionalGeneration.from_pretrained(args.audio_model, local_files_only=True).to(device).eval(); tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True); textenc = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for enc in (asr, textenc):
        for q in enc.parameters(): q.requires_grad_(False)
    def encode_audio(items):
        texts, audio_vecs = [], []
        with torch.inference_mode():
            for st in range(0, len(items), args.decode_batch):
                group = items[st:st + args.decode_batch]; waves = [read_wav(Path(args.audio_root) / r['audio_path']) for r in group]
                batch = extractor([w.numpy() for w in waves], sampling_rate=16000, return_tensors='pt', padding='max_length', truncation=True, max_length=480000, return_attention_mask=True)
                feats = batch.input_features.to(device); attn = batch.get('attention_mask'); attn = attn.to(device) if attn is not None else None
                ids = asr.generate(feats, attention_mask=attn, max_new_tokens=64, language='english', task='transcribe'); texts.extend(processor.batch_decode(ids, skip_special_tokens=True))
                audio_vecs.append(asr.model.encoder(feats).last_hidden_state.mean(1).float())
        return texts, torch.cat(audio_vecs)
    def encode_text(texts):
        out = []
        with torch.inference_mode():
            for st in range(0, len(texts), 128):
                ti = tokenizer(texts[st:st + 128], padding=True, truncation=True, max_length=128, return_tensors='pt'); ti = {k: v.to(device) for k, v in ti.items()}; th = textenc(**ti).last_hidden_state; mask = ti['attention_mask'].unsqueeze(-1).float(); out.append(((th * mask).sum(1) / mask.sum(1).clamp_min(1)).float())
        return torch.cat(out)
    train_texts, train_audio = encode_audio(train); dev_texts, dev_audio = encode_audio(dev)
    train_text = encode_text(train_texts); dev_text = encode_text(dev_texts)
    train_variants = []; train_variant_text = []
    for t in train_texts:
        vv = [corrupt(t, rng, j % 4) for j in range(args.variants)]; train_variants.extend(vv); train_variant_text.extend(vv)
    dev_variant_texts = [corrupt(t, rng, i % 4) for i, t in enumerate(dev_texts)]
    train_corrupt = encode_text(train_variant_text).reshape(len(train), args.variants, -1); dev_corrupt = encode_text(dev_variant_texts)
    tx = torch.cat([train_audio, train_text], 1); dx = torch.cat([dev_audio, dev_text], 1); ty = torch.tensor([CLASSES.index(r['query_label']) for r in train], device=device)
    head = nn.Sequential(nn.LayerNorm(tx.shape[-1]), nn.Linear(tx.shape[-1], args.hidden), nn.GELU(), nn.Dropout(.10), nn.Linear(args.hidden, 2)).to(device); opt = torch.optim.AdamW(head.parameters(), lr=.002, weight_decay=.02); class_weight = torch.tensor([1.0, args.query_weight], device=device)
    for _ in range(args.epochs):
        for idx in torch.randperm(len(ty), device=device).split(args.batch):
            opt.zero_grad(set_to_none=True); clean_logits = head(tx[idx]); loss = nn.functional.cross_entropy(clean_logits, ty[idx], weight=class_weight, label_smoothing=.02)
            for vi in range(args.variants):
                cx = torch.cat([train_audio[idx], train_corrupt[idx, vi]], 1); corrupt_logits = head(cx); loss = loss + .65 * nn.functional.cross_entropy(corrupt_logits, ty[idx], weight=class_weight, label_smoothing=.02) + .25 * nn.functional.kl_div(corrupt_logits.log_softmax(-1), clean_logits.detach().softmax(-1), reduction='batchmean')
            (loss / (1 + args.variants * .9)).backward(); opt.step()
    head.eval()
    with torch.inference_mode():
        probs = head(dx).softmax(-1); cprobs = head(torch.cat([dev_audio, dev_corrupt], 1)).softmax(-1)
    pred = probs.argmax(1).cpu().tolist(); cpred = cprobs.argmax(1).cpu().tolist(); conf = probs.max(1).values.cpu().tolist(); cconf = cprobs.max(1).values.cpu().tolist(); truth = [r['query_label'] for r in dev]; pred_labels = [CLASSES[i] for i in pred]; cpred_labels = [CLASSES[i] for i in cpred]; non = [i for i, r in enumerate(dev) if not r['overlap']]; ov = [i for i, r in enumerate(dev) if r['overlap']]; kept = [i for i in non if conf[i] >= args.threshold]; ckept = [i for i in non if cconf[i] >= args.threshold]
    def acc(ix, vals): return sum(truth[i] == vals[i] for i in ix) / len(ix) if ix else None
    probe = dx[:1]
    for _ in range(20): head(probe)
    if device.type == 'cuda': torch.cuda.synchronize(device)
    ts = []
    for _ in range(200):
        t = time.perf_counter_ns(); head(probe)
        if device.type == 'cuda': torch.cuda.synchronize(device)
        ts.append(time.perf_counter_ns() - t)
    ts.sort(); payload = {'schema':'hyperreactor.slue-hvb.asr-calibrated-consistency-compact/1','source':'ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley','license':'CC BY 4.0','audio_model':args.audio_model,'text_model':args.text_model,'seed':args.seed,'rows_total':len(rows),'train_rows':len(train),'dev_rows':len(dev),'variants_per_row':args.variants,'query_weight':args.query_weight,'hidden_units':args.hidden,'classes':CLASSES,'metrics':{'clean_accuracy':acc(range(len(dev)), pred_labels),'clean_macro_f1':macro_f1(truth,pred_labels),'corrupt_accuracy':acc(range(len(dev)), cpred_labels),'corrupt_macro_f1':macro_f1(truth,cpred_labels),'non_overlap_rows':len(non),'clean_non_overlap_accuracy':acc(non,pred_labels),'corrupt_non_overlap_accuracy':acc(non,cpred_labels),'overlap_forced_abstain_rate':1.0,'threshold':args.threshold,'clean_selective_rows':len(kept),'clean_selective_coverage':len(kept)/len(non) if non else None,'clean_selective_accuracy':acc(kept,pred_labels),'corrupt_selective_rows':len(ckept),'corrupt_selective_coverage':len(ckept)/len(non) if non else None,'corrupt_selective_accuracy':acc(ckept,cpred_labels),'asr_empty_rows':sum(not x.strip() for x in train_texts + dev_texts),'p95_ms_head_only':ts[int(.95*len(ts))-1]/1e6},'timing':{'decode_rows':len(rows),'wall_seconds_total':time.perf_counter()-started},'transcript_sha256':[hashlib.sha256(x.encode()).hexdigest() for x in dev_texts],'contract':{'query_or_none_only':True,'partial_status':'defer','stale_status':'abstain','cancelled_status':'abstain','low_confidence_status':'abstain','overlap_status':'abstain','stop_mapping':'none','redirect_mapping':'none','execution_authorized':False,'effect_free':True,'effect_invoked':False,'consistency_augmentation':True},'data_sha256':hashlib.sha256(raw).hexdigest(),'limitations':['Bounded SLUE-HVB slice with research dialog-act labels.','Decoder transcripts are generated offline in batches, not streaming microphone input.','Corruptions are bounded synthetic transcript perturbations, not measured microphone noise.','No source act maps to HyperReactor stop or redirect.','Cross-channel overlap is forced to abstain and outputs remain advisory.','Compact hidden-128 head trades head capacity for smaller footprints and lower head-only latency; no cross-dataset generalization is claimed.']}
    args.out.parent.mkdir(parents=True, exist_ok=True); torch.save({'schema':payload['schema'],'classes':CLASSES,'state_dict':head.state_dict()}, args.out.with_suffix('.pt')); payload['checkpoint_sha256'] = hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + '\n'); print(json.dumps(payload, ensure_ascii=False, sort_keys=True))

if __name__ == '__main__': main()
