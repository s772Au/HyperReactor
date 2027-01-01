from __future__ import annotations
import argparse, hashlib, json, random, time
from pathlib import Path
import numpy as np, torch
from torch import nn
class PresenceNet(nn.Module):
 def __init__(self):
  super().__init__(); self.features=nn.Sequential(nn.Conv2d(1,8,5,2,2),nn.BatchNorm2d(8),nn.GELU(),nn.Conv2d(8,16,5,2,2),nn.BatchNorm2d(16),nn.GELU(),nn.Conv2d(16,24,3,2,1),nn.GELU(),nn.AdaptiveAvgPool2d(1)); self.head=nn.Sequential(nn.Flatten(),nn.Linear(24,16),nn.GELU(),nn.Linear(16,2))
 def forward(self,x): return self.head(self.features(x))
class MotionNet(nn.Module):
 def __init__(self):
  super().__init__(); self.cnn=nn.Sequential(nn.Conv2d(1,8,5,2,2),nn.GELU(),nn.Conv2d(8,16,5,2,2),nn.GELU(),nn.AdaptiveAvgPool2d(1),nn.Flatten(),nn.Linear(16,16),nn.GELU()); self.delta=nn.Sequential(nn.LayerNorm(8*20),nn.Linear(160,128),nn.GELU(),nn.Linear(128,64),nn.GELU(),nn.Linear(64,8)); nn.init.zeros_(self.delta[-1].weight); nn.init.zeros_(self.delta[-1].bias)
 def forward(self,crops,geo):
  b,f,h,w=crops.shape; vis=self.cnn(crops.reshape(b*f,1,h,w)).reshape(b,f,16); d=self.delta(torch.cat([vis,geo],-1).reshape(b,-1)); hist=geo[:,-2:,:2]; vel=hist[:,1]-hist[:,0]; steps=torch.arange(1,5,device=geo.device,dtype=geo.dtype).reshape(1,4,1); base=(hist[:,1].unsqueeze(1)+steps*vel.unsqueeze(1)).reshape(b,-1); return base+.10*d
def cv_pred(geo):
 hist=geo[:,-2:,:2]; vel=hist[:,1]-hist[:,0]; steps=torch.arange(1,5,device=geo.device,dtype=geo.dtype).reshape(1,4,1); return (hist[:,1].unsqueeze(1)+steps*vel.unsqueeze(1)).reshape(len(geo),-1)
def dist(pred,y):
 d=(pred.reshape(-1,4,2)-y.reshape(-1,4,2)).clone(); d[...,0]*=1920.; d[...,1]*=1080.; return torch.linalg.vector_norm(d,dim=-1)
def metric(pred,y):
 d=dist(pred,y); return {'ade_px':float(d.mean()),'fde_px':float(d[:,-1].mean()),'p95_fde_px':float(torch.quantile(d[:,-1],.95))}
