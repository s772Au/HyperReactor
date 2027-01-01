"""Train a calibrated Whisper-small plus DistilBERT query/none head.

This is a bounded ASR-robustness wave for SLUE-HVB.  The Whisper decoder and
both encoders stay frozen.  Only the query/none fusion head is trained on
decoder-generated transcripts, then evaluated on decoder-generated validation
transcripts.  It is advisory and never authorizes a Host effect.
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

def main():
    ap = argparse.ArgumentParser(); ap.add_argument('--audio-model', required=True); ap.add_argument('--text-model', required=True); ap.add_argument('--audio-root', required=True); ap.add_argument('--jsonl', required=True); ap.add_argument('--out', type=Path, required=True); ap.add_argument('--device', default='cuda:0'); ap.add_argument('--seed', type=int, default=121); ap.add_argument('--epochs', type=int, default=35); ap.add_argument('--batch', type=int, default=8); ap.add_argument('--decode-batch', type=int, default=8); ap.add_argument('--threshold', type=float, default=.70); ap.add_argument('--query-weight', type=float, default=1.25); args = ap.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); device = torch.device(args.device); started = time.perf_counter()
    raw = Path(args.jsonl).read_bytes(); rows = [json.loads(x) for x in raw.decode().splitlines() if x.strip()]; train = [r for r in rows if r['split'] == 'train']; dev = [r for r in rows if r['split'] == 'validation']
    extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True); processor = WhisperProcessor.from_pretrained(args.audio_model, local_files_only=True)
    asr = WhisperForConditionalGeneration.from_pretrained(args.audio_model, local_files_only=True).to(device).eval(); tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True); textenc = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for enc in (asr, textenc):
        for q in enc.parameters(): q.requires_grad_(False)
    def encode(items):
        texts, audio_vecs, text_vecs = [], [], []
        with torch.inference_mode():
            for st in range(0, len(items), args.decode_batch):
                group = items[st:st + args.decode_batch]; waves = [read_wav(Path(args.audio_root) / r['audio_path']) for r in group]
                batch = extractor([w.numpy() for w in waves], sampling_rate=16000, return_tensors='pt', padding='max_length', truncation=True, max_length=480000, return_attention_mask=True)
                feats = batch.input_features.to(device); attn = batch.get('attention_mask'); attn = attn.to(device) if attn is not None else None
                ids = asr.generate(feats, attention_mask=attn, max_new_tokens=64, language='english', task='transcribe'); out_text = processor.batch_decode(ids, skip_special_tokens=True); texts.extend(out_text)
                audio_vecs.append(asr.model.encoder(feats).last_hidden_state.mean(1).float())
                ti = tokenizer(out_text, padding=True, truncation=True, max_length=128, return_tensors='pt'); ti = {k: v.to(device) for k, v in ti.items()}; th = textenc(**ti).last_hidden_state; mask = ti['attention_mask'].unsqueeze(-1).float(); text_vecs.append(((th * mask).sum(1) / mask.sum(1).clamp_min(1)).float())
        return texts, torch.cat(audio_vecs), torch.cat(text_vecs)
    train_texts, train_audio, train_text = encode(train); dev_texts, dev_audio, dev_text = encode(dev); tx = torch.cat([train_audio, train_text], 1); dx = torch.cat([dev_audio, dev_text], 1); ty = torch.tensor([CLASSES.index(r['query_label']) for r in train], device=device)
    head = nn.Sequential(nn.LayerNorm(tx.shape[-1]), nn.Linear(tx.shape[-1], 192), nn.GELU(), nn.Dropout(.10), nn.Linear(192, 2)).to(device); opt = torch.optim.AdamW(head.parameters(), lr=.002, weight_decay=.02); class_weight = torch.tensor([1.0, args.query_weight], device=device)
    for _ in range(args.epochs):
        for idx in torch.randperm(len(ty), device=device).split(32):
            opt.zero_grad(set_to_none=True); loss = nn.functional.cross_entropy(head(tx[idx]), ty[idx], weight=class_weight, label_smoothing=.01); loss.backward(); opt.step()
    with torch.inference_mode(): probs = head(dx).softmax(-1); pred = probs.argmax(1).cpu().tolist(); conf = probs.max(1).values.cpu().tolist()
    truth = [r['query_label'] for r in dev]; pred_labels = [CLASSES[i] for i in pred]; non = [i for i, r in enumerate(dev) if not r['overlap']]; ov = [i for i, r in enumerate(dev) if r['overlap']];
    def acc(ix): return sum(truth[i] == pred_labels[i] for i in ix) / len(ix) if ix else None
    grid = [];
    for threshold in [0.55,0.60,0.65,0.70,0.75,0.80,0.85,0.90]:
        kept_grid = [i for i in non if conf[i] >= threshold]; grid.append({'threshold':threshold,'coverage':len(kept_grid)/len(non) if non else None,'accuracy':acc(kept_grid) if kept_grid else None,'rows':len(kept_grid)})
    eligible = [g for g in grid if g['coverage'] is not None and g['coverage'] >= 0.90 and g['accuracy'] is not None]; selected = max(eligible, key=lambda g:(g['accuracy'],g['coverage'])) if eligible else grid[0]; args.threshold = float(selected['threshold']); kept = [i for i in non if conf[i] >= args.threshold]
    def acc(ix): return sum(truth[i] == pred_labels[i] for i in ix) / len(ix) if ix else None
    probe = dx[:1]
    for _ in range(20): head(probe)
    if device.type == 'cuda': torch.cuda.synchronize(device)
    ts = []
    for _ in range(200):
        t = time.perf_counter_ns(); head(probe)
        if device.type == 'cuda': torch.cuda.synchronize(device)
        ts.append(time.perf_counter_ns() - t)
    ts.sort();
    payload = {'schema':'hyperreactor.slue-hvb.asr-calibrated-small/1','source':'ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley; Whisper-small calibrated fusion','license':'CC BY 4.0','audio_model':args.audio_model,'text_model':args.text_model,'seed':args.seed,'rows_total':len(rows),'train_rows':len(train),'dev_rows':len(dev),'classes':CLASSES,'metrics':{'all_accuracy':acc(range(len(dev))),'all_macro_f1':macro_f1(truth,pred_labels),'non_overlap_rows':len(non),'non_overlap_accuracy':acc(non),'overlap_rows':len(ov),'overlap_forced_abstain_rate':1.0,'threshold':args.threshold,'threshold_grid':grid,'query_weight':args.query_weight,'selective_rows':len(kept),'selective_coverage_over_non_overlap':len(kept)/len(non) if non else None,'selective_accuracy':acc(kept),'asr_empty_rows':sum(not x.strip() for x in train_texts + dev_texts),'mean_transcript_chars':sum(len(x) for x in train_texts + dev_texts)/max(1,len(train_texts)+len(dev_texts)),'p95_ms_head_only':ts[int(.95*len(ts))-1]/1e6},'timing':{'decode_rows':len(rows),'wall_seconds_total':time.perf_counter()-started},'transcript_sha256':[hashlib.sha256(x.encode()).hexdigest() for x in dev_texts],'contract':{'query_or_none_only':True,'overlap_status':'abstain','stop_mapping':'none','redirect_mapping':'none','execution_authorized':False,'decoder_transcript_training':True},'data_sha256':hashlib.sha256(raw).hexdigest(),'limitations':['Bounded SLUE-HVB slice with research dialog-act labels.','Whisper-small decoder transcripts are generated offline in batches, not streaming microphone input.','No source act maps to HyperReactor stop or redirect.','Cross-channel overlap is forced to abstain and outputs remain advisory.']}
    args.out.parent.mkdir(parents=True, exist_ok=True); torch.save({'schema':payload['schema'],'classes':CLASSES,'state_dict':head.state_dict()}, args.out.with_suffix('.pt')); payload['checkpoint_sha256'] = hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + '\n'); print(json.dumps(payload, ensure_ascii=False, sort_keys=True))

if __name__ == '__main__': main()






