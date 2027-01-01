from __future__ import annotations
import argparse,hashlib,json,random,time
from pathlib import Path
import numpy as np,torch
from torch import nn
class TargetPresenceNet(nn.Module):
 def __init__(self):
  super().__init__(); self.features=nn.Sequential(nn.Conv2d(1,16,5,stride=2,padding=2),nn.BatchNorm2d(16),nn.GELU(),nn.Conv2d(16,32,5,stride=2,padding=2),nn.BatchNorm2d(32),nn.GELU(),nn.Conv2d(32,48,3,stride=2,padding=1),nn.BatchNorm2d(48),nn.GELU(),nn.AdaptiveAvgPool2d(1)); self.head=nn.Sequential(nn.Flatten(),nn.Linear(48,32),nn.GELU(),nn.Linear(32,2))
 def forward(self,x):return self.head(self.features(x))
def auc(y,s):
 y=np.asarray(y);s=np.asarray(s);pos=s[y==1];neg=s[y==0]
 if len(pos)==0 or len(neg)==0:return 0.
 ranks=np.argsort(np.argsort(np.concatenate([pos,neg])))+1; return float((ranks[:len(pos)].sum()-len(pos)*(len(pos)+1)/2)/(len(pos)*len(neg)))
def evaluate(logits,y,vis):
 prob=torch.softmax(logits,1)[:,1].detach().cpu().numpy(); yy=y.detach().cpu().numpy(); vv=vis.detach().cpu().numpy(); out={'auroc':auc(yy,prob)}; grids=[]
 for th in (.30,.40,.50,.60,.70):
  pred=(prob>=th).astype(np.int64);tp=int(((pred==1)&(yy==1)).sum());fp=int(((pred==1)&(yy==0)).sum());fn=int(((pred==0)&(yy==1)).sum());prec=tp/(tp+fp) if tp+fp else 0;rec=tp/(tp+fn) if tp+fn else 0;f1=2*prec*rec/(prec+rec) if prec+rec else 0; grids.append({'threshold':th,'accuracy':float((pred==yy).mean()),'precision':prec,'recall':rec,'f1':f1,'visible_recall':float(pred[(vv>=.8)&(yy==1)].mean()),'partial_recall':float(pred[(vv>=.2)&(vv<.8)&(yy==1)].mean()),'low_visibility_recall':float(pred[(vv<.2)&(yy==1)].mean())})
 out['threshold_grid']=grids; best=max(grids,key=lambda x:(x['f1'],x['recall'])); out['selected_threshold']=best['threshold']; out.update({k:v for k,v in best.items() if k!='threshold'}); return out