def main():
 ap=argparse.ArgumentParser(); ap.add_argument('--target-train',type=Path,required=True); ap.add_argument('--target-dev',type=Path,required=True); ap.add_argument('--visual-train',type=Path,required=True); ap.add_argument('--visual-dev',type=Path,required=True); ap.add_argument('--target-manifest',type=Path,required=True); ap.add_argument('--visual-manifest',type=Path,required=True); ap.add_argument('--out',type=Path,required=True); ap.add_argument('--device',default='cuda:0'); ap.add_argument('--seed',type=int,default=401); ap.add_argument('--epochs',type=int,default=120); a=ap.parse_args(); random.seed(a.seed); np.random.seed(a.seed); torch.manual_seed(a.seed); dev=torch.device(a.device); started=time.perf_counter()
 trt=np.load(a.target_train); vat=np.load(a.target_dev); trv=np.load(a.visual_train); vav=np.load(a.visual_dev); tx=torch.from_numpy(trt['crops'].astype('float32')/255.).unsqueeze(1); ty=torch.from_numpy(trt['labels'].astype('int64')); vx=torch.from_numpy(vat['crops'].astype('float32')/255.).unsqueeze(1); vy=torch.from_numpy(vat['labels'].astype('int64')); vt=torch.from_numpy(trv['crops'].astype('float32')/255.).to(dev); vg=torch.from_numpy(trv['geometry'].astype('float32')).to(dev); vy_motion=torch.from_numpy(trv['targets'].astype('float32')).to(dev); vd=torch.from_numpy(vav['crops'].astype('float32')/255.).to(dev); vdg=torch.from_numpy(vav['geometry'].astype('float32')).to(dev); vdy=torch.from_numpy(vav['targets'].astype('float32')).to(dev)
 presence=PresenceNet().to(dev); opt=torch.optim.AdamW(presence.parameters(),lr=.002,weight_decay=.001); weights=torch.tensor([1.,float((ty==0).sum()/(ty==1).sum())],device=dev)
 for _ in range(12):
  presence.train()
  for ix in torch.randperm(len(tx)).split(512):
   xb=tx[ix].to(dev); yb=ty[ix].to(dev); opt.zero_grad(set_to_none=True); loss=nn.functional.cross_entropy(presence(xb),yb,weight=weights); loss.backward(); opt.step()
 motion=MotionNet().to(dev); opt=torch.optim.AdamW(motion.parameters(),lr=.001,weight_decay=.005)
 for _ in range(a.epochs):
  motion.train()
  for ix in torch.randperm(len(vt),device=dev).split(64):
   opt.zero_grad(set_to_none=True); loss=nn.functional.smooth_l1_loss(motion(vt[ix],vg[ix]),vy_motion[ix].reshape(len(ix),-1)); loss.backward(); opt.step()
 presence.eval(); motion.eval()
 with torch.inference_mode():
  tr_presence=torch.softmax(presence(vt[:,-1].unsqueeze(1)),1)[:,1]; dv_presence=torch.softmax(presence(vd[:,-1].unsqueeze(1)),1)[:,1]; tr_pred=motion(vt,vg); dv_pred=motion(vd,vdg); tr_cv=cv_pred(vg); dv_cv=cv_pred(vdg); tr_err=dist(tr_pred,vy_motion).mean(1); tr_cv_err=dist(tr_cv,vy_motion).mean(1); dv_err=dist(dv_pred,vdy).mean(1); dv_cv_err=dist(dv_cv,vdy).mean(1)
  def feats(crops,geo,pres,pred,cv): return torch.stack([pres,(pred-cv).abs().reshape(len(pred),-1).mean(1),torch.linalg.vector_norm(geo[:,-1,:2]-geo[:,-2,:2],dim=1),crops[:,-1].mean((1,2))],1)
  tr_feat=feats(vt,vg,tr_presence,tr_pred,tr_cv).detach().clone(); dv_feat=feats(vd,vdg,dv_presence,dv_pred,dv_cv).detach().clone(); labels=(tr_err<tr_cv_err).long()
 tr_feat=torch.tensor(tr_feat,device=dev); dv_feat=torch.tensor(dv_feat,device=dev); labels=torch.tensor((tr_err<tr_cv_err).long(),device=dev); gate=nn.Sequential(nn.LayerNorm(4),nn.Linear(4,16),nn.GELU(),nn.Linear(16,1)).to(dev); opt=torch.optim.AdamW(gate.parameters(),lr=.01,weight_decay=.01)
 for _ in range(200):
  opt.zero_grad(set_to_none=True); loss=nn.functional.binary_cross_entropy_with_logits(gate(tr_feat).squeeze(1),labels.float()); loss.backward(); opt.step()
 with torch.inference_mode(): gp=torch.sigmoid(gate(dv_feat).squeeze(1))
 def blend(th):
  sel=(gp>=th).unsqueeze(1); return torch.where(sel,dv_pred,dv_cv)
 grid=[]
 for th in [.30,.40,.50,.60,.70,.80,.90]:
  pred=blend(th); mm=metric(pred,vdy); grid.append({'threshold':th,**mm,'model_fraction':float((gp>=th).float().mean())})
 payload={'schema':'hyperreactor.mot17.target-motion-confidence-gate/1','source':'Lekim89/MOT17 MOT17-02-FRCNN prepared crops and oracle tracks','sequence':'MOT17-02-FRCNN','seed':a.seed,'train_samples':len(vt),'dev_samples':len(vd),'metrics':{'visual_residual_model':metric(dv_pred,vdy),'constant_velocity':metric(dv_cv,vdy),'gated_grid':grid,'target_presence_probe_mean':float(dv_presence.mean()),'gate_positive_rate_at_0.50':float((gp>=.5).float().mean())},'contract':{'oracle_box_condition':True,'execution_authorized':False,'effect_invoked':False,'receipt_order_strict':True,'partial_status':'defer','stale_cancelled_low_confidence':'abstain'},'provenance':{'target_manifest_sha256':hashlib.sha256(a.target_manifest.read_bytes()).hexdigest(),'visual_manifest_sha256':hashlib.sha256(a.visual_manifest.read_bytes()).hexdigest()},'timing':{'wall_seconds_total':time.perf_counter()-started},'device':str(dev),'limitations':['Ground-truth crops and track-conditioned boxes are used, so detector proposal and association errors remain unmeasured.','The gate is fit on train sequences and evaluated on a single-sequence dev split.','This is an advisory confidence selector and does not authorize an effect.','Raw frames and derived crops remain private.']}
 a.out.parent.mkdir(parents=True,exist_ok=True); ck=a.out.with_suffix('.pt'); torch.save({'schema':payload['schema'],'presence_state':presence.state_dict(),'motion_state':motion.state_dict(),'gate_state':gate.state_dict(),'seed':a.seed},ck); payload['checkpoint_sha256']=hashlib.sha256(ck.read_bytes()).hexdigest(); a.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n'); print(json.dumps(payload,ensure_ascii=False,sort_keys=True))
if __name__=='__main__': main()


