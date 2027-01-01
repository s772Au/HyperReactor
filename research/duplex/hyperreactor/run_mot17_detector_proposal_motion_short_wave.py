from __future__ import annotations
import concurrent.futures,json,os,pathlib,sys,time,paramiko
ROOT=pathlib.Path(__file__).resolve().parent;QUEUE=ROOT.parent/'resource-queue';sys.path.insert(0,str(QUEUE));from queue_store_impl import QueueStore
CFG=json.loads((pathlib.Path.home()/'.hyperreactor/resource-queue/providers.local.json').read_text());OWNER='codex-mot17-detector-proposal-motion';GROUP='model-training';SCRIPT=ROOT/'mot17_detector_proposal_motion_validation.py';GT=pathlib.Path.home()/'.codex/mot17-private-20270101/train/MOT17-02-FRCNN/gt/gt.txt';DET=pathlib.Path.home()/'.codex/mot17-private-20270101/train/MOT17-02-FRCNN/det/det.txt';BASE='/tmp/hr-mot17-detector-proposal-motion-20270101'
TASKS={'mot17-detector-adapter-gpuhub-a-20270101':{'resource':'gpuhub-a','artifact_id':'mot17-detector-proposal-motion-short-gpuhub-a-20270101'},'mot17-detector-adapter-gpuhub-b-20270101':{'resource':'gpuhub-b','artifact_id':'mot17-detector-proposal-motion-short-gpuhub-b-20270101'}}
def mkdir(sftp,p):
 cur=''
 for x in str(p).strip('/').split('/'):
  cur+='/'+x
  try:sftp.stat(cur)
  except IOError:sftp.mkdir(cur)
def put(sftp,src,dst):mkdir(sftp,str(pathlib.PurePosixPath(dst).parent));sftp.put(str(src),dst,confirm=False)
def conn(resource):
 v=CFG[resource];c=paramiko.SSHClient();c.load_system_host_keys();c.set_missing_host_key_policy(paramiko.RejectPolicy());c.connect(v['host'],port=int(v['port']),username=v['user'],look_for_keys=False,allow_agent=False,timeout=30,banner_timeout=30,auth_timeout=30,key_filename=os.path.expandvars(os.path.expanduser(v['identity_file'])));return c
def task_obj(t,m):return {'id':t,'purpose':'MOT17 detector-proposal alpha95t6 motion validation','priority':34,'state':'queued','required':{'resource_id':m['resource'],'cpu_threads':8,'ram_gib':16,'gpu_vram_gib':4,'gpu_indices':[0],'subscription_concurrency':0},'allocation':None,'queued_at_us':1,'deadline_us':None,'lease_expires_at_us':None,'context':{'resume_ref':f'experiment://mot17-detector-proposal-motion/{t}','owner_label':GROUP,'notes':'detector proposal matched to GT at IoU 0.5; frame 401-600 holdout; advisory-only'},'checkpoint':None}
def run(t,m):
 remote=BASE+'/'+t;c=conn(m['resource']);local=ROOT/'artifacts'/m['artifact_id'];local.mkdir(parents=True,exist_ok=True)
 try:
  c.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/out')[1].read();s=c.open_sftp();put(s,SCRIPT,remote+'/scripts/mot17_detector_proposal_motion_validation.py');put(s,GT,remote+'/data/MOT17-02-FRCNN-gt.txt');put(s,DET,remote+'/data/det.txt');s.close();cmd=f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 python3 -u scripts/mot17_detector_proposal_motion_validation.py --gt data/MOT17-02-FRCNN-gt.txt --det data/det.txt --out out/result.json --device cuda:0 --alpha 0.95 --acc-threshold 6.0 --holdout-start 401 --holdout-end 600 --obs 4 --horizon 2';_,o,e=c.exec_command(cmd);stdout=o.read().decode('utf-8','replace');stderr=e.read().decode('utf-8','replace');code=o.channel.recv_exit_status();s=c.open_sftp();missing=[]
  for n in ('result.json','result.pt'):
   try:s.get(remote+'/out/'+n,str(local/n))
   except IOError:missing.append(n)
  s.close();return {'task_id':t,'artifact_id':m['artifact_id'],'resource':m['resource'],'returncode':code,'stdout_tail':stdout[-4000:],'stderr_tail':stderr[-2000:],'missing':missing}
 finally:
  try:c.exec_command(f'rm -rf {remote}')[1].read()
  except Exception:pass
  c.close()
def main():
 store=QueueStore(QUEUE);existing={x['id']:x for x in store.status()['plan']['tasks']}
 for t,m in TASKS.items():
  if t in existing:
   if existing[t]['state'] in {'done','failed','expired','cancelled'}:store.requeue(t,OWNER,detail='reuse terminal detector adapter slot for proposal motion validation')
  else:store.enqueue(task_obj(t,m),OWNER)
 def one(item):
  t,m=item
  while True:
   try:
    token=store.claim_next(OWNER,GROUP,task_id=t,lease_us=8*60*60*1_000_000)['fence_token'];break
   except Exception as e:
    if 'capacity is occupied' not in str(e): raise
    time.sleep(20)
  try:
   r=run(t,m);store.release(t,OWNER,token,'done' if r['returncode']==0 else 'failed',f'returncode={r["returncode"]}');return r
  except Exception as e:
   store.release(t,OWNER,token,'failed',repr(e)[:400]);raise
 with concurrent.futures.ThreadPoolExecutor(2) as ex:results=[f.result() for f in [ex.submit(one,x) for x in TASKS.items()]]
 st=store.status();payload={'schema':'hyperreactor.mot17.detector-proposal-motion-wave.aggregate/1','results':results,'queue':{'revision':st['plan']['revision'],'digest':st['digest'],'leases':len(st['leases'])}};(ROOT/'artifacts/MOT17-DETECTOR-PROPOSAL-MOTION-SHORT-WAVE-20270101.json').write_text(json.dumps(payload,indent=2)+'\n');print(json.dumps(payload,indent=2))
if __name__=='__main__':main()




