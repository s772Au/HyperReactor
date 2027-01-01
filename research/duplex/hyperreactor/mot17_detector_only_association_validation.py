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

def parse_det(path,conf_thr):
 out=defaultdict(list)
 for row in csv.reader(Path(path).open(encoding='utf-8')):
  if len(row)<7: continue
  fr,x,y,w,h,conf=int(float(row[0])),float(row[2]),float(row[3]),float(row[4]),float(row[5]),float(row[6])
  if conf < conf_thr: continue
  out[fr].append({'box':(x,y,w,h),'center':((x+w/2)/1920.,(y+h/2)/1080.),'conf':conf})
 return out

def iou(a,b):
 ax,ay,aw,ah=a; bx,by,bw,bh=b
 l=max(ax,bx); t=max(ay,by); r=min(ax+aw,bx+bw); d=min(ay+ah,by+bh)
 inter=max(0.,r-l)*max(0.,d-t)
 return inter/(aw*ah+bw*bh-inter+1e-6)

def dist_px(a,b):
 return float(np.linalg.norm((np.asarray(a)-np.asarray(b))*np.array([1920.,1080.])))

def associate_detector(det,max_dist_px=120.,min_iou=.05,max_missed=1):
 tracks={}; active={}; next_tid=0; assigned=0; new_count=0; total=0
 for fr in sorted(det):
  ds=sorted(det[fr],key=lambda d:d['conf'],reverse=True); total+=len(ds)
  used=set(); pairs=[]
  for tid,tr in active.items():
   for di,d in enumerate(ds):
    pairs.append((iou(tr['box'],d['box']),-dist_px(tr['center'],d['center']),tid,di))
  # prefer overlap then distance, allowing low-overlap close detections
  for ov,negdist,tid,di in sorted(pairs,key=lambda x:(x[0],x[1]),reverse=True):
   if di in used or tid not in active: continue
   d=ds[di]; dp=-negdist
   if ov < min_iou and dp > max_dist_px: continue
   used.add(di); active[tid]={'box':d['box'],'center':d['center'],'last':fr,'missed':0}; tracks.setdefault(tid,{})[fr]=d; assigned+=1
  for tid in list(active):
   if active[tid]['last'] != fr:
    active[tid]['missed']+=1
    if active[tid]['missed']>max_missed: del active[tid]
  for di,d in enumerate(ds):
   if di in used: continue
   tid=next_tid; next_tid+=1; active[tid]={'box':d['box'],'center':d['center'],'last':fr,'missed':0}; tracks[tid]={fr:d}; new_count+=1
 return tracks,{'detector_boxes':total,'track_count':len(tracks),'matched_links':assigned,'new_tracks':new_count}

def metric(pred,truth):
 return np.linalg.norm((pred-truth)*np.array([1920.,1080.]),axis=1)

