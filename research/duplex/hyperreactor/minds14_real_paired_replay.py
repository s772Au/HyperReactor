"""Replay real paired MINDs14 audio and transcription through frozen heads.

This keeps the original 14 generic banking intent labels. It never maps those
labels to HyperReactor stop/redirect/query/none. The contract cases exercise the
Trigger safety envelope separately with a generic ``none`` policy placeholder.
"""
from __future__ import annotations
import argparse, hashlib, json, random, struct, time, sys
from pathlib import Path
from collections import Counter
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperModel


def mulaw_decode(data: bytes) -> torch.Tensor:
    values=[]
    for byte in data:
        value=(~byte)&0xff; sign=value&0x80; exponent=(value>>4)&7; mantissa=value&15
        sample=((mantissa<<3)+0x84)<<exponent
        values.append(-(sample-0x84) if sign else sample-0x84)
    return torch.tensor(values,dtype=torch.float32).clamp(-32768,32767)/32768.0


def decode_wave(raw: bytes) -> torch.Tensor:
    if raw[:4] != b"RIFF" or raw[8:12] != b"WAVE": raise ValueError("unsupported wave header")
    offset=12; fmt=None; payload=None
    while offset+8 <= len(raw):
        ident=raw[offset:offset+4]; size=struct.unpack_from('<I',raw,offset+4)[0]
        body=raw[offset+8:offset+8+size]; offset += 8+size+(size&1)
        if ident==b'fmt ': fmt=body
        elif ident==b'data': payload=body
    if fmt is None or payload is None: raise ValueError("missing wave chunks")
    audio_format,channels,rate=struct.unpack_from('<HHI',fmt,0)
    if audio_format != 7 or channels != 1 or rate != 8000:
        raise ValueError(f"expected mono 8k mu-law, got {audio_format}/{channels}/{rate}")
    wave=mulaw_decode(payload)
    idx=torch.arange(wave.numel()*2,dtype=torch.float32)/2
    left=idx.floor().long().clamp_max(wave.numel()-1); right=(left+1).clamp_max(wave.numel()-1); frac=idx-left.float()
    return wave[left]*(1-frac)+wave[right]*frac


def make_head(checkpoint: Path, device: torch.device) -> tuple[nn.Module, list[int], str]:
    payload=torch.load(checkpoint,map_location='cpu',weights_only=False)
    classes=[int(x) for x in payload['classes']]
    state=payload['state_dict']
    input_dim=int(state['0.weight'].shape[0])
    hidden=int(state['1.weight'].shape[0])
    head=nn.Sequential(nn.LayerNorm(input_dim),nn.Linear(input_dim,hidden),nn.GELU(),nn.Dropout(.10),nn.Linear(hidden,len(classes))).to(device)
    head.load_state_dict(state); head.eval()
    return head,classes,str(payload.get('schema','unknown'))


def advise_contract_cases(model_revision: str) -> list[dict]:
    try:
        from trigger_adapter_contract import advise
    except ImportError:
        from .trigger_adapter_contract import advise
    cases=[
      ('stop_partial',1,'r1','r1',False,.94,False,'queued'),
      ('stop_final',1,'r1','r1',True,.94,False,'finalized'),
      ('stale_revision',1,'r1','r2',True,.94,False,'rejected'),
      ('redirect_final',2,'r1','r1',True,.94,False,'finalized'),
      ('overlap_conflict',3,'r1','r1',True,.94,True,'finalized'),
      ('echo_conflict',4,'r1','r1',True,.94,True,'finalized'),
      ('low_confidence',5,'r1','r1',True,.62,False,'finalized'),
    ]
    out=[]
    for name,uid,revision,current,final,confidence,conflict,receipt in cases:
        result=advise(source='fusion',intent='none',confidence=confidence,model_revision=model_revision,
                      input_revision=revision,current_revision=current,utterance_id=uid,
                      observed_at_us=1_000_000,now_us=1_010_000,final=final,conflict=conflict)
        out.append({'case':name,'utterance_id':uid,'receipt':receipt,'advice':result})
    return out


