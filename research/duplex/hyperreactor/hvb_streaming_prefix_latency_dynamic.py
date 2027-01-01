"""File-backed streaming-prefix latency proxy for SLUE-HVB.

This benchmark slices real WAVs at 20/40/60/80/100 percent, decodes each
prefix with frozen Whisper-small, embeds the transcript with frozen DistilBERT,
and runs the previously trained query/none head. It records receipt timestamps
and effect-free Trigger statuses. It is not microphone or AEC evidence.
"""
from __future__ import annotations
import argparse, hashlib, json, random, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES = ["none", "query"]
RATIOS = (0.2, 0.4, 0.6, 0.8, 1.0)

def read_wav(path: Path):
    with wave.open(str(path), "rb") as f:
        if f.getnchannels() != 1 or f.getframerate() != 16000 or f.getsampwidth() != 2:
            raise ValueError(f"unsupported wav {path}")
        return torch.frombuffer(f.readframes(f.getnframes()), dtype=torch.int16).clone().float() / 32768.0

def select_balanced(rows, limit):
    dev = [r for r in rows if r.get("split") == "validation"]
    if limit is None or len(dev) <= limit:
        return dev
    buckets = {c: sorted((r for r in dev if r.get("query_label") == c), key=lambda x: x.get("audio_sha256", x["audio_path"])) for c in CLASSES}
    out=[]; quota=max(1, limit//len(CLASSES))
    for c in CLASSES: out.extend(buckets[c][:quota])
    return sorted(out + [r for c in CLASSES for r in buckets[c][quota:]][:max(0,limit-len(out))], key=lambda x:x.get("audio_sha256",x["audio_path"]))[:limit]

def advice(intent, confidence, final, overlap, input_revision, current_revision, uid, observed, now, threshold):
    status, reason = "suggestion", "candidate"
    if not final: status, reason = "defer", "partial transcript is not a final input"
    elif input_revision != current_revision: status, reason = "abstain", "input revision is stale"
    elif overlap: status, reason = "abstain", "text and audio candidates conflict"
    elif confidence < threshold: status, reason = "abstain", "confidence below advisory threshold"
    return {"schema":"hyperreactor.trigger.model-advice/1","status":status,"source":"fusion","intent":intent,"confidence":float(confidence),"model_revision":"hvb-full-head@local","input_revision":input_revision,"utterance_id":uid,"observed_at_us":observed,"execution_authorized":False,"reason":reason,"now_us":now}

def main():
    ap=argparse.ArgumentParser(); ap.add_argument('--audio-model',required=True); ap.add_argument('--text-model',required=True); ap.add_argument('--audio-root',required=True); ap.add_argument('--jsonl',required=True); ap.add_argument('--checkpoint',required=True); ap.add_argument('--out',type=Path,required=True); ap.add_argument('--device',default='cuda:0'); ap.add_argument('--seed',type=int,default=161); ap.add_argument('--max-dev',type=int,default=80); ap.add_argument('--threshold',type=float,default=.70); args=ap.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); device=torch.device(args.device); started=time.perf_counter()
    raw=Path(args.jsonl).read_bytes(); rows=[json.loads(x) for x in raw.decode().splitlines() if x.strip()]; dev=select_balanced(rows,args.max_dev)
    extractor=WhisperFeatureExtractor.from_pretrained(args.audio_model,local_files_only=True); processor=WhisperProcessor.from_pretrained(args.audio_model,local_files_only=True); asr=WhisperForConditionalGeneration.from_pretrained(args.audio_model,local_files_only=True).to(device).eval(); tokenizer=AutoTokenizer.from_pretrained(args.text_model,local_files_only=True); textenc=DistilBertModel.from_pretrained(args.text_model,local_files_only=True).to(device).eval()
    for enc in (asr,textenc):
        for p in enc.parameters(): p.requires_grad_(False)
    ck=torch.load(args.checkpoint,map_location=device,weights_only=True); in_dim=int(ck['state_dict']['0.weight'].shape[0]); head=nn.Sequential(nn.LayerNorm(in_dim),nn.Linear(in_dim,192),nn.GELU(),nn.Dropout(.10),nn.Linear(192,2)).to(device).eval(); head.load_state_dict(ck['state_dict'],strict=True)
    events=[]; receipt=0; decoder_ms=[]; head_ms=[]
    for uid,row in enumerate(dev,1):
        wav=read_wav(Path(args.audio_root)/row['audio_path']); duration_us=int(row.get('duration_ms',len(wav)/16)*1000)
        for seq,ratio in enumerate(RATIOS,1):
            n=max(1,min(len(wav),int(round(len(wav)*ratio)))); observed=int(duration_us*ratio); receipt+=1; t0=time.perf_counter_ns()
            with torch.inference_mode():
                batch=extractor([wav[:n].numpy()],sampling_rate=16000,return_tensors='pt',padding='max_length',truncation=True,max_length=480000,return_attention_mask=True); feats=batch.input_features.to(device); attn=batch.get('attention_mask'); attn=attn.to(device) if attn is not None else None; ids=asr.generate(feats,attention_mask=attn,max_new_tokens=64,language='english',task='transcribe'); text=processor.batch_decode(ids,skip_special_tokens=True)[0].strip(); av=asr.model.encoder(feats).last_hidden_state.mean(1).float(); ti=tokenizer([text],padding=True,truncation=True,max_length=128,return_tensors='pt'); ti={k:v.to(device) for k,v in ti.items()}; th=textenc(**ti).last_hidden_state; mask=ti['attention_mask'].unsqueeze(-1).float(); tv=((th*mask).sum(1)/mask.sum(1).clamp_min(1)).float(); x=torch.cat([av,tv,torch.tensor([[ratio,1.0 if ratio==1 else 0.0]],device=device)],1); probs=head(x).softmax(-1); pred=int(probs.argmax(1)); conf=float(probs.max(1).values)
            if device.type=='cuda': torch.cuda.synchronize(device)
            elapsed=(time.perf_counter_ns()-t0)/1e6; decoder_ms.append(elapsed); intent=CLASSES[pred]; final=ratio==1.0; adv=advice(intent,conf,final,bool(row.get('overlap')),"r2" if final else "r1","r2",uid,observed,observed+50_000,args.threshold)
            events.append({'receipt_order':receipt,'utterance_id':uid,'seq':seq,'ratio':ratio,'final':final,'overlap':bool(row.get('overlap')),'duration_us':duration_us,'decoder_plus_head_ms':elapsed,'transcript_chars':len(text),'advice':adv})
        receipt+=1; stale=advice(intent,conf,True,bool(row.get('overlap')),'r1','r2',uid,duration_us,duration_us+50_000,args.threshold); events.append({'receipt_order':receipt,'utterance_id':uid,'seq':6,'ratio':1.0,'final':True,'stale':True,'overlap':bool(row.get('overlap')),'duration_us':duration_us,'decoder_plus_head_ms':None,'advice':stale})
    if events:
        probe=torch.zeros((1,in_dim),device=device)
        with torch.inference_mode():
            for _ in range(20): head(probe)
            if device.type=='cuda': torch.cuda.synchronize(device)
            for _ in range(200):
                t=time.perf_counter_ns(); head(probe)
                if device.type=='cuda': torch.cuda.synchronize(device)
                head_ms.append((time.perf_counter_ns()-t)/1e6)
    decoder_ms.sort(); head_ms.sort(); partial=[e for e in events if not e['final']]; stale=[e for e in events if e.get('stale')]; overlap=[e for e in events if e['final'] and e['overlap'] and not e.get('stale')]
    rate=lambda xs,cond:sum(cond(x) for x in xs)/max(1,len(xs)); payload={'schema':'hyperreactor.slue-hvb.streaming-prefix-latency/1','source':'SLUE-HVB file-backed streaming proxy','license':'CC BY 4.0','seed':args.seed,'rows_validation':len(dev),'prefix_ratios':list(RATIOS),'events':len(events),'metrics':{'partial_defer_rate':rate(partial,lambda e:e['advice']['status']=='defer'),'stale_abstain_rate':rate(stale,lambda e:e['advice']['status']=='abstain'),'overlap_final_abstain_rate':rate(overlap,lambda e:e['advice']['status']=='abstain'),'receipt_order_strict':all(events[i]['receipt_order']<events[i+1]['receipt_order'] for i in range(len(events)-1)),'decoder_plus_head_p50_ms':decoder_ms[len(decoder_ms)//2] if decoder_ms else None,'decoder_plus_head_p95_ms':decoder_ms[int(.95*len(decoder_ms))-1] if decoder_ms else None,'head_only_p95_ms':head_ms[int(.95*len(head_ms))-1] if head_ms else None,'execution_authorized_any':any(e['advice']['execution_authorized'] for e in events)},'timing':{'wall_seconds_total':time.perf_counter()-started,'prefix_events':len(decoder_ms)},'data_sha256':hashlib.sha256(raw).hexdigest(),'contract':{'execution_authorized':False,'policy':'partial defer, stale/overlap abstain','file_backed_streaming_proxy':True},'limitations':['WAV prefixes emulate receipt timing and do not measure microphone, AEC, device capture or network transport.','Frozen head checkpoint is reused from the full SLUE-HVB run.','SLUE-HVB provides query/none labels only, so stop and redirect remain unmapped.'],'event_stream':events}
    args.out.parent.mkdir(parents=True,exist_ok=True); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n'); print(json.dumps({'rows':len(dev),'events':len(events),'metrics':payload['metrics']},ensure_ascii=False))
if __name__=='__main__': main()



