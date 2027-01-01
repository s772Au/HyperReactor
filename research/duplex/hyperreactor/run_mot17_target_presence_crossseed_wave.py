from __future__ import annotations
import concurrent.futures,json,os,pathlib,paramiko,sys,time
ROOT=pathlib.Path(__file__).resolve().parent;QUEUE=ROOT.parent/'resource-queue';sys.path.insert(0,str(QUEUE));from queue_store_impl import QueueStore
PRIVATE=pathlib.Path.home()/'.codex/mot17-private-20270101/prepared';CFG=json.loads((pathlib.Path.home()/'.hyperreactor/resource-queue/providers.local.json').read_text());OWNER='codex-mot17-target-presence-crossseed-wave';GROUP='model-training';SCRIPT=ROOT/'mot17_target_presence_pareto_head.py';BASE='/tmp/hr-mot17-target-presence-crossseed-20270101';TASKS={'mot17-target-presence-crossseed-gpuhub-a-20270101':{'resource':'gpuhub-a','seed':341},'mot17-target-presence-crossseed-gpuhub-b-20270101':{'resource':'gpuhub-b','seed':342}}
def obj(t,m):return {'id':t,'purpose':'MOT17 real-frame target presence cross-seed confirmation','priority':36,'state':'queued','required':{'resource_id':m['resource'],'cpu_threads':8,'ram_gib':24,'gpu_vram_gib':4,'gpu_indices':[0],'subscription_concurrency':0},'allocation':None,'queued_at_us':1,'deadline_us':None,'lease_expires_at_us':None,'context':{'resume_ref':f'experiment://mot17-target-presence-crossseed/{t}','owner_label':GROUP,'notes':'cross-seed image crop target presence CNN, track-ID split, advisory-only'},'checkpoint':None}
def mkdir(sftp,p):
 cur=''
 for x in str(p).strip('/').split('/'):
  cur+='/'+x
  try:sftp.stat(cur)
  except IOError:sftp.mkdir(cur)
def put(sftp,src,dst):mkdir(sftp,str(pathlib.PurePosixPath(dst).parent));sftp.put(str(src),dst,confirm=False)
def conn(r):
 v=CFG[r];c=paramiko.SSHClient();c.load_system_host_keys();c.set_missing_host_key_policy(paramiko.RejectPolicy());c.connect(v['host'],port=int(v['port']),username=v['user'],look_for_keys=False,allow_agent=False,timeout=30,banner_timeout=30,auth_timeout=30,key_filename=os.path.expandvars(os.path.expanduser(v['identity_file'])));return c
def run(t,m):
 st=QueueStore(QUEUE);ids={x['id'] for x in st.status()['plan']['tasks']}
 if t not in ids:st.enqueue(obj(t,m),OWNER)
 while True:
  try:cl=st.claim_next(OWNER,GROUP,task_id=t,lease_us=3*60*60*1_000_000);break
  except Exception as e:
   if 'capacity is occupied' not in str(e):raise
   time.sleep(10)
 remote=BASE+'/'+t;c=conn(m['resource']);local=ROOT/'artifacts'/t;local.mkdir(parents=True,exist_ok=True);rr={'task_id':t,'resource':m['resource'],'seed':m['seed']}
 try:
  c.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/out')[1].read();s=c.open_sftp();put(s,SCRIPT,remote+'/scripts/mot17_target_presence_pareto_head.py');
  for n in ('mot17_02_frcnn_target_train.npz','mot17_02_frcnn_target_dev.npz','MOT17-02-FRCNN-TARGET-CROPS-MANIFEST.json'):put(s,PRIVATE/n,remote+'/data/'+n)
  s.close();_,o,e=c.exec_command(f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 python3 -u scripts/mot17_target_presence_pareto_head.py --train data/mot17_02_frcnn_target_train.npz --dev data/mot17_02_frcnn_target_dev.npz --manifest data/MOT17-02-FRCNN-TARGET-CROPS-MANIFEST.json --out out/result.json --device cuda:0 --seed {m["seed"]} --epochs 25');stdout=o.read().decode('utf-8','replace');stderr=e.read().decode('utf-8','replace');code=o.channel.recv_exit_status();s=c.open_sftp();
  for n in ('result.json','result.pt'):
   try:s.get(remote+'/out/'+n,str(local/n))
   except IOError:rr.setdefault('missing',[]).append(n)
  s.close();rr.update({'returncode':code,'stdout_tail':stdout[-3000:],'stderr_tail':stderr[-4000:]});(local/'runner_result.json').write_text(json.dumps(rr,indent=2)+'\n');st.release(t,OWNER,cl['fence_token'],'done' if code==0 else 'failed',f'returncode={code}');return rr
 except Exception as e:
  rr['exception']=repr(e);(local/'runner_result.json').write_text(json.dumps(rr,indent=2)+'\n');
  try:st.release(t,OWNER,cl['fence_token'],'failed',repr(e)[:500])
  except Exception:pass
  return rr
 finally:
  try:c.exec_command(f'rm -rf {remote}')[1].read()
  except Exception:pass
  c.close()
def main():
 with concurrent.futures.ThreadPoolExecutor(2) as p:res=list(p.map(lambda x:run(*x),TASKS.items()))
 runs=[]
 for x in res:
  p=ROOT/'artifacts'/x['task_id']/'result.json'
  if p.exists():
   try:runs.append({'task_id':x['task_id'],'resource':x['resource'],'seed':x['seed'],'result':json.loads(p.read_text())})
   except Exception:pass
 agg={'schema':'hyperreactor.mot17.target-presence-crossseed-wave.aggregate/1','sequence':'MOT17-02-FRCNN','oracle_box_condition':True,'runs':runs,'runner_results':res,'contract':{'execution_authorized':False,'effect_invoked':False,'receipt_order_strict':all(x['result']['contract']['receipt_order_strict'] for x in runs)},'limitations':['This is a crop-level target-presence head, not a full-frame detector or box regressor.','Track-ID split and ground-truth crops condition the positive examples, so detector proposal and association errors are not measured.','Raw frames and crops remain private. The head is advisory-only and invokes no device effect.']};out=ROOT/'artifacts/MOT17-TARGET-PRESENCE-CROSSSEED-WAVE-20270101.json';out.write_text(json.dumps(agg,indent=2)+'\n');st=QueueStore(QUEUE).status();print(json.dumps({'runs':len(runs),'leases':len(st['leases']),'plan_revision':st['plan']['revision'],'digest':st['digest']}))
if __name__=='__main__':main()


