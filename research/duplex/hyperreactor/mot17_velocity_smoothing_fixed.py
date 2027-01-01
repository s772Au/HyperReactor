from __future__ import annotations
import argparse,csv,hashlib,json,math,random,time
from pathlib import Path
import numpy as np
import torch

def load_tracks(path):
 tracks={}
 for row in csv.reader(path.open(encoding='utf-8')):
  if len(row)<9: continue
  frame,tid,x,y,w,h,mark,cls,vis=row[:9]
  if int(float(mark))!=1 or int(float(cls))!=1: continue
  tracks.setdefault(int(float(tid)),[]).append((int(float(frame)),(float(x)+float(w)/2)/1920.0,(float(y)+float(h)/2)/1080.0,float(vis)))
 return {k:sorted(v) for k,v in tracks.items()}
def make_samples(tracks,obs=8,horizon=4):
 out=[]
 for tid,pts in tracks.items():
  for i in range(0,len(pts)-obs-horizon+1):
   h=pts[i:i+obs]; y=pts[i+obs:i+obs+horizon]
   if any(h[j+1][0]-h[j][0]!=1 for j in range(obs-1)) or y[0][0]-h[-1][0]!=1 or any(y[j+1][0]-y[j][0]!=1 for j in range(horizon-1)): continue
   hh=np.asarray([[p[1],p[2]] for p in h],dtype=np.float32); yy=np.asarray([[p[1],p[2]] for p in y],dtype=np.float32); v=hh[-1]-hh[-2]; prev=hh[-2]-hh[-3]; acc=float(np.linalg.norm((v-prev)*np.asarray([1920.,1080.]))); vis=float(min(p[3] for p in h+y)); out.append((tid,hh,yy,v,prev,acc,vis))
 return out
def pred(s,alpha,threshold):
 _,h,y,v,prev,acc,vis=s; use=acc<=threshold; vv=alpha*v+(1-alpha)*prev if use else v; return h[-1]+np.arange(1,5,dtype=np.float32)[:,None]*vv,y

def metrics(samples,alpha,threshold):
 ds=[]
 for s in samples:
  p,y=pred(s,alpha,threshold); ds.append(np.linalg.norm((p-y)*np.asarray([1920.,1080.]),axis=1))
 d=np.concatenate(ds); f=np.asarray([x[-1] for x in ds]); return {'ade_px':float(d.mean()),'fde_px':float(f.mean()),'p95_fde_px':float(np.quantile(f,.95)),'ema_fraction':float(np.mean([s[5]<=threshold for s in samples]))}
def main():
 ap=argparse.ArgumentParser(); ap.add_argument('--annotations',type=Path,required=True); ap.add_argument('--out',type=Path,required=True); ap.add_argument('--seed',type=int,default=431); ap.add_argument('--alpha',type=float,default=.7); ap.add_argument('--acc-threshold',type=float,default=.4); args=ap.parse_args(); random.seed(args.seed); np.random.seed(args.seed); started=time.perf_counter(); raw=args.annotations.read_bytes(); tracks=load_tracks(args.annotations); samples=make_samples(tracks); tids=sorted(tracks); train_ids={tid for tid in tids if (tid+args.seed)%5<3}; train=[s for s in samples if s[0] in train_ids]; dev=[s for s in samples if s[0] not in train_ids]
 base=metrics(dev,1.0,-1); best=None; candidates=[]
 for alpha in [args.alpha]:
  for th in [args.acc_threshold]:
   m=metrics(train,alpha,float(th)); score=m['ade_px']+m['fde_px']+m['p95_fde_px']; candidates.append({'alpha':alpha,'threshold':float(th),'train':m,'score':score});
   if best is None or score<best['score']: best={'alpha':alpha,'threshold':float(th),'score':score,'train':m}
 selected=metrics(dev,best['alpha'],best['threshold']); ema=metrics(dev,.7,10.0); payload={'schema':'hyperreactor.mot17.velocity-smoothing-gate/1','source':'Lekim89/MOT17 annotation mirror, MOT17-02-FRCNN gt.txt','source_url':'https://huggingface.co/datasets/Lekim89/MOT17','license_metadata':'other; follow original MOTChallenge terms and citation requirements','sequence':'MOT17-02-FRCNN','annotation_sha256':hashlib.sha256(raw).hexdigest(),'seed':args.seed,'tracks_total':len(tracks),'samples_total':len(samples),'train_samples':len(train),'dev_samples':len(dev),'selection_policy':'fixed alpha and acceleration threshold formal validation','selected':{'alpha':best['alpha'],'acceleration_threshold_px':best['threshold'],'train_metrics':best['train'],'dev_metrics':selected},'metrics':{'constant_velocity':base,'selected_gate':selected,'ema_all':ema,'ade_delta_vs_constant_velocity_px':selected['ade_px']-base['ade_px'],'fde_delta_vs_constant_velocity_px':selected['fde_px']-base['fde_px'],'p95_fde_delta_vs_constant_velocity_px':selected['p95_fde_px']-base['p95_fde_px']},'contract':{'input':'annotation-only pedestrian centers','execution_authorized':False,'advisory_only':True,'partial_status':'defer','stale_cancelled_low_confidence':'abstain','receipt_order_strict':True},'timing':{'wall_seconds_total':time.perf_counter()-started},'device':'cpu-parameter-search','limitations':['Single MOT17 sequence and track-ID split.','The selected gate is a lightweight velocity smoother over constant velocity, not a production policy model.','It uses oracle track centers and does not measure detector association, calibration or physical capture.','Raw frames remain private.'],'search_top5':sorted(candidates,key=lambda x:x['score'])[:5]}
 args.out.parent.mkdir(parents=True,exist_ok=True); ck=args.out.with_suffix('.pt'); torch.save({'schema':payload['schema'],'alpha':best['alpha'],'acceleration_threshold_px':best['threshold'],'seed':args.seed},ck); payload['checkpoint_sha256']=hashlib.sha256(ck.read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n'); print(json.dumps(payload,ensure_ascii=False,sort_keys=True))
if __name__=='__main__': main()

