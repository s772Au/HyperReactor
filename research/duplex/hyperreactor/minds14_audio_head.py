"""Train a frozen Whisper encoder head on the licensed local MINDs14 subset."""
from __future__ import annotations
import argparse, hashlib, json, random, struct, time
from pathlib import Path
import torch
from torch import nn
from transformers import WhisperFeatureExtractor, WhisperModel

def mulaw_decode(data: bytes) -> torch.Tensor:
    values=[]
    for byte in data:
        value=(~byte)&0xff; sign=value&0x80; exponent=(value>>4)&7; mantissa=value&15
        sample=((mantissa<<3)+0x84)<<exponent
        values.append(-(sample-0x84) if sign else sample-0x84)
    return torch.tensor(values,dtype=torch.float32).clamp(-32768,32767)/32768.0

def decode_wave(raw: bytes) -> torch.Tensor:
    if raw[:4] != b'RIFF' or raw[8:12] != b'WAVE': raise ValueError('unsupported wave header')
    offset=12; fmt=None; payload=None
    while offset+8 <= len(raw):
        ident=raw[offset:offset+4]; size=struct.unpack_from('<I',raw,offset+4)[0]; body=raw[offset+8:offset+8+size]; offset += 8+size+(size&1)
        if ident==b'fmt ': fmt=body
        elif ident==b'data': payload=body
    if fmt is None or payload is None: raise ValueError('missing wave chunks')
    audio_format,channels,rate=struct.unpack_from('<HHI',fmt,0)
    if audio_format != 7 or channels != 1 or rate != 8000: raise ValueError(f'expected mono 8k mu-law, got {audio_format}/{channels}/{rate}')
    wave=mulaw_decode(payload)
    # Exact 2x linear interpolation is enough for this public 8 kHz subset.
    idx=torch.arange(wave.numel()*2,dtype=torch.float32)/2
    left=idx.floor().long().clamp_max(wave.numel()-1); right=(left+1).clamp_max(wave.numel()-1); frac=idx-left.float()
    return wave[left]*(1-frac)+wave[right]*frac

def macro_f1(y_true, y_pred, classes):
 scores=[]
 for k in classes:
  tp=sum(a==k and b==k for a,b in zip(y_true,y_pred)); fp=sum(a!=k and b==k for a,b in zip(y_true,y_pred)); fn=sum(a==k and b!=k for a,b in zip(y_true,y_pred)); p=tp/max(1,tp+fp); r=tp/max(1,tp+fn); scores.append(2*p*r/max(1e-12,p+r))
 return sum(scores)/len(scores)

def main():
 p=argparse.ArgumentParser(); p.add_argument('--model',required=True); p.add_argument('--parquet',required=True); p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0'); p.add_argument('--seed',type=int,default=43); p.add_argument('--epochs',type=int,default=35); p.add_argument('--batch',type=int,default=8); p.add_argument('--layers',type=int,default=1); p.add_argument('--mlp',action='store_true'); args=p.parse_args()
 if args.out.exists(): raise SystemExit('output exists')
 random.seed(args.seed); torch.manual_seed(args.seed); device=torch.device(args.device); started=time.perf_counter()
 import pyarrow.parquet as pq
 rows=pq.read_table(args.parquet,columns=['audio','intent_class','path']).to_pylist(); classes=sorted({int(r['intent_class']) for r in rows}); rng=random.Random(args.seed); rng.shuffle(rows); cut=int(len(rows)*.8); train_rows,dev_rows=rows[:cut],rows[cut:]
 extractor=WhisperFeatureExtractor.from_pretrained(args.model,local_files_only=True); encoder=WhisperModel.from_pretrained(args.model,local_files_only=True).to(device).eval()
 for q in encoder.parameters(): q.requires_grad_(False)
 def embed(items):
  all_emb=[]
  with torch.inference_mode():
   for i in range(0,len(items),args.batch):
    waves=[decode_wave(item['audio']['bytes']).numpy() for item in items[i:i+args.batch]]
    inp=extractor(waves,sampling_rate=16000,return_tensors='pt').input_features.to(device)
    encoded=encoder.encoder(inp,output_hidden_states=args.layers>1)
    if args.layers>1:
     all_emb.append(torch.cat([h.mean(1) for h in encoded.hidden_states[-args.layers:]],dim=-1).float())
    else:
     all_emb.append(encoded.last_hidden_state.mean(1).float())
  return torch.cat(all_emb)
 tx,dx=embed(train_rows),embed(dev_rows); ty=torch.tensor([int(r['intent_class']) for r in train_rows],device=device); dy=torch.tensor([int(r['intent_class']) for r in dev_rows],device=device)
 head=(nn.Sequential(nn.LayerNorm(tx.shape[-1]),nn.Linear(tx.shape[-1],256),nn.GELU(),nn.Dropout(.10),nn.Linear(256,len(classes))) if args.mlp else nn.Sequential(nn.LayerNorm(tx.shape[-1]),nn.Linear(tx.shape[-1],len(classes)))).to(device); opt=torch.optim.AdamW(head.parameters(),lr=.002 if args.mlp else .004,weight_decay=.02)
 for _ in range(args.epochs):
  order=torch.randperm(len(ty),device=device)
  for idx in order.split(64):
   opt.zero_grad(set_to_none=True); loss=nn.functional.cross_entropy(head(tx[idx]),ty[idx],label_smoothing=.01 if args.mlp else 0.0); loss.backward(); opt.step()
 with torch.inference_mode():
  logits=head(dx); pred=logits.argmax(1); ytrue=dy.cpu().tolist(); ypred=[classes[i] for i in pred.cpu().tolist()]; ytrue=[int(x) for x in ytrue]; acc=sum(a==b for a,b in zip(ytrue,ypred))/len(ytrue); f1=macro_f1(ytrue,ypred,classes); cm=[[sum(a==r and b==c for a,b in zip(ytrue,ypred)) for c in classes] for r in classes]
  probe=dx[:1]
  for _ in range(20): head(probe)
  if device.type=='cuda': torch.cuda.synchronize(device)
  values=[]
  for _ in range(200):
   t=time.perf_counter_ns(); head(probe)
   if device.type=='cuda': torch.cuda.synchronize(device)
   values.append(time.perf_counter_ns()-t)
  values.sort(); p95_head=values[int(.95*len(values))-1]/1e6
 payload={'schema':'hyperreactor.minds14-audio-intent.whisper-head/3','model':args.model,'encoder_layers_used':args.layers,'mlp_head':args.mlp,'dataset':'PolyAI/minds14 zh-CN local parquet','rows':len(rows),'train_rows':len(train_rows),'dev_rows':len(dev_rows),'classes':classes,'accuracy':acc,'macro_f1':f1,'confusion':cm,'p95_ms_head_only_after_frozen_encoder':p95_head,'train_seconds':time.perf_counter()-started,'device':str(device),'data_sha256':hashlib.sha256(Path(args.parquet).read_bytes()).hexdigest(),'warning':'licensed public 8 kHz mu-law subset, single language and generic banking intents; not HyperReactor stop/redirect labels'}
 args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'classes':classes,'state_dict':head.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8'); print(json.dumps(payload,ensure_ascii=False,sort_keys=True))
if __name__=='__main__': main()
