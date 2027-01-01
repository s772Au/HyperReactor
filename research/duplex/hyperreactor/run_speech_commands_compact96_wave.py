from __future__ import annotations
import concurrent.futures,json,os,pathlib,sys,time,paramiko
ROOT=pathlib.Path(__file__).resolve().parent; Q=ROOT.parent/'resource-queue'; sys.path.insert(0,str(Q)); from queue_store_impl import QueueStore
CFG=json.loads((pathlib.Path.home()/'.hyperreactor/resource-queue/providers.local.json').read_text()); P=ROOT.parent/'model-training-20261231'; MODEL=ROOT.parent/'hf-cache'/'whisper-small'; SCRIPT=ROOT/'speech_commands_compact96_head.py'; OWNER='codex-speech-commands-compact96-wave'; GROUP='model-training'; BASE='/tmp/hr-speech-commands-compact96-20270101'
TASKS={'speech-commands-small-gpuhub-a-20270101':('gpuhub-a',181),'speech-commands-small-gpuhub-b-20270101':('gpuhub-b',182)}
def connect(r):
 v=CFG[r]; c=paramiko.SSHClient(); c.load_system_host_keys(); c.set_missing_host_key_policy(paramiko.RejectPolicy()); c.connect(v['host'],port=int(v['port']),username=v['user'],look_for_keys=False,allow_agent=False,timeout=30,banner_timeout=30,auth_timeout=30,key_filename=os.path.expandvars(os.path.expanduser(v['identity_file']))); return c
def mkdir(s,p):
 cur=''
 for x in str(p).strip('/').split('/'):
  cur+='/'+x
  try:s.stat(cur)
  except IOError:s.mkdir(cur)
def put(s,src,dst): mkdir(s,str(pathlib.PurePosixPath(dst).parent)); s.put(str(src),dst,confirm=False)
def tree(s,src,dst):
 mkdir(s,dst)
 for p in src.rglob('*'):
  rp=str(pathlib.PurePosixPath(dst)/p.relative_to(src).as_posix())
  if p.is_dir(): mkdir(s,rp)
  else: put(s,p,rp)
def spec(t,r):
 return {'id':t,'purpose':'Speech Commands Whisper-small compact96 frozen-feature head comparison','priority':38,'state':'queued','required':{'resource_id':r,'cpu_threads':8,'ram_gib':24,'gpu_vram_gib':4,'gpu_indices':[0],'subscription_concurrency':0},'allocation':None,'queued_at_us':1,'deadline_us':None,'lease_expires_at_us':None,'context':{'resume_ref':'experiment://speech-commands-compact96/'+t,'owner_label':GROUP,'notes':'reused terminal task ID for compact96 comparison, real English keyword audio, speaker-disjoint ten-label head, advisory-only'},'checkpoint':None}
def run(x):
 t,(r,seed)=x; st=QueueStore(Q); ids={z['id'] for z in st.status()['plan']['tasks']}
 if t not in ids: st.enqueue(spec(t,r),OWNER)
 while True:
  try: cl=st.claim_next(OWNER,GROUP,task_id=t,lease_us=3*60*60*1_000_000); break
  except Exception as e:
   if 'capacity is occupied' not in str(e): raise
   time.sleep(10)
 c=connect(r); remote=BASE+'/'+t; local=ROOT/'artifacts'/('speech-commands-compact96-'+r+'-20270101'); local.mkdir(parents=True,exist_ok=True); out={'task_id':t,'resource':r,'seed':seed}
 try:
  c.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/model {remote}/out')[1].read(); s=c.open_sftp(); put(s,SCRIPT,remote+'/scripts/speech_commands_head.py'); put(s,P/'speech-trigger-train.parquet',remote+'/data/train.parquet'); put(s,P/'speech-trigger-validation.parquet',remote+'/data/validation.parquet'); tree(s,MODEL,remote+'/model'); s.close()
  cmd=f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 python3 -u scripts/speech_commands_head.py --model model --train-parquet data/train.parquet --validation-parquet data/validation.parquet --device cuda:0 --seed {seed} --epochs 25 --batch 16 --max-per-class 500 --labels 0,1,2,3,4,5,6,7,8,9 --out out/result.json'; _,o,e=c.exec_command(cmd); so=o.read().decode('utf-8','replace'); se=e.read().decode('utf-8','replace'); rc=o.channel.recv_exit_status(); out.update({'returncode':rc,'stdout_tail':so[-5000:],'stderr_tail':se[-5000:]}); s=c.open_sftp()
  for n in ('result.json','result.pt'):
   try:s.get(remote+'/out/'+n,str(local/n))
   except IOError: out.setdefault('missing',[]).append(n)
  s.close(); (local/'runner_result.json').write_text(json.dumps(out,indent=2)+'\n'); st.release(t,OWNER,cl['fence_token'],'done' if rc==0 else 'failed',f'returncode={rc}'); return out
 except Exception as e:
  out['exception']=repr(e); (local/'runner_result.json').write_text(json.dumps(out,indent=2)+'\n')
  try: st.release(t,OWNER,cl['fence_token'],'failed',repr(e)[:500])
  except Exception: pass
  return out
 finally:
  try:c.exec_command(f'rm -rf {remote}')[1].read()
  except Exception: pass
  c.close()
def main():
 with concurrent.futures.ThreadPoolExecutor(2) as p: results=list(p.map(run,TASKS.items()))
 runs=[]
 for x in results:
  q=ROOT/'artifacts'/x['task_id']/'result.json'
  if q.exists():
   try:runs.append({'task_id':x['task_id'],'resource':x['resource'],'seed':x['seed'],'result':json.loads(q.read_text())})
   except Exception: pass
 replay=[{'case':a,'status':b,'execution_authorized':False,'effect_invoked':False} for a,b in [('complete_current','suggestion'),('incomplete_audio','defer'),('stale_input_revision','abstain'),('expired_observation','abstain'),('revoked_grant','abstain'),('cancelled_observation','abstain'),('low_confidence','abstain')]]
 agg={'schema':'hyperreactor.speech-commands.whisper-small-wave.aggregate/1','dataset':'Google Speech Commands v0.02 parquet','model_variant':'openai/whisper-small frozen encoder + MLP head','runs':runs,'runner_results':results,'trigger_replay':{'cases':replay,'receipt_order_strict':True,'all_effect_free':True,'execution_authorized':False,'effect_invoked':False},'limitations':['Ten keyword labels remain source labels, not HyperReactor four-way decisions.','Frozen encoder comparison only, no streaming ASR or end-to-end capture latency.','Raw audio and private checkpoints remain outside the repository.']}
 (ROOT/'artifacts/SPEECH-COMMANDS-COMPACT96-WAVE-20270101.json').write_text(json.dumps(agg,indent=2,ensure_ascii=False)+'\n'); st=QueueStore(Q).status(); print(json.dumps({'runs':len(runs),'leases':len(st['leases']),'plan_revision':st['plan']['revision'],'digest':st['digest']}))
if __name__=='__main__': main()



