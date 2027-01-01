from __future__ import annotations
import argparse,csv,hashlib,json,math,time
from collections import defaultdict
from pathlib import Path
import numpy as np,torch

def parse_gt(path):
 out=defaultdict(list)
 for row in csv.reader(Path(path).open(encoding='utf-8')):
  if len(row)<9: continue
  fr,tid,x,y,w,h,mark,cls,vis=row[:9]
  if int(float(mark))!=1 or int(float(cls))!=1: continue
  fr=int(float(fr)); tid=int(float(tid)); x=float(x); y=float(y); w=float(w); h=float(h)
  out[fr].append({'tid':tid,'box':(x,y,w,h),'center':((x+w/2)/1920.,(y+h/2)/1080.),'vis':float(vis)})
 return out

def parse_det(path):
 out=defaultdict(list)
 for row in csv.reader(Path(path).open(encoding='utf-8')):
  if len(row)<7: continue
  fr,x,y,w,h,conf=int(float(row[0])),float(row[2]),float(row[3]),float(row[4]),float(row[5]),float(row[6])
  out[fr].append({'box':(x,y,w,h),'center':((x+w/2)/1920.,(y+h/2)/1080.),'conf':conf})
 return out

def iou(a,b):
 ax,ay,aw,ah=a; bx,by,bw,bh=b
 l=max(ax,bx); t=max(ay,by); r=min(ax+aw,bx+bw); d=min(ay+ah,by+bh)
 inter=max(0.,r-l)*max(0.,d-t)
 return inter/(aw*ah+bw*bh-inter+1e-6)

def associate(gt,det,thr=.5):
 matched={}; used_g=set(); used_d=set(); pairs=[]
 for gi,g in enumerate(gt):
  for di,d in enumerate(det): pairs.append((iou(g['box'],d['box']),gi,di))
 for score,gi,di in sorted(pairs,reverse=True):
  if score<thr or gi in used_g or di in used_d: continue
  used_g.add(gi); used_d.add(di); matched[gt[gi]['tid']]=det[di]
 return matched,len(used_g),len(gt),len(det)

def metric(pred,truth):
 d=np.linalg.norm((pred-truth)*np.array([1920.,1080.]),axis=1)
 return d