def main() -> None:
    p=argparse.ArgumentParser()
    p.add_argument('--audio-model',required=True); p.add_argument('--text-model',required=True)
    p.add_argument('--parquet',required=True); p.add_argument('--audio-checkpoint',required=True)
    p.add_argument('--text-checkpoint',required=True); p.add_argument('--fusion-checkpoint',required=True)
    p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0')
    p.add_argument('--seed',type=int,default=45); p.add_argument('--batch',type=int,default=8)
    args=p.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); device=torch.device(args.device)
    started=time.perf_counter(); import pyarrow.parquet as pq
    rows=pq.read_table(args.parquet,columns=['audio','transcription','intent_class','path']).to_pylist()
    rows=[r for r in rows if r.get('transcription')]
    rng=random.Random(args.seed); rng.shuffle(rows); cut=int(len(rows)*.8); dev_rows=rows[cut:]
    data_sha=hashlib.sha256(Path(args.parquet).read_bytes()).hexdigest()
    split_digest=hashlib.sha256('\n'.join(str(r['path']) for r in dev_rows).encode()).hexdigest()
    extractor=WhisperFeatureExtractor.from_pretrained(args.audio_model,local_files_only=True)
    audio_encoder=WhisperModel.from_pretrained(args.audio_model,local_files_only=True).to(device).eval()
    tokenizer=AutoTokenizer.from_pretrained(args.text_model,local_files_only=True)
    text_encoder=DistilBertModel.from_pretrained(args.text_model,local_files_only=True).to(device).eval()
    audio_head,audio_classes,audio_schema=make_head(Path(args.audio_checkpoint),device)
    text_head,text_classes,text_schema=make_head(Path(args.text_checkpoint),device)
    fusion_head,fusion_classes,fusion_schema=make_head(Path(args.fusion_checkpoint),device)
    if audio_classes != text_classes or audio_classes != fusion_classes: raise ValueError('checkpoint class sets differ')
    for enc in (audio_encoder,text_encoder):
        for q in enc.parameters(): q.requires_grad_(False)
    audio_values=[]; text_values=[]; fusion_values=[]; encode_wall=[]
    with torch.inference_mode():
        for start in range(0,len(dev_rows),args.batch):
            group=dev_rows[start:start+args.batch]; t0=time.perf_counter_ns()
            waves=[decode_wave(r['audio']['bytes']).numpy() for r in group]
            ai=extractor(waves,sampling_rate=16000,return_tensors='pt').input_features.to(device)
            ah=audio_encoder.encoder(ai).last_hidden_state.mean(1).float()
            batch=tokenizer([str(r['transcription']) for r in group],padding=True,truncation=True,max_length=96,return_tensors='pt')
            batch={k:v.to(device) for k,v in batch.items()}
            hidden=text_encoder(**batch).last_hidden_state; mask=batch['attention_mask'].unsqueeze(-1).float()
            th=((hidden*mask).sum(1)/mask.sum(1).clamp_min(1.0)).float(); fh=torch.cat([ah,th],dim=-1)
            audio_values.append(audio_head(ah)); text_values.append(text_head(th)); fusion_values.append(fusion_head(fh))
            if device.type=='cuda': torch.cuda.synchronize(device)
            encode_wall.append(time.perf_counter_ns()-t0)
    al=torch.cat(audio_values); tl=torch.cat(text_values); fl=torch.cat(fusion_values)
    truth=torch.tensor([int(r['intent_class']) for r in dev_rows],device=device)
    with torch.inference_mode():
        ap=al.argmax(1); tp=tl.argmax(1); fp=fl.argmax(1)
        ac=al.softmax(1).max(1).values; tc=tl.softmax(1).max(1).values; fc=fl.softmax(1).max(1).values
    def acc(pred): return float((pred==truth).float().mean().item())
    def p95_head(head, probe):
        for _ in range(20): head(probe)
        if device.type=='cuda': torch.cuda.synchronize(device)
        vals=[]
        for _ in range(200):
            t=time.perf_counter_ns(); head(probe)
            if device.type=='cuda': torch.cuda.synchronize(device)
            vals.append(time.perf_counter_ns()-t)
        vals.sort(); return vals[int(.95*len(vals))-1]/1e6
    audio_p95=p95_head(audio_head,torch.randn(1,ah.shape[-1],device=device)); text_p95=p95_head(text_head,torch.randn(1,th.shape[-1],device=device)); fusion_p95=p95_head(fusion_head,torch.randn(1,fh.shape[-1],device=device))
    rows_out=[]
    for i,row in enumerate(dev_rows):
        rows_out.append({'path_basename':Path(str(row['path'])).name,'source_intent_class':int(row['intent_class']),'audio_prediction':int(ap[i]),'text_prediction':int(tp[i]),'fusion_prediction':int(fp[i]),'audio_confidence':float(ac[i]),'text_confidence':float(tc[i]),'fusion_confidence':float(fc[i]),'audio_text_agree':bool(ap[i]==tp[i]),'fusion_matches_audio':bool(fp[i]==ap[i]),'fusion_matches_text':bool(fp[i]==tp[i])})
    payload={'schema':'hyperreactor.minds14.real-paired-replay/1','dataset':'PolyAI/minds14 zh-CN paired audio and transcription local parquet','seed':args.seed,'rows_total':len(rows),'dev_rows':len(dev_rows),'classes':audio_classes,'data_sha256':data_sha,'split_digest':split_digest,'checkpoints':{k:{'path_basename':Path(v).name,'sha256':hashlib.sha256(Path(v).read_bytes()).hexdigest(),'schema':s} for k,v,s in [('audio',args.audio_checkpoint,audio_schema),('text',args.text_checkpoint,text_schema),('fusion',args.fusion_checkpoint,fusion_schema)]},'accuracy':{'audio':acc(ap),'text':acc(tp),'fusion':acc(fp)},'agreement':{'audio_text':sum(r['audio_text_agree'] for r in rows_out)/len(rows_out),'fusion_audio':sum(r['fusion_matches_audio'] for r in rows_out)/len(rows_out),'fusion_text':sum(r['fusion_matches_text'] for r in rows_out)/len(rows_out),'audio_text_conflicts':sum(not r['audio_text_agree'] for r in rows_out)},'latency_ms':{'batch_audio_text_fusion_encode_p95':sorted(encode_wall)[int(.95*len(encode_wall))-1]/1e6,'audio_head_only_p95':audio_p95,'text_head_only_p95':text_p95,'fusion_head_only_p95':fusion_p95},'contract_cases':advise_contract_cases('minds14-fusion@'+hashlib.sha256(Path(args.fusion_checkpoint).read_bytes()).hexdigest()[:16]),'rows':rows_out,'device':str(device),'train_checkpoint_seed':45,'warning':'real paired audio and transcription replay on a generic 14-class banking benchmark. Source labels are preserved and never mapped to HyperReactor policy labels. Contract cases use intent=none only as an effect-free safety placeholder.'}
    args.out.parent.mkdir(parents=True,exist_ok=True); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8'); print(json.dumps({k:payload[k] for k in ('schema','seed','dev_rows','accuracy','agreement','latency_ms','contract_cases')},ensure_ascii=False,indent=2))

if __name__=='__main__': main()