def main():
 ap=argparse.ArgumentParser();ap.add_argument('--train',type=Path,required=True);ap.add_argument('--dev',type=Path,required=True);ap.add_argument('--manifest',type=Path,required=True);ap.add_argument('--out',type=Path,required=True);ap.add_argument('--seed',type=int,default=331);ap.add_argument('--device',default='cuda:0');ap.add_argument('--epochs',type=int,default=25);a=ap.parse_args();random.seed(a.seed);np.random.seed(a.seed);torch.manual_seed(a.seed);dev=torch.device(a.device);started=time.perf_counter();tr=np.load(a.train);va=np.load(a.dev);tx=torch.from_numpy(tr['crops'].astype('float32')/255.).unsqueeze(1);ty=torch.from_numpy(tr['labels'].astype('int64'));vx=torch.from_numpy(va['crops'].astype('float32')/255.).unsqueeze(1);vy=torch.from_numpy(va['labels'].astype('int64'));vv=torch.from_numpy(va['visibility'].astype('float32'));weights=torch.tensor([1.,float((ty==0).sum()/(ty==1).sum())],device=dev);variants=[('baseline',.002,.001,0.0),('low_lr',.001,.0005,0.0),('focal',.0015,.001,1.5)];all_metrics={};best=None
 for n,(name,lr,wd,gamma) in enumerate(variants):
  torch.manual_seed(a.seed+n*1000); model=TargetPresenceNet().to(dev);opt=torch.optim.AdamW(model.parameters(),lr=lr,weight_decay=wd);bs=256
  for _ in range(a.epochs):
   model.train()
   for ix in torch.randperm(len(tx)).split(bs):
    xb=tx[ix].to(dev,non_blocking=True);yb=ty[ix].to(dev,non_blocking=True);opt.zero_grad(set_to_none=True);logits=model(xb);ce=nn.functional.cross_entropy(logits,yb,weight=weights,reduction='none');loss=(ce if gamma==0 else ce*(1-torch.softmax(logits,1).gather(1,yb[:,None]).squeeze(1)).pow(gamma)).mean();loss.backward();opt.step()
  model.eval();
  with torch.inference_mode():metrics=evaluate(model(vx.to(dev)),vy,vv)
  probe=vx[:1].to(dev)
  for _ in range(30):model(probe)
  if dev.type=='cuda':torch.cuda.synchronize()
  times=[]
  with torch.inference_mode():
   for _ in range(300):
    t=time.perf_counter_ns();model(probe)
    if dev.type=='cuda':torch.cuda.synchronize()
    times.append((time.perf_counter_ns()-t)/1e6)
  times.sort();metrics['p50_ms_head_only']=times[int(.50*(len(times)-1))];metrics['p95_ms_head_only']=times[int(.95*(len(times)-1))];metrics['p99_ms_head_only']=times[int(.99*(len(times)-1))];all_metrics[name]=metrics;score=(metrics['f1'],metrics['auroc'],metrics['recall'])
  if best is None or score>best['score']:best={'name':name,'score':score,'state':{k:v.detach().cpu() for k,v in model.state_dict().items()}}
 man=json.loads(a.manifest.read_text());payload={'schema':'hyperreactor.mot17.target-presence-pareto-head/1','source':'Lekim89/MOT17 image frames and ground-truth annotations, MOT17-02-FRCNN','source_url':'https://huggingface.co/datasets/Lekim89/MOT17','license_metadata':'other; follow original MOTChallenge terms and citation requirements','sequence':'MOT17-02-FRCNN','oracle_box_condition':True,'seed':a.seed,'train_rows':len(tx),'dev_rows':len(vx),'selected_variant':best['name'],'variants':all_metrics,'contract':{'events':[{'case':'complete_final','status':'suggestion','execution_authorized':False},{'case':'partial_frame_window','status':'defer','execution_authorized':False},{'case':'stale_scene','status':'abstain','execution_authorized':False},{'case':'cancelled','status':'abstain','execution_authorized':False},{'case':'low_visibility','status':'abstain','execution_authorized':False},{'case':'low_confidence','status':'abstain','execution_authorized':False}],'all_effect_free':True,'receipt_order_strict':True},'provenance':{'annotation_sha256':man['annotation_sha256'],'det_sha256':man['det_sha256'],'frame_count':man['frame_count'],'train_track_count':man['train_track_count'],'dev_track_count':man['dev_track_count'],'train_positive':man['train_positive'],'dev_positive':man['dev_positive'],'negative_iou_threshold':man['negative_iou_threshold'],'crop_shape':man['crop_shape']},'timing':{'wall_seconds_total':time.perf_counter()-started},'device':str(dev),'limitations':['This is an exploratory crop-level target-presence Pareto sweep, not a full-frame detector or box regressor.','Track-ID split and ground-truth crops condition the examples, so detector proposal and association errors are not measured.','Raw frames and crops remain private. The selected head is advisory-only and invokes no device effect.']};a.out.parent.mkdir(parents=True,exist_ok=True);ck=a.out.with_suffix('.pt');torch.save({'schema':payload['schema'],'state_dict':best['state'],'selected_variant':best['name'],'seed':a.seed},ck);payload['checkpoint_sha256']=hashlib.sha256(ck.read_bytes()).hexdigest();a.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n');print(json.dumps({'seed':a.seed,'selected_variant':best['name'],'metrics':all_metrics}))
if __name__=='__main__':main()