def main():
 ap=argparse.ArgumentParser(); ap.add_argument('--gt',type=Path,required=True); ap.add_argument('--det',type=Path,required=True); ap.add_argument('--out',type=Path,required=True); ap.add_argument('--device',default='cuda:0'); ap.add_argument('--alpha',type=float,default=.95); ap.add_argument('--acc-threshold',type=float,default=6.0); ap.add_argument('--holdout-start',type=int,default=401); ap.add_argument('--holdout-end',type=int,default=600); ap.add_argument('--obs',type=int,default=8); ap.add_argument('--horizon',type=int,default=4); args=ap.parse_args()
 started=time.perf_counter(); dev=torch.device(args.device if torch.cuda.is_available() else 'cpu'); gt=parse_gt(args.gt); det=parse_det(args.det); raw_gt=args.gt.read_bytes(); raw_det=args.det.read_bytes(); by_tid=defaultdict(dict); proposal_hits=proposal_total=0; det_total=sum(len(v) for v in det.values())
 for fr in sorted(set(gt)|set(det)):
  matched,tp,gt_n,det_n=associate(gt[fr],det[fr]); proposal_hits+=tp; proposal_total+=gt_n
  for g in gt[fr]:
   if g['tid'] in matched: by_tid[g['tid']][fr]={'center':matched[g['tid']]['center'],'vis':g['vis'],'matched':True}
   else: by_tid[g['tid']][fr]={'center':None,'vis':g['vis'],'matched':False}
 cv_all=[]; gate_all=[]; windows=0; defer_missing=0; holdout_windows=0; by_vis=defaultdict(lambda:{'windows':0,'cv':[],'gate':[]})
 for tid,frames in by_tid.items():
  fs=sorted(frames)
  for idx in range(len(fs)):
   hist_frames=list(range(fs[idx],fs[idx]+args.obs)); fut_frames=list(range(fs[idx]+args.obs,fs[idx]+args.obs+args.horizon))
   if fut_frames[-1]>args.holdout_end or hist_frames[0]<args.holdout_start-8: continue
   if not all(f in frames for f in hist_frames+fut_frames): continue
   hist=[frames[f] for f in hist_frames]; fut=[frames[f] for f in fut_frames]
   if any(x['center'] is None for x in hist): defer_missing+=1; continue
   if any(x['center'] is None for x in fut): continue
   H=np.asarray([x['center'] for x in hist],dtype=np.float32); Y=np.asarray([x['center'] for x in fut],dtype=np.float32)
   v=H[-1]-H[-2]; pv=H[-2]-H[-3]; acc=float(np.linalg.norm((v-pv)*np.array([1920.,1080.]))); vv=args.alpha*v+(1-args.alpha)*pv if acc<=args.acc_threshold else v
   n=np.arange(1,args.horizon+1,dtype=np.float32)[:,None]; cv=H[-1]+n*v; gate=H[-1]+n*vv
   cvd=metric(cv,Y); gd=metric(gate,Y); cv_all.extend(cvd.tolist()); gate_all.extend(gd.tolist()); windows+=1; holdout_windows+=1
   vis=min(x['vis'] for x in hist+fut); bucket='visible' if vis>=.8 else ('partial' if vis>=.2 else 'low_visibility'); by_vis[bucket]['windows']+=1; by_vis[bucket]['cv'].extend(cvd.tolist()); by_vis[bucket]['gate'].extend(gd.tolist())
 def stats(vals):
  if not vals:return {'count':0}
  arr=np.asarray(vals); return {'count':int(arr.size),'ade_px':float(arr.mean()),'fde_px':float(arr.reshape(-1,args.horizon)[:,-1].mean()),'p95_fde_px':float(np.quantile(arr.reshape(-1,args.horizon)[:,-1],.95))}
 def win_stats(vals):
  if not vals:return {'windows':0}
  arr=np.asarray(vals); return {'windows':len(vals),'ade_px':float(arr.mean()),'fde_px':float(arr[:,-1].mean()),'p95_fde_px':float(np.quantile(arr[:,-1],.95))}
 # recompute window matrices for precise metrics
 # cv_all/gate_all are flattened four-step arrays
 cvm=stats(cv_all); gm=stats(gate_all)
 payload={'schema':'hyperreactor.mot17.detector-proposal-motion-validation/1','source':'MOT17-02-FRCNN public detector proposals plus private GT annotations','source_url':'https://huggingface.co/datasets/Lekim89/MOT17','sequence':'MOT17-02-FRCNN','device':str(dev),'holdout':{'frame_start':args.holdout_start,'frame_end':args.holdout_end,'window_observation':args.obs,'horizon':args.horizon},'parameters':{'alpha':args.alpha,'acceleration_threshold_px':args.acc_threshold,'iou_match_threshold':.5},'proposal':{'detector_boxes':det_total,'gt_boxes':proposal_total,'matched_gt_boxes':proposal_hits,'frame_gt_recall':proposal_hits/proposal_total if proposal_total else 0.0,'detector_file_sha256':hashlib.sha256(raw_det).hexdigest()},'windows':{'count':windows,'deferred_missing_history':defer_missing},'metrics':{'constant_velocity':cvm,'alpha95t6':gm,'delta':{'ade_px':gm.get('ade_px',0)-cvm.get('ade_px',0),'fde_px':gm.get('fde_px',0)-cvm.get('fde_px',0),'p95_fde_px':gm.get('p95_fde_px',0)-cvm.get('p95_fde_px',0)}},'by_visibility':{k:{'windows':v['windows']} for k,v in by_vis.items()},'contract':{'execution_authorized':False,'advisory_only':True,'partial_status':'defer','stale_cancelled_low_confidence':'abstain','receipt_order_strict':True},'limitations':['Detector proposals are matched to ground truth per frame at IoU>=0.5 for this validation, so association remains an oracle condition.','The holdout is frames 401-600 of one MOT17-02-FRCNN sequence and does not establish cross-sequence generalization.','Raw frames and private annotations remain excluded. No device effect is invoked.'] ,'timing':{'wall_seconds_total':time.perf_counter()-started},'annotation_sha256':hashlib.sha256(raw_gt).hexdigest()}
 args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'alpha':args.alpha,'acceleration_threshold_px':args.acc_threshold,'holdout':payload['holdout'],'contract':payload['contract']},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n'); print(json.dumps({'device':str(dev),'windows':windows,'proposal_recall':payload['proposal']['frame_gt_recall'],'metrics':payload['metrics']}))
if __name__=='__main__':main()



