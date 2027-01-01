"""Robust synthetic motion forecast with missing, outlier and irregular fixes.

The output is a relative forecast for a future observation. It remains advisory
and carries no actuator or device command.
"""
from __future__ import annotations
import argparse, hashlib, json, random, time
from pathlib import Path
import torch
from torch import nn

OBS = 8
class Predictor(nn.Module):
    def __init__(self):
        super().__init__()
        self.head = nn.Sequential(nn.Linear(OBS*2 + OBS + OBS, 160), nn.SiLU(), nn.Linear(160, 96), nn.SiLU(), nn.Linear(96, 2))
    def forward(self, x): return self.head(x)

def make_batch(n, rng, device, *, missing=.18, outlier=.08, irregular=True):
    dts = torch.rand(n, OBS+1, device=device) * .8 + .6 if irregular else torch.ones(n, OBS+1, device=device)
    v = (torch.rand(n, 2, device=device) * 2 - 1) * 3.0
    a = (torch.rand(n, 2, device=device) * 2 - 1) * .55
    j = (torch.rand(n, 2, device=device) * 2 - 1) * .08
    start = torch.rand(n, 2, device=device) * 40
    positions = [start]
    velocity = v
    for k in range(OBS):
        dt = dts[:, k:k+1]
        velocity = velocity + a * dt + .5 * j * (dt ** 2)
        positions.append(positions[-1] + velocity * dt)
    dt = dts[:, OBS:OBS+1]
    velocity = velocity + a * dt + .5 * j * (dt ** 2)
    target = positions[-1] + velocity * dt
    truth = torch.stack(positions, dim=1) # n, OBS+1, 2
    obs = truth[:, 1:] + torch.randn(n, OBS, 2, device=device) * .35
    mask = (torch.rand(n, OBS, device=device) > missing).float()
    # Missing runs emulate a short occlusion. Ensure a valid anchor remains.
    for i in range(n):
        if rng.random() < .35:
            start_i = rng.randrange(1, OBS-1); length = rng.choice([2, 2, 3]); mask[i, start_i:min(OBS, start_i+length)] = 0
        if mask[i].sum() < 2: mask[i, -2:] = 1
    outlier_mask = (torch.rand(n, OBS, device=device) < outlier).float() * mask
    obs = obs + torch.randn(n, OBS, 2, device=device) * outlier_mask[..., None] * 2.8
    filled = obs.clone()
    # Forward fill with the first observed point as anchor.
    for i in range(n):
        valid = torch.where(mask[i] > 0)[0]
        first = valid[0].item() if len(valid) else 0
        filled[i, :first] = obs[i, first]
        for k in range(first+1, OBS):
            if mask[i,k] == 0: filled[i,k] = filled[i,k-1]
    latest = filled[:, -1]
    rel = filled - latest[:, None, :]
    dt_obs = dts[:, :OBS] / dts[:, :OBS].mean(1, keepdim=True).clamp_min(.1)
    inp = torch.cat([rel.reshape(n, -1), mask, dt_obs], dim=1)
    return inp, target - latest, filled, mask, dts

def baseline_delta(filled, mask, dts):
    n = len(filled); out = torch.zeros(n,2,device=filled.device)
    for i in range(n):
        valid = torch.where(mask[i] > 0)[0]
        last = valid[-1].item() if len(valid) else OBS-1
        prev = valid[-2].item() if len(valid) >= 2 else max(0,last-1)
        dt = dts[i,last].clamp_min(.1)
        vel = (filled[i,last] - filled[i,prev]) / dt
        out[i] = vel * dts[i,OBS]
    return out

def evaluate(model, rng, device, *, missing, outlier, irregular, name):
    with torch.inference_mode():
        x,target,history,mask,dts = make_batch(4096, rng, device, missing=missing, outlier=outlier, irregular=irregular)
        pred = model(x); base = baseline_delta(history,mask,dts)
        me = (pred-target).norm(dim=1); be=(base-target).norm(dim=1)
        return {'slice':name,'samples':len(target),'missing_rate':float(1-mask.mean()),'model_mae_px':me.mean().item(),'model_p95_px':torch.quantile(me,.95).item(),'constant_velocity_mae_px':be.mean().item(),'constant_velocity_p95_px':torch.quantile(be,.95).item(),'model_better_fraction':(me<be).float().mean().item()}

def main():
    p=argparse.ArgumentParser(); p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0'); p.add_argument('--seed',type=int,default=82); p.add_argument('--steps',type=int,default=1800); args=p.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    torch.manual_seed(args.seed); rng=random.Random(args.seed); device=torch.device(args.device); model=Predictor().to(device); opt=torch.optim.AdamW(model.parameters(),lr=.0025,weight_decay=.015); started=time.perf_counter(); model.train()
    for _ in range(args.steps):
        x,y,_,_,_=make_batch(256,rng,device,missing=.22,outlier=.10,irregular=True); opt.zero_grad(set_to_none=True); loss=nn.functional.smooth_l1_loss(model(x),y); loss.backward(); opt.step()
    model.eval(); slices=[evaluate(model,rng,device,missing=0.0,outlier=0.0,irregular=False,name='clean'),evaluate(model,rng,device,missing=.25,outlier=.12,irregular=True,name='missing_outlier_irregular'),evaluate(model,rng,device,missing=.45,outlier=.18,irregular=True,name='heavy_occlusion')]
    payload={'schema':'hyperreactor.motion-predictor.synthetic-robust/1','seed':args.seed,'train_steps':args.steps,'device':str(device),'train_seconds':time.perf_counter()-started,'slices':slices,'warning':'synthetic constant-acceleration/jerk tracks with irregular intervals, missing runs and outlier fixes; forecast remains advisory and is not a physical action'}
    args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'state_dict':model.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8'); print(json.dumps(payload,ensure_ascii=False,sort_keys=True))
if __name__=='__main__': main()

