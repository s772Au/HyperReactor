from __future__ import annotations
import concurrent.futures, json, os, pathlib, paramiko, sys, time
ROOT = pathlib.Path(__file__).resolve().parent; QUEUE = ROOT.parent / 'resource-queue'; sys.path.insert(0, str(QUEUE)); from queue_store_impl import QueueStore
CFG = json.loads((pathlib.Path.home() / '.hyperreactor/resource-queue/providers.local.json').read_text())
OWNER='codex-hvb-robust-small-hidden128-tempcal-retry2-20270102'; GROUP='model-training'; BASE='/tmp/hr-hvb-robust-small-hidden128-tempcal-retry2-20270102'
_audio_root=pathlib.Path(os.environ.get('SLUE_HVB_AUDIO_ROOT', str(pathlib.Path.home()/'.codex/hvb-private-20270101')))
if (_audio_root/'hvb_samples').is_dir(): _audio_root = _audio_root/'hvb_samples'
LOCAL_AUDIO=_audio_root; LOCAL_JSON=ROOT/'hvb_dialogue_samples.jsonl'; LOCAL_SCRIPT=ROOT/'hvb_asr_robust_head_hidden128_tempcal.py'; LOCAL_W=ROOT.parent/'hf-cache'/'whisper-small'; LOCAL_T=ROOT.parent/'hf-cache'/'distilbert-multilingual'
TASKS={'hvb-asr-robust-small-v2-gpuhub-a-20270101':{'resource':'gpuhub-a','seed':601},'hvb-asr-robust-small-v2-gpuhub-b-20270101':{'resource':'gpuhub-b','seed':602}}
def task_obj(tid,m): return {'id':tid,'purpose':'SLUE-HVB Whisper-small decoder-transcript robust fusion-head training','priority':38,'state':'queued','required':{'resource_id':m['resource'],'cpu_threads':8,'ram_gib':24,'gpu_vram_gib':8,'gpu_indices':[0],'subscription_concurrency':0},'allocation':None,'queued_at_us':1,'deadline_us':None,'lease_expires_at_us':None,'context':{'resume_ref':f'experiment://slue-hvb-asr-robust-small/{tid}','owner_label':GROUP,'notes':'CC-BY-4.0 SLUE-HVB; frozen Whisper/DistilBERT; decoder transcript training; query/none; overlap abstain; effect-free'},'checkpoint':None}
def mkdir_p(sftp,path):
 parts=path.strip('/').split('/'); cur=''
 for part in parts:
  cur += '/'+part
  try: sftp.stat(cur)
  except IOError: sftp.mkdir(cur)
def put_file(sftp,src,dst): mkdir_p(sftp,str(pathlib.PurePosixPath(dst).parent)); sftp.put(str(src),dst,confirm=False)
def connect(v):
 c=paramiko.SSHClient(); c.load_system_host_keys(); c.set_missing_host_key_policy(paramiko.RejectPolicy()); c.connect(v['host'],port=int(v['port']),username=v['user'],look_for_keys=False,allow_agent=False,timeout=30,banner_timeout=30,auth_timeout=30,key_filename=os.path.expandvars(os.path.expanduser(v['identity_file']))); return c