def main():
 ap=argparse.ArgumentParser(); ap.add_argument('--gt',type=Path,required=True); ap.add_argument('--det',type=Path,required=True); ap.add_argument('--out',type=Path,required=True); ap.add_argument('--device',default='cuda:0'); ap.add_argument('--alpha',type=float,default=.95); ap.add_argument('--acc-threshold',type=float,default=6.); ap.add_argument('--holdout-start',type=int,default=401); ap.add_argument('--holdout-end',type=int,default=600); ap.add_argument('--obs',type=int,default=4); ap.add_argument('--horizon',type=int,default=2); ap.add_argument('--conf-threshold',type=float,default=.2); ap.add_argument('--max-dist-px',type=float,default=120.); ap.add_argument('--max-missed',type=int,default=1); args=ap.parse_args()
 started=time.perf_counter(); dev=torch.device(args.device if torch.cuda.is_available() else 'cpu'); gt=parse_gt(args.gt); det=parse_det(args.det,args.conf_threshold); tracks,assoc=associate_detector(det,args.max_dist_px,.05,args.max_missed)
 cv_all=[]; gate_all=[]; windows=0; unmatched_last=0; no_future=0; consistency=[]; by_vis=defaultdict(lambda:{'windows':0})
 gt_by_frame=gt
 for tid,frames in tracks.items():
  for start in range(args.holdout_start,args.holdout_end-args.obs-args.horizon+2):
   hist_frames=list(range(start,start+args.obs)); fut_frames=list(range(start+args.obs,start+args.obs+args.horizon))
   if not all(f in frames for f in hist_frames+fut_frames): continue
   last=frames[hist_frames[-1]]
   gbest=None; best=-1.
   for g in gt_by_frame[hist_frames[-1]]:
    ov=iou(last['box'],g['box'])
    if ov>best: best=ov; gbest=g
   if gbest is None or best<.5: unmatched_last+=1; continue
   truth=[]
   for f in fut_frames:
    tg=[g for g in gt_by_frame[f] if g['tid']==gbest['tid']]
    if not tg: no_future+=1; truth=[]; break
    truth.append(tg[0]['center'])
   if not truth: continue
   H=np.asarray([frames[f]['center'] for f in hist_frames],dtype=np.float32); Y=np.asarray(truth,dtype=np.float32)
   v=H[-1]-H[-2]; pv=H[-2]-H[-3]; acc=float(np.linalg.norm((v-pv)*np.array([1920.,1080.]))); vv=args.alpha*v+(1-args.alpha)*pv if acc<=args.acc_threshold else v
   n=np.arange(1,args.horizon+1,dtype=np.float32)[:,None]; cv=H[-1]+n*v; gate=H[-1]+n*vv
   cvd=metric(cv,Y); gd=metric(gate,Y); cv_all.extend(cvd.tolist()); gate_all.extend(gd.tolist()); windows+=1
   # identity consistency of detector-only track against GT at each observed frame, for audit only
   ids=[]
   for f in hist_frames:
    bestf=-1.; tidf=None
    for g in gt_by_frame[f]:
     ov=iou(frames[f]['box'],g['box'])
     if ov>bestf: bestf=ov; tidf=g['tid']
    ids.append(tidf if bestf>=.5 else None)
   consistency.append(float(sum(x==gbest['tid'] for x in ids)/len(ids)))
   vis=min(g['vis'] for g in gt_by_frame[hist_frames[-1]] if g['tid']==gbest['tid'])
   by_vis['visible' if vis>=.8 else ('partial' if vis>=.2 else 'low_visibility')]['windows']+=1
 def stats(vals):
  if not vals:return {'count':0}
  arr=np.asarray(vals); mat=arr.reshape(-1,args.horizon)
  return {'count':int(arr.size),'ade_px':float(arr.mean()),'fde_px':float(mat[:,-1].mean()),'p95_fde_px':float(np.quantile(mat[:,-1],.95))}
 cv=stats(cv_all); gm=stats(gate_all)
 payload={'schema':'hyperreactor.mot17.detector-only-association-motion-validation/1','source':'MOT17-02-FRCNN public detector proposals with detector-only greedy association; private GT evaluation only','source_url':'https://huggingface.co/datasets/Lekim89/MOT17','sequence':'MOT17-02-FRCNN','device':str(dev),'holdout':{'frame_start':args.holdout_start,'frame_end':args.holdout_end,'window_observation':args.obs,'horizon':args.horizon},'parameters':{'alpha':args.alpha,'acceleration_threshold_px':args.acc_threshold,'conf_threshold':args.conf_threshold,'max_dist_px':args.max_dist_px,'max_missed':args.max_missed,'iou_eval_match_threshold':.5},'association':{**assoc,'valid_windows':windows,'unmatched_last_observation':unmatched_last,'no_future_gt':no_future,'mean_identity_consistency':float(np.mean(consistency)) if consistency else 0.0},'windows':{'count':windows},'metrics':{'constant_velocity':cv,'alpha95t6':gm,'delta':{'ade_px':gm.get('ade_px',0)-cv.get('ade_px',0),'fde_px':gm.get('fde_px',0)-cv.get('fde_px',0),'p95_fde_px':gm.get('p95_fde_px',0)-cv.get('p95_fde_px',0)}},'by_visibility':dict(by_vis),'contract':{'execution_authorized':False,'advisory_only':True,'partial_status':'defer','stale_cancelled_low_confidence':'abstain','receipt_order_strict':True},'limitations':['Detector-only greedy association uses proposal boxes and confidence only for history. Ground truth is used only to assign the final observed box to an evaluation identity and to score future positions.','One MOT17-02-FRCNN sequence and one temporal holdout remain, so this does not establish cross-sequence generalization.','Raw frames and private annotations remain excluded. No device effect is invoked.'],'timing':{'wall_seconds_total':time.perf_counter()-started},'annotation_sha256':hashlib.sha256(args.gt.read_bytes()).hexdigest(),'detector_file_sha256':hashlib.sha256(args.det.read_bytes()).hexdigest()}
 args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'alpha':args.alpha,'acceleration_threshold_px':args.acc_threshold,'association':payload['association'],'holdout':payload['holdout'],'contract':payload['contract']},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n'); print(json.dumps({'device':str(dev),'windows':windows,'association':payload['association'],'metrics':payload['metrics']}))
if __name__=='__main__': main()

