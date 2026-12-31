"""Train a small causal GRU to forecast a target track with missing/noisy fixes."""
from __future__ import annotations
import argparse, hashlib, json, random, time
from pathlib import Path
import torch
from torch import nn

def make_batch(n, steps, rng, device):
 t=torch.arange(steps+1,device=device).float()[None,:]; v=(torch.rand(n,2,device=device)*2-1)*2.5; a=(torch.rand(n,2,device=device)*2-1)*.35; start=torch.rand(n,2,device=device)*40
 truth=start[:,None,:]+t[...,None]*v[:,None,:]+.5*(t[...,None]**2)*a[:,None,:]
 obs=truth[:,:steps]+torch.randn(n,steps,2,device=device)*.35; mask=(torch.rand(n,steps,device=device)>.18).float()
 # Forward-fill missing detections and express the sequence relative to the
 # latest available fix. This preserves motion while avoiding absolute-origin
 # memorization and gives the network an explicit missingness channel.
 filled=obs.clone()
 for i in range(1,steps): filled[:,i]=torch.where(mask[:,i,None]>0,filled[:,i],filled[:,i-1])
 rel=filled-filled[:,-1,None]; inp=torch.cat([rel.reshape(n,-1),mask],-1)
 return inp,truth[:,steps]-filled[:,-1],filled

class Predictor(nn.Module):
 def __init__(self): super().__init__(); self.head=nn.Sequential(nn.Linear(8*2+8,128),nn.SiLU(),nn.Linear(128,64),nn.SiLU(),nn.Linear(64,2))
 def forward(self,x): return self.head(x)

def main():
 p=argparse.ArgumentParser(); p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0'); p.add_argument('--seed',type=int,default=37); p.add_argument('--steps',type=int,default=1000); args=p.parse_args(); torch.manual_seed(args.seed); rng=random.Random(args.seed); device=torch.device(args.device); m=Predictor().to(device); opt=torch.optim.AdamW(m.parameters(),lr=.003); started=time.perf_counter()
 for _ in range(args.steps):
  x,target,_=make_batch(256,8,rng,device); opt.zero_grad(set_to_none=True); loss=nn.functional.smooth_l1_loss(m(x),target); loss.backward(); opt.step()
 with torch.inference_mode():
  x,target,history=make_batch(4096,8,rng,device); pred=m(x); model_err=(pred-target).norm(dim=1)
  # `target` is a relative delta. Compare the learned delta with the same
  # coordinate-frame constant-velocity delta.
  base_delta=history[:,-1]-history[:,-2]; base_err=(base_delta-target).norm(dim=1)
  payload={'schema':'hyperreactor.motion-predictor.synthetic/2','seed':args.seed,'train_steps':args.steps,'eval_samples':len(target),'model_mae_px':model_err.mean().item(),'model_p95_px':torch.quantile(model_err,.95).item(),'constant_velocity_mae_px':base_err.mean().item(),'constant_velocity_p95_px':torch.quantile(base_err,.95).item(),'device':str(device),'train_seconds':time.perf_counter()-started,'warning':'synthetic constant-acceleration tracks with missing/noisy detections; forecast remains advisory'}
 args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'state_dict':m.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,indent=2)+'\n'); print(json.dumps(payload,sort_keys=True))
if __name__=='__main__': main()