def run(item):
 tid,m,token=item; v=CFG[m['resource']]; remote=BASE+'/'+tid; c=connect(v)
 try:
  c.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data/hvb_samples/train {remote}/data/hvb_samples/validation {remote}/models/whisper-small {remote}/models/distilbert-multilingual {remote}/out')[1].read(); s=c.open_sftp(); put_file(s,LOCAL_SCRIPT,remote+'/scripts/hvb_asr_robust_head_hidden128_tempcal.py'); put_file(s,LOCAL_JSON,remote+'/data/hvb_dialogue_samples.jsonl')
  rows=[json.loads(x) for x in LOCAL_JSON.read_text().splitlines() if x.strip()]
  for r in rows:
   rel=pathlib.PurePosixPath(r['audio_path']).relative_to('hvb_samples'); put_file(s,LOCAL_AUDIO/pathlib.Path(*rel.parts),remote+'/data/hvb_samples/'+rel.as_posix())
  for p in LOCAL_W.rglob('*'):
   if p.is_file(): put_file(s,p,remote+'/models/whisper-small/'+p.relative_to(LOCAL_W).as_posix())
  for p in LOCAL_T.rglob('*'):
   if p.is_file(): put_file(s,p,remote+'/models/distilbert-multilingual/'+p.relative_to(LOCAL_T).as_posix())
  s.close(); cmd=f'cd {remote} && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/hvb_asr_robust_head_hidden128_tempcal.py --audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --device cuda:0 --seed {m["seed"]} --calibrate --out out/result.json'; _,o,e=c.exec_command(cmd); stdout=o.read().decode('utf-8','replace'); stderr=e.read().decode('utf-8','replace'); code=o.channel.recv_exit_status(); local=ROOT/'artifacts'/'SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-WAVE-20270102'/tid; local.mkdir(parents=True,exist_ok=True); s=c.open_sftp(); missing=False
  try: s.get(remote+'/out/result.json',str(local/'result.json')); s.get(remote+'/out/result.pt',str(local/'result.pt'))
  except IOError: missing=True
  s.close(); diag=c.exec_command(f'find {remote}/out -maxdepth 1 -type f -ls 2>/dev/null; ls -la {remote}/out 2>/dev/null')[1].read().decode('utf-8','replace'); return {'task_id':tid,'resource':m['resource'],'returncode':code,'stdout_tail':stdout[-5000:],'stderr_tail':stderr[-3000:],'remote_diag':diag,'missing_result':missing,'artifact':str(local/'result.json')}
 finally:
  try: c.exec_command(f'rm -rf {remote}')[1].read()
  except Exception: pass
  c.close()
store=QueueStore(QUEUE); plan_tasks=store.status()['plan']['tasks']; existing={t['id'] for t in plan_tasks}
for tid,m in TASKS.items():
 if tid not in existing: store.enqueue(task_obj(tid,m),OWNER)
 else:
  current=next(t for t in plan_tasks if t['id']==tid)
  if current['state'] in {'done','failed','expired','cancelled'}:
   store.requeue(tid,OWNER,'terminal robust-small task reused for hidden128 tempcal retry2 seeds601/602')
def claim_run(tid,m):
 while True:
  try: token=store.claim_next(OWNER,GROUP,task_id=tid,lease_us=8*60*60*1_000_000)['fence_token']; break
  except Exception as exc:
   if 'capacity is occupied' not in str(exc): raise
   time.sleep(20)
 try:
  result=run((tid,m,token)); store.release(tid,OWNER,token,outcome='done' if result['returncode']==0 else 'failed',detail=f"returncode={result['returncode']}"); return result
 except Exception as exc:
  store.release(tid,OWNER,token,outcome='failed',detail=repr(exc)[:400]); raise
results=[]
with concurrent.futures.ThreadPoolExecutor(2) as ex:
 futs={ex.submit(claim_run,tid,m):(tid,m) for tid,m in TASKS.items()}
 for fut,item in futs.items():
  try: results.append(fut.result())
  except Exception as exc: results.append({'task_id':item[0],'resource':item[1]['resource'],'returncode':-1,'error':repr(exc)})
st=store.status(); summary={'schema':'hyperreactor.slue-hvb.asr-robust-small-hidden128-tempcal-retry2-wave/1','results':results,'queue':{'audit':st['audit'],'revision':st['plan']['revision'],'leases':len(st['leases']) ,'digest':st['digest']}}; (ROOT/'artifacts/SLUE-HVB-ASR-ROBUST-SMALL-HIDDEN128-TEMPCAL-RETRY2-WAVE-20270102.json').write_text(json.dumps(summary,ensure_ascii=False,indent=2)+'\n'); print(json.dumps(summary,ensure_ascii=False,indent=2))




