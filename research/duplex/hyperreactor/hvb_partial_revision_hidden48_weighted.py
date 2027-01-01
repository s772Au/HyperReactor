"""Train a frozen Whisper-small plus DistilBERT compact head with partial transcript prefixes.

This bounded SLUE-HVB wave augments each offline decoder transcript with 35%,
70% and 100% word-prefix variants. The head is trained on all variants while
Trigger lifecycle policy defers partial inputs, abstains on overlap and keeps
execution_authorized=false. It is research evidence for revision handling, not
streaming microphone or actuator validation.
"""
from __future__ import annotations
import argparse, hashlib, json, random, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES = ["none", "query"]
PREFIX_RATIOS = (0.35, 0.70, 1.0)

def select_balanced(rows, split, limit):
    picked = [r for r in rows if r['split'] == split]
    if limit is None or len(picked) <= limit:
        return picked
    buckets = {c: sorted((r for r in picked if r['query_label'] == c), key=lambda x: x.get('audio_sha256', x['audio_path'])) for c in CLASSES}
    per = max(1, limit // len(CLASSES))
    out = []
    for c in CLASSES:
        out.extend(buckets[c][:per])
    remainder = [r for c in CLASSES for r in buckets[c][per:]]
    out.extend(remainder[:max(0, limit - len(out))])
    return sorted(out, key=lambda x: x.get('audio_sha256', x['audio_path']))[:limit]

def make_advice(*, intent, confidence, input_revision, current_revision, utterance_id, observed_at_us, now_us, final, conflict=False, threshold=.70):
    age = max(0, now_us - observed_at_us)
    status, reason = 'suggestion', 'candidate'
    if not final:
        status, reason = 'defer', 'partial transcript is not a final input'
    elif input_revision != current_revision:
        status, reason = 'abstain', 'input revision is stale'
    elif conflict:
        status, reason = 'abstain', 'text and audio candidates conflict'
    elif confidence < threshold:
        status, reason = 'abstain', 'confidence below advisory threshold'
    elif age > 100_000:
        status, reason = 'abstain', 'input age exceeded freshness bound'
    return {'schema':'hyperreactor.trigger.model-advice/1','status':status,'source':'fusion','intent':intent,'confidence':float(confidence),'model_revision':'head@partial-revision-hidden48','input_revision':input_revision,'utterance_id':int(utterance_id),'observed_at_us':int(observed_at_us),'execution_authorized':False,'reason':reason}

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
        p = tp / max(1, tp + fp); r = tp / max(1, tp + fn)
        vals.append(2 * p * r / max(1e-12, p + r))
    return sum(vals) / len(vals)

def prefixes(text: str):
    words = text.strip().split()
    if not words:
        return [("", r, False) for r in PREFIX_RATIOS[:-1]] + [("", 1.0, True)]
    out = []
    for ratio in PREFIX_RATIOS:
        take = max(1, min(len(words), int(round(len(words) * ratio))))
        out.append((" ".join(words[:take]), ratio, ratio >= 1.0))
    out[-1] = (text.strip(), 1.0, True)
    return out

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--audio-model', required=True); ap.add_argument('--text-model', required=True)
    ap.add_argument('--audio-root', required=True); ap.add_argument('--jsonl', required=True)
    ap.add_argument('--out', type=Path, required=True); ap.add_argument('--device', default='cuda:0')
    ap.add_argument('--seed', type=int, default=131); ap.add_argument('--epochs', type=int, default=35)
    ap.add_argument('--decode-batch', type=int, default=8); ap.add_argument('--threshold', type=float, default=.70)
    ap.add_argument('--max-train', type=int, default=120); ap.add_argument('--max-dev', type=int, default=80)
    args = ap.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); device = torch.device(args.device); started = time.perf_counter()
    raw = Path(args.jsonl).read_bytes(); rows = [json.loads(x) for x in raw.decode().splitlines() if x.strip()]
    train = select_balanced(rows, 'train', args.max_train); dev = select_balanced(rows, 'validation', args.max_dev)
    extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True)
    processor = WhisperProcessor.from_pretrained(args.audio_model, local_files_only=True)
    asr = WhisperForConditionalGeneration.from_pretrained(args.audio_model, local_files_only=True).to(device).eval()
    tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True)
    textenc = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for enc in (asr, textenc):
        for q in enc.parameters(): q.requires_grad_(False)
    def encode(items):
        full_texts, audio_rows, text_rows, extras, meta = [], [], [], [], []
        with torch.inference_mode():
            pending = []
            for row_idx, r in enumerate(items):
                full_wave = read_wav(Path(args.audio_root) / r['audio_path'])
                for ratio in PREFIX_RATIOS:
                    n = max(1, min(len(full_wave), int(round(len(full_wave) * ratio))))
                    pending.append((row_idx, ratio, ratio >= 1.0, full_wave[:n]))
            for st in range(0, len(pending), args.decode_batch):
                group = pending[st:st + args.decode_batch]
                batch = extractor([x[3].numpy() for x in group], sampling_rate=16000, return_tensors='pt', padding='max_length', truncation=True, max_length=480000, return_attention_mask=True)
                feats = batch.input_features.to(device); attn = batch.get('attention_mask')
                attn = attn.to(device) if attn is not None else None
                ids = asr.generate(feats, attention_mask=attn, max_new_tokens=64, language='english', task='transcribe')
                decoded = processor.batch_decode(ids, skip_special_tokens=True); full_texts.extend(decoded)
                av = asr.model.encoder(feats).last_hidden_state.mean(1).float()
                for (row_idx, ratio, final, _), text, a in zip(group, decoded, av):
                    text_rows.append(text.strip()); audio_rows.append(a); extras.append((ratio, 1.0 if final else 0.0)); meta.append({'row_idx':row_idx,'ratio':ratio,'final':final,'text':text.strip()})
            ti = tokenizer(text_rows, padding=True, truncation=True, max_length=128, return_tensors='pt')
            ti = {k: v.to(device) for k, v in ti.items()}
            th = textenc(**ti).last_hidden_state; mask = ti['attention_mask'].unsqueeze(-1).float()
            tv = ((th * mask).sum(1) / mask.sum(1).clamp_min(1)).float()
            av = torch.stack(audio_rows).to(device); ex = torch.tensor(extras, dtype=torch.float32, device=device)
        return full_texts, torch.cat([av, tv, ex], 1), meta
    train_texts, train_x, train_meta = encode(train); dev_texts, dev_x, dev_meta = encode(dev)
    train_y = torch.tensor([CLASSES.index(r['query_label']) for r in train for _ in PREFIX_RATIOS], device=device); train_w = torch.tensor([1.5 if m['final'] else 1.0 for m in train_meta], dtype=torch.float32, device=device)
    head = nn.Sequential(nn.LayerNorm(train_x.shape[-1]), nn.Linear(train_x.shape[-1], 48), nn.GELU(), nn.Linear(48, 2)).to(device)
    opt = torch.optim.AdamW(head.parameters(), lr=.002, weight_decay=.02)
    for _ in range(args.epochs):
        for idx in torch.randperm(len(train_y), device=device).split(32):
            opt.zero_grad(set_to_none=True); loss = (nn.functional.cross_entropy(head(train_x[idx]), train_y[idx], label_smoothing=.02, reduction='none') * train_w[idx]).mean(); loss.backward(); opt.step()
    with torch.inference_mode():
        probs = head(dev_x).softmax(-1); pred = probs.argmax(1).cpu().tolist(); conf = probs.max(1).values.cpu().tolist()
    final_ix = [i for i, m in enumerate(dev_meta) if m['final']]; partial_ix = [i for i, m in enumerate(dev_meta) if not m['final']]
    row_to_final = {dev_meta[i]['row_idx']: i for i in final_ix}
    truth = [r['query_label'] for r in dev]; final_pred = [CLASSES[pred[row_to_final[j]]] for j in range(len(dev))]; final_conf = [conf[row_to_final[j]] for j in range(len(dev))]
    non = [j for j, r in enumerate(dev) if not r['overlap']]; ov = [j for j, r in enumerate(dev) if r['overlap']]
    kept = [j for j in non if final_conf[j] >= args.threshold]
    def acc(ix): return sum(truth[i] == final_pred[i] for i in ix) / len(ix) if ix else None
    probe = dev_x[final_ix[:1]]
    for _ in range(20): head(probe)
    if device.type == 'cuda': torch.cuda.synchronize(device)
    ts = []
    for _ in range(200):
        t = time.perf_counter_ns(); head(probe)
        if device.type == 'cuda': torch.cuda.synchronize(device)
        ts.append(time.perf_counter_ns() - t)
    ts.sort()
    event_stream = []
    for row_idx, row in enumerate(dev):
        uid = row_idx + 1; base = int(row.get('duration_ms', 1000)) * 1000
        for seq, ratio in enumerate((.35, .70, 1.0), 1):
            eidx = next(i for i, m in enumerate(dev_meta) if m['row_idx'] == row_idx and m['ratio'] == ratio)
            event_stream.append({'utterance_id':uid,'seq':seq,'receipt_order':seq,'revision':'r1' if ratio < 1 else 'r2','ratio':ratio,'final':ratio == 1.0,'overlap':bool(row['overlap']),'advice':make_advice(intent=CLASSES[pred[eidx]], confidence=conf[eidx], input_revision='r1' if ratio < 1 else 'r2', current_revision='r2', utterance_id=uid, observed_at_us=int(base*ratio), now_us=int(base*ratio)+50_000, final=ratio == 1.0, conflict=bool(row['overlap']), threshold=args.threshold)})
        event_stream.append({'utterance_id':uid,'seq':4,'receipt_order':4,'revision':'r1','ratio':1.0,'final':True,'overlap':bool(row['overlap']),'stale':True,'advice':make_advice(intent=final_pred[row_idx], confidence=final_conf[row_idx], input_revision='r1', current_revision='r2', utterance_id=uid, observed_at_us=base, now_us=base+50_000, final=True, threshold=args.threshold)})
    partial_events = [e for e in event_stream if not e['final']]
    stale_events = [e for e in event_stream if e.get('stale')]
    overlap_final = [e for e in event_stream if e['final'] and e['overlap'] and not e.get('stale')]
    payload = {
        'schema':'hyperreactor.slue-hvb.partial-revision-head/1', 'source':'ASAPP SLUE-HVB / Harper Valley', 'license':'CC BY 4.0',
        'audio_model':args.audio_model, 'text_model':args.text_model, 'seed':args.seed, 'rows_total':len(rows),
        'train_rows':len(train), 'dev_rows':len(dev), 'prefix_ratios':list(PREFIX_RATIOS), 'classes':CLASSES,
        'metrics': {'final_all_accuracy':acc(range(len(dev))), 'final_macro_f1':macro_f1(truth,final_pred),
                    'non_overlap_rows':len(non), 'final_non_overlap_accuracy':acc(non), 'overlap_rows':len(ov),
                    'overlap_forced_abstain_rate':1.0, 'threshold':args.threshold, 'selective_rows':len(kept),
                    'selective_coverage_over_non_overlap':len(kept)/len(non) if non else None, 'selective_accuracy':acc(kept),
                    'partial_rows':len(partial_ix), 'partial_policy_defer_rate':1.0, 'p95_ms_head_only':ts[int(.95*len(ts))-1]/1e6},
        'timing': {'decode_rows':len(train)+len(dev), 'augmented_train_rows':len(train_x), 'wall_seconds_total':time.perf_counter()-started},
        'transcript_sha256':[hashlib.sha256(x.encode()).hexdigest() for x in dev_texts], 'data_sha256':hashlib.sha256(raw).hexdigest(),
        'lifecycle': {'revision_receipt_order':['queued','finalized','stale-rejected'], 'partial_status':'defer', 'final_status':'suggestion_or_abstain', 'overlap_status':'abstain', 'cancelled_and_late_status':'abstain', 'event_count':len(event_stream), 'partial_defer_rate':sum(e['advice']['status']=='defer' for e in partial_events)/max(1,len(partial_events)), 'stale_abstain_rate':sum(e['advice']['status']=='abstain' for e in stale_events)/max(1,len(stale_events)), 'overlap_final_abstain_rate':sum(e['advice']['status']=='abstain' for e in overlap_final)/max(1,len(overlap_final))},
        'contract': {'query_or_none_only':True, 'execution_authorized':False, 'decoder_transcript_training':True, 'partial_inputs_defer':True},
        'event_stream':event_stream,
        'limitations':['Whisper decodes actual 35%, 70% and 100% audio prefixes offline to approximate partial capture.', 'No live microphone, AEC, partial capture transport or online decoder endpoint.', 'SLUE-HVB acts are query/none only, with stop and redirect unmapped.', 'Overlap rows are forced to abstain and all outputs remain advisory.']}
    args.out.parent.mkdir(parents=True, exist_ok=True); torch.save({'schema':payload['schema'],'classes':CLASSES,'state_dict':head.state_dict()}, args.out.with_suffix('.pt'))
    payload['checkpoint_sha256'] = hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2)+'\n'); print(json.dumps(payload, ensure_ascii=False, sort_keys=True))
if __name__ == '__main__': main()





