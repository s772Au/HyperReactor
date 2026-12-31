"""Frozen Whisper encoder + four-way audio intent head on controlled tones."""
from __future__ import annotations
import argparse, hashlib, json, math, random, time
from pathlib import Path
import torch
from torch import nn
from transformers import WhisperFeatureExtractor, WhisperModel

LABELS=("stop","redirect","query","none")
FREQS={"stop":330.0,"redirect":550.0,"query":770.0,"none":990.0}

def make_wave(label, rng, n=16000, sr=16000):
    t=torch.arange(n,dtype=torch.float32)/sr
    f=FREQS[label] * (1 + rng.uniform(-.015,.015))
    wave=.25*torch.sin(2*math.pi*f*t + rng.uniform(0,math.pi))
    wave += .10*torch.sin(2*math.pi*(f*2.01)*t)
    noise=torch.rand(n)*2-1
    wave += noise*rng.uniform(.0,.08)
    if rng.random()<.18: wave[:rng.randrange(1000,4000)] *= .1
    return wave.clamp(-1,1).numpy()

def main():
 p=argparse.ArgumentParser(); p.add_argument('--model',required=True); p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0'); p.add_argument('--seed',type=int,default=23); p.add_argument('--per-label',type=int,default=180); p.add_argument('--epochs',type=int,default=30); args=p.parse_args()
 if args.out.exists(): raise SystemExit('output exists')
 random.seed(args.seed); torch.manual_seed(args.seed); rng=random.Random(args.seed); device=torch.device(args.device)
 extractor=WhisperFeatureExtractor.from_pretrained(args.model,local_files_only=True)
 base=WhisperModel.from_pretrained(args.model,local_files_only=True).to(device).eval()
 for q in base.parameters(): q.requires_grad_(False)
 waves=[]; ys=[]
 for label in LABELS:
  for _ in range(args.per_label): waves.append(make_wave(label,rng)); ys.append(LABELS.index(label))
 order=list(range(len(ys))); rng.shuffle(order); waves=[waves[i] for i in order]; ys=[ys[i] for i in order]
 # WhisperFeatureExtractor returns [batch,80,3000].
 feats=[]
 started=time.perf_counter()
 with torch.inference_mode():
  for i in range(0,len(waves),16):
   inp=extractor(waves[i:i+16],sampling_rate=16000,return_tensors='pt').input_features.to(device)
   hidden=base.encoder(inp).last_hidden_state.mean(1).float()
   feats.append(hidden)
 x=torch.cat(feats); y=torch.tensor(ys,device=device)
 cut=int(.8*len(y)); tx,dx=x[:cut],x[cut:]; ty,dy=y[:cut],y[cut:]
 head=nn.Sequential(nn.LayerNorm(x.shape[-1]),nn.Linear(x.shape[-1],len(LABELS))).to(device); opt=torch.optim.AdamW(head.parameters(),lr=.004,weight_decay=.02)
 for _ in range(args.epochs):
  idx=torch.randperm(len(ty),device=device) if False else torch.randperm(len(ty),device=device)
  # Keep all training examples in one deterministic batch.
  opt.zero_grad(set_to_none=True); loss=nn.functional.cross_entropy(head(tx),ty); loss.backward(); opt.step()
 with torch.inference_mode():
  logits=head(dx); pred=logits.argmax(1); acc=(pred==dy).float().mean().item(); cm=torch.zeros((4,4),dtype=torch.int64)
  for a,b in zip(dy.cpu(),pred.cpu()): cm[a,b]+=1
  probe=extractor([make_wave('stop',rng)],sampling_rate=16000,return_tensors='pt').input_features.to(device)
  for _ in range(5): head(base.encoder(probe).last_hidden_state.mean(1).float())
  if device.type=='cuda': torch.cuda.synchronize(device)
  values=[]
  for _ in range(50):
   t=time.perf_counter_ns(); head(base.encoder(probe).last_hidden_state.mean(1).float());
   if device.type=='cuda': torch.cuda.synchronize(device)
   values.append(time.perf_counter_ns()-t)
  values.sort(); p95=values[int(.95*len(values))-1]/1e6
 payload={'schema':'hyperreactor.audio-intent.whisper-head/1','model':args.model,'labels':LABELS,'seed':args.seed,'samples':len(y),'train_samples':len(ty),'dev_samples':len(dy),'accuracy':acc,'confusion':cm.tolist(),'p95_ms_frozen_encoder_plus_head':p95,'train_seconds':time.perf_counter()-started,'device':str(device),'warning':'controlled tone/noise audio, not speech or microphone evidence'}
 args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'model':args.model,'labels':LABELS,'state_dict':head.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,indent=2)+'\n'); print(json.dumps(payload,sort_keys=True))
if __name__=='__main__': main()
