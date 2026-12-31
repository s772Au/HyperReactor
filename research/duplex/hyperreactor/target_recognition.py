"""Synthetic target recognition adapter with explicit abstention signals."""
from __future__ import annotations
import argparse, hashlib, json, random, time
from pathlib import Path
import torch
from torch import nn

def batch(n,rng,device,shifted=False):
 h=w=48; y=torch.zeros(n,3,device=device); x=torch.rand(n,1,h,w,device=device)*(.05 if not shifted else .11)
 for i in range(n):
  cx=rng.randrange(6,w-6); cy=rng.randrange(6,h-6); size=rng.choice([2,3,4]); x[i,0,cy-size:cy+size+1,cx-size:cx+size+1]=.8+.2*torch.rand(1,device=device)
  for _ in range(rng.randrange(0,4)):
   dx=rng.randrange(3,w-3); dy=rng.randrange(3,h-3); x[i,0,dy-2:dy+3,dx-2:dx+3]=.25+.15*torch.rand(1,device=device)
  if shifted and rng.random()<.12: x[i]*=.6
  y[i]=torch.tensor([cx/(w-1),cy/(h-1),1.0],device=device)
 return x.clamp(0,1),y

class Detector(nn.Module):
 def __init__(self):
  super().__init__(); self.net=nn.Sequential(nn.Conv2d(1,16,5,2,2),nn.SiLU(),nn.Conv2d(16,32,3,2,1),nn.SiLU(),nn.Conv2d(32,64,3,2,1),nn.SiLU()); self.head=nn.Sequential(nn.Flatten(),nn.Linear(64*6*6,128),nn.SiLU(),nn.Linear(128,3))
 def forward(self,x): return self.head(self.net(x).flatten(1)).sigmoid()

def main():
 p=argparse.ArgumentParser(); p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0'); p.add_argument('--seed',type=int,default=31); p.add_argument('--steps',type=int,default=800); args=p.parse_args(); device=torch.device(args.device); rng=random.Random(args.seed); torch.manual_seed(args.seed)
 m=Detector().to(device); opt=torch.optim.AdamW(m.parameters(),lr=.002); started=time.perf_counter()
 for _ in range(args.steps):
  xx,yy=batch(128,rng,device); opt.zero_grad(set_to_none=True); loss=nn.functional.smooth_l1_loss(m(xx),yy); loss.backward(); opt.step()
 with torch.inference_mode():
  xx,yy=batch(2048,rng,device,True); pred=m(xx); err=(pred[:,:2]-yy[:,:2]).norm(dim=1); visible=(pred[:,2]>.5); true=yy[:,2]>.5; precision=((visible&true).sum()/visible.sum().clamp_min(1)).item(); recall=((visible&true).sum()/true.sum().clamp_min(1)).item(); mae=err.mean().item(); p95=torch.quantile(err,.95).item()
 payload={'schema':'hyperreactor.target-recognizer.synthetic/1','seed':args.seed,'train_steps':args.steps,'eval_samples':len(yy),'center_mae_normalized':mae,'center_p95_normalized':p95,'presence_precision':precision,'presence_recall':recall,'device':str(device),'train_seconds':time.perf_counter()-started,'warning':'synthetic bright-square/distractor scenes only; coordinates are observations and never device commands'}
 args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'state_dict':m.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,indent=2)+'\n'); print(json.dumps(payload,sort_keys=True))
if __name__=='__main__': main()
