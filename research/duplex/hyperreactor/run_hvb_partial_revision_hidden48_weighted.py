from __future__ import annotations
import concurrent.futures,json,os,pathlib,paramiko,sys,time
ROOT=pathlib.Path(__file__).resolve().parent; QUEUE=ROOT.parent/'resource-queue'; sys.path.insert(0,str(QUEUE)); from queue_store_impl import QueueStore
CFG=json.loads((pathlib.Path.home()/'.hyperreactor/resource-queue/providers.local.json').read_text()); OWNER='codex-hvb-partial-revision-hidden48-weighted'; GROUP='model-training'; BASE='/tmp/hr-hvb-partial-revision-hidden48-weighted-20270101'; LOCAL_AUDIO=pathlib.Path(os.environ.get('SLUE_HVB_AUDIO_ROOT',str(pathlib.Path.home()/'.codex/hvb-private-20270101'))); LOCAL_JSON=ROOT/'hvb_dialogue_samples.jsonl'; LOCAL_SCRIPT=ROOT/'hvb_partial_revision_hidden48_weighted.py'; LOCAL_W=ROOT.parent/'hf-cache'/'whisper-small'; LOCAL_T=ROOT.parent/'hf-cache'/'distilbert-multilingual'
TASKS={'hvb-partial-revision-small-compact-gpuhub-a-20270101':{'resource':'gpuhub-a','seed':201},'hvb-partial-revision-small-compact-gpuhub-b-20270101':{'resource':'gpuhub-b','seed':202}}
def obj(tid,m): return {'id':tid,'purpose':'SLUE-HVB Whisper-small compact partial-revision head training','priority':36,'state':'queued','required':{'resource_id':m['resource'],'cpu_threads':8,'ram_gib':24,'gpu_vram_gib':8,'gpu_indices':[0],'subscription_concurrency':0},'allocation':None,'queued_at_us':1,'deadline_us':None,'lease_expires_at_us':None,'context':{'resume_ref':f'experiment://slue-hvb-partial-revision-hidden48-weighted/{tid}','owner_label':GROUP,'notes':'CC-BY-4.0 SLUE-HVB; frozen Whisper-small/DistilBERT; compact 48-unit head; query/none; effect-free'},'checkpoint':None}
def mkdir(sftp,path):
 cur=''
 for x in str(path).strip('/').split('/'):
  cur+='/'+x
  try:sftp.stat(cur)
  except IOError:sftp.mkdir(cur)
def put(sftp,src,dst): mkdir(sftp,pathlib.PurePosixPath(dst).parent); sftp.put(str(src),dst,confirm=False)
def conn(m):
 v=CFG[m['resource']]; c=paramiko.SSHClient(); c.load_system_host_keys(); c.set_missing_host_key_policy(paramiko.RejectPolicy()); c.connect(v['host'],port=int(v['port']),username=v['user'],look_for_keys=False,allow_agent=False,timeout=30,banner_timeout=30,auth_timeout=30,key_filename=os.path.expandvars(os.path.expanduser(v['identity_file']))); return c
def run(tid,m):
 remote=BASE+'/'+tid; c=conn(m)
 try:
  c.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data/hvb_samples {remote}/models/whisper-small {remote}/models/distilbert-multilingual {remote}/out')[1].read(); s=c.open_sftp(); put(s,LOCAL_SCRIPT,remote+'/scripts/hvb_partial_revision_head.py'); put(s,LOCAL_JSON,remote+'/data/hvb_dialogue_samples.jsonl'); rows=[json.loads(x) for x in LOCAL_JSON.read_text().splitlines() if x.strip()]
  for r in rows:
   rel=pathlib.PurePosixPath(r['audio_path']).relative_to('hvb_samples'); put(s,LOCAL_AUDIO.joinpath(*rel.parts),remote+'/data/hvb_samples/'+rel.as_posix())
  for src,tgt in ((LOCAL_W,remote+'/models/whisper-small'),(LOCAL_T,remote+'/models/distilbert-multilingual')):
   for p in src.rglob('*'):
    if p.is_file(): put(s,p,tgt+'/'+p.relative_to(src).as_posix())
  s.close(); cmd=f'cd {remote} && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/hvb_partial_revision_head.py --audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --device cuda:0 --seed {m["seed"]} --epochs 30 --decode-batch 4 --max-train 500 --max-dev 240 --out out/result.json'; _,o,e=c.exec_command(cmd); stdout=o.read().decode('utf-8','replace'); stderr=e.read().decode('utf-8','replace'); code=o.channel.recv_exit_status(); local=ROOT/'artifacts'/tid; local.mkdir(parents=True,exist_ok=True); s=c.open_sftp(); missing=False
  try:s.get(remote+'/out/result.json',str(local/'result.json')); s.get(remote+'/out/result.pt',str(local/'result.pt'))
  except IOError: missing=True
  s.close(); return {'task_id':tid,'resource':m['resource'],'returncode':code,'stdout_tail':stdout[-4000:],'stderr_tail':stderr[-2500:],'missing_result':missing}
 finally:
  try:c.exec_command(f'rm -rf {remote}')[1].read()
  except Exception:pass
  c.close()
store=QueueStore(QUEUE); existing={t['id'] for t in store.status()['plan']['tasks']}
for tid,m in TASKS.items():
 if tid not in existing: store.enqueue(obj(tid,m),OWNER)
 else:
  current=next(t for t in store.status()['plan']['tasks'] if t['id']==tid)
  if current['state'] in {'done','failed','expired','cancelled'}:
   store.requeue(tid,OWNER,detail='terminal task requeued for hidden48 weighted pareto wave')
def claim(tid,m):
 while True:
  try: tok=store.claim_next(OWNER,GROUP,task_id=tid,lease_us=8*60*60*1_000_000)['fence_token']; break
  except Exception as e:
   if 'capacity is occupied' not in str(e): raise
   time.sleep(20)
 try:
  r=run(tid,m); store.release(tid,OWNER,tok,outcome='done' if r['returncode']==0 else 'failed',detail=f"returncode={r['returncode']}"); return r
 except Exception as e:
  store.release(tid,OWNER,tok,outcome='failed',detail=repr(e)[:400]); raise
results=[]
with concurrent.futures.ThreadPoolExecutor(2) as ex:
 fs={ex.submit(claim,tid,m):(tid,m) for tid,m in TASKS.items()}
 for f,item in fs.items():
  try: results.append(f.result())
  except Exception as e: results.append({'task_id':item[0],'resource':item[1]['resource'],'returncode':-1,'error':repr(e)})
st=store.status(); payload={'schema':'hyperreactor.slue-hvb.partial-revision-hidden48-weighted-wave/1','results':results,'queue':{'audit':st['audit'],'revision':st['plan']['revision'],'leases':len(st['leases']),'digest':st['digest']}}; (ROOT/'artifacts/SLUE-HVB-PARTIAL-REVISION-hidden48-weighted-WAVE-20270101.json').write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n'); print(json.dumps(payload,ensure_ascii=False,indent=2))




