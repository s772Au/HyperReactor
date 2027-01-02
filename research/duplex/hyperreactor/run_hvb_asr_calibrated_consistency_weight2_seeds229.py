from __future__ import annotations
import concurrent.futures, json, os, pathlib, paramiko, sys, time
ROOT = pathlib.Path(__file__).resolve().parent; QUEUE = ROOT.parent / 'resource-queue'; sys.path.insert(0, str(QUEUE)); from queue_store_impl import QueueStore
CFG = json.loads((pathlib.Path.home() / '.hyperreactor/resource-queue/providers.local.json').read_text())
OWNER='codex-hvb-asr-calibrated-consistency-weight2-seeds229-20270102'; GROUP='model-training'; BASE='/tmp/hr-hvb-asr-calibrated-consistency-weight2-seeds229-20270102'
LOCAL_AUDIO=pathlib.Path(os.environ.get('SLUE_HVB_AUDIO_ROOT', str(pathlib.Path.home()/'.codex/hvb-private-20270101'))); LOCAL_JSON=ROOT/'hvb_dialogue_samples.jsonl'; LOCAL_SCRIPT=ROOT/'hvb_asr_calibrated_consistency_weight2_head.py'; LOCAL_W=ROOT.parent/'hf-cache'/'whisper-small'; LOCAL_T=ROOT.parent/'hf-cache'/'distilbert-multilingual'
TASKS={'hvb-asr-calibrated-small-gpuhub-a-20270101':{'resource':'gpuhub-a','seed':229},'hvb-asr-calibrated-small-gpuhub-b-20270101':{'resource':'gpuhub-b','seed':230}}
def task_obj(tid,m): return {'id':tid,'purpose':'SLUE-HVB Whisper-small calibrated query-weighted fusion-head training','priority':38,'state':'queued','required':{'resource_id':m['resource'],'cpu_threads':8,'ram_gib':24,'gpu_vram_gib':8,'gpu_indices':[0],'subscription_concurrency':0},'allocation':None,'queued_at_us':1,'deadline_us':None,'lease_expires_at_us':None,'context':{'resume_ref':f'experiment://slue-hvb-asr-robust-small/{tid}','owner_label':GROUP,'notes':'CC-BY-4.0 SLUE-HVB; frozen Whisper/DistilBERT; decoder transcript training; query/none; overlap abstain; effect-free'},'checkpoint':None}
def mkdir_p(sftp,path):
 parts=path.strip('/').split('/'); cur=''
 for part in parts:
  cur += '/'+part
  try: sftp.stat(cur)
  except IOError: sftp.mkdir(cur)
def put_file(sftp,src,dst): mkdir_p(sftp,str(pathlib.PurePosixPath(dst).parent)); sftp.put(str(src),dst,confirm=True)
def connect(v):
 c=paramiko.SSHClient(); c.load_system_host_keys(); c.set_missing_host_key_policy(paramiko.RejectPolicy()); c.connect(v['host'],port=int(v['port']),username=v['user'],look_for_keys=False,allow_agent=False,timeout=30,banner_timeout=30,auth_timeout=30,key_filename=os.path.expandvars(os.path.expanduser(v['identity_file']))); return c
def run(item):
 tid,m,token=item; v=CFG[m['resource']]; remote=BASE+'/'+tid; c=connect(v)
 try:
  c.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data/hvb_samples/train {remote}/data/hvb_samples/validation {remote}/models/whisper-small {remote}/models/distilbert-multilingual {remote}/out')[1].read(); s=c.open_sftp(); put_file(s,LOCAL_SCRIPT,remote+'/scripts/hvb_asr_calibrated_consistency_weight2_head.py'); put_file(s,LOCAL_JSON,remote+'/data/hvb_dialogue_samples.jsonl')
  rows=[json.loads(x) for x in LOCAL_JSON.read_text().splitlines() if x.strip()]
  for r in rows:
   rel=pathlib.PurePosixPath(r['audio_path']).relative_to('hvb_samples'); put_file(s,LOCAL_AUDIO/pathlib.Path(*rel.parts),remote+'/data/hvb_samples/'+rel.as_posix())
  for p in LOCAL_W.rglob('*'):
   if p.is_file(): put_file(s,p,remote+'/models/whisper-small/'+p.relative_to(LOCAL_W).as_posix())
  for p in LOCAL_T.rglob('*'):
   if p.is_file(): put_file(s,p,remote+'/models/distilbert-multilingual/'+p.relative_to(LOCAL_T).as_posix())
  required=['models/whisper-small/preprocessor_config.json','models/whisper-small/config.json','models/whisper-small/model.safetensors','models/whisper-small/tokenizer.json','models/whisper-small/vocab.json','models/whisper-small/merges.txt','models/whisper-small/generation_config.json','models/whisper-small/tokenizer_config.json','models/whisper-small/special_tokens_map.json','models/whisper-small/normalizer.json','models/whisper-small/added_tokens.json','models/distilbert-multilingual/config.json','models/distilbert-multilingual/model.safetensors']
  missing_remote=[]
  for rel in required:
   try: s.stat(remote+'/'+rel)
   except IOError: missing_remote.append(rel)
  if missing_remote: raise RuntimeError('preflight missing remote files: '+','.join(missing_remote))
  s.close(); cmd=f'cd {remote} && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/hvb_asr_calibrated_consistency_weight2_head.py --audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --device cuda:0 --seed {m["seed"]} --variants 3 --query-weight 1.25 --corrupt-loss-weight 2.0 --out out/result.json'; _,o,e=c.exec_command(cmd); stdout=o.read().decode('utf-8','replace'); stderr=e.read().decode('utf-8','replace'); code=o.channel.recv_exit_status(); local=ROOT/'artifacts/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-WAVE-20270102'/tid; local.mkdir(parents=True,exist_ok=True); s=c.open_sftp(); missing=False
  try: s.get(remote+'/out/result.json',str(local/'result.json')); s.get(remote+'/out/result.pt',str(local/'result.pt'))
  except IOError: missing=True
  s.close(); diag=c.exec_command(f'find {remote}/out -maxdepth 1 -type f -ls 2>/dev/null; ls -la {remote}/out 2>/dev/null')[1].read().decode('utf-8','replace'); return {'task_id':tid,'resource':m['resource'],'returncode':code,'stdout_tail':stdout[-5000:],'stderr_tail':stderr[-3000:],'remote_diag':diag,'missing_result':missing,'artifact':str(local/'result.json')}
 finally:
  try: c.exec_command(f'rm -rf {remote}')[1].read()
  except Exception: pass
  c.close()
store=QueueStore(QUEUE); existing={t['id']:t for t in store.status()['plan']['tasks']}
for tid,m in TASKS.items():
 if tid not in existing: store.enqueue(task_obj(tid,m),OWNER)
 elif existing[tid]['state'] in {'done','failed','expired','cancelled'}: store.requeue(tid,OWNER,detail='reused terminal calibrated-small slot for consistency loss-weight2 seeds229/230')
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
st=store.status(); summary={'schema':'hyperreactor.slue-hvb.asr-calibrated-consistency-weight2-wave/1','results':results,'queue':{'audit':st['audit'],'revision':st['plan']['revision'],'leases':len(st['leases']),'digest':st['digest']}}; (ROOT/'artifacts/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-WAVE-20270102/aggregate.json').write_text(json.dumps(summary,ensure_ascii=False,indent=2)+'\n'); print(json.dumps(summary,ensure_ascii=False,indent=2))





