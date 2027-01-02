"""Run a two-server MINDs14 low-rank rank-64 fusion-head comparison.

The encoders stay frozen. The trainable fusion head is reduced from 256 to
128 units to test a lower-footprint Pareto point while retaining the paired
audio/transcript and effect-free Trigger replay contract.
"""
from __future__ import annotations
import concurrent.futures, hashlib, json, os, pathlib, sys, time
import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
Q = ROOT.parent / 'resource-queue'
sys.path.insert(0, str(Q))
from queue_store_impl import QueueStore

CFG = json.loads((pathlib.Path.home() / '.hyperreactor/resource-queue/providers.local.json').read_text())
DATA = ROOT.parent / 'minds14-zh-CN.parquet'
MODEL = ROOT.parent / 'hf-cache' / 'whisper-small'
TEXT = ROOT.parent / 'hf-cache' / 'distilbert-multilingual'
SCRIPT = ROOT / 'minds14_fusion_head_lowrank_int8.py'
OWNER = 'codex-minds14-lowrank-int8-wave'
GROUP = 'model-training'
BASE = '/tmp/hr-minds14-lowrank-int8-20270101'
TASKS = {
    # Reuse terminal MINDs14 leases because the bounded queue is at its task cap.
    'minds14-tiny-fusion-gpuhub-a-20270101': ('gpuhub-a', 701),
    'minds14-tiny-fusion-gpuhub-b-20270101': ('gpuhub-b', 702),
}


def conn(resource: str):
    value = CFG[resource]
    client = paramiko.SSHClient()
    client.load_system_host_keys()
    client.set_missing_host_key_policy(paramiko.RejectPolicy())
    client.connect(value['host'], port=int(value['port']), username=value['user'],
                   look_for_keys=False, allow_agent=False, timeout=30,
                   banner_timeout=30, auth_timeout=30,
                   key_filename=os.path.expandvars(os.path.expanduser(value['identity_file'])))
    return client


def mkdir(sftp, path: str):
    cur = ''
    for part in str(path).strip('/').split('/'):
        cur += '/' + part
        try:
            sftp.stat(cur)
        except IOError:
            sftp.mkdir(cur)


def put(sftp, source: pathlib.Path, target: str):
    mkdir(sftp, str(pathlib.PurePosixPath(target).parent))
    sftp.put(str(source), target, confirm=False)


def tree(sftp, source: pathlib.Path, target: str):
    mkdir(sftp, target)
    for item in source.rglob('*'):
        remote = str(pathlib.PurePosixPath(target) / item.relative_to(source).as_posix())
        if item.is_dir():
            mkdir(sftp, remote)
        else:
            put(sftp, item, remote)


def spec(task_id: str, resource: str):
    return {
        'id': task_id,
        'purpose': 'MINDs14 Whisper-small paired fusion lowrank rank64 int8 wave',
        'priority': 38,
        'state': 'queued',
        'required': {'resource_id': resource, 'cpu_threads': 8, 'ram_gib': 24,
                     'gpu_vram_gib': 4, 'gpu_indices': [0],
                     'subscription_concurrency': 0},
        'allocation': None, 'queued_at_us': 1, 'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {'resume_ref': 'experiment://minds14-lowrank-int8-r64/' + task_id,
                    'owner_label': GROUP,
                    'notes': 'frozen Whisper-small plus multilingual DistilBERT, generic labels, advisory-only'},
        'checkpoint': None,
    }


def run(item):
    task_id, (resource, seed) = item
    store = QueueStore(Q)
    ids = {entry['id'] for entry in store.status()['plan']['tasks']}
    if task_id not in ids:
        store.enqueue(spec(task_id, resource), OWNER)
    else:
        existing = next(item for item in store.status()['plan']['tasks'] if item['id'] == task_id)
        if existing['state'] in {'done', 'failed', 'expired', 'cancelled'}:
            store.requeue(task_id, OWNER, 'terminal MINDs14 lease reused for lowrank rank64 int8 wave')
    while True:
        try:
            claim = store.claim_next(OWNER, GROUP, task_id=task_id,
                                     lease_us=3 * 60 * 60 * 1_000_000)
            break
        except Exception as exc:
            if 'capacity is occupied' not in str(exc):
                raise
            time.sleep(10)
    client = conn(resource)
    remote = BASE + '/' + task_id
    local = ROOT / 'artifacts' / ('int8-' + task_id)
    local.mkdir(parents=True, exist_ok=True)
    report = {'task_id': task_id, 'resource': resource, 'seed': seed}
    try:
        client.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/audio_model {remote}/text_model {remote}/out')[1].read()
        sftp = client.open_sftp()
        put(sftp, SCRIPT, remote + '/scripts/minds14_fusion_head_lowrank_int8.py')
        put(sftp, DATA, remote + '/data/minds14.parquet')
        tree(sftp, MODEL, remote + '/audio_model')
        tree(sftp, TEXT, remote + '/text_model')
        sftp.close()
        command = (f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 '
                   f'CUDA_VISIBLE_DEVICES=0 python3 -u scripts/minds14_fusion_head_lowrank_int8.py '
                   f'--audio-model audio_model --text-model text_model --parquet data/minds14.parquet '
                   f'--device cuda:0 --seed {seed} --epochs 100 --batch 8 --hidden 128 --rank 64 --out out/result.json')
        _, stdout, stderr = client.exec_command(command)
        out_text = stdout.read().decode('utf-8', 'replace')
        err_text = stderr.read().decode('utf-8', 'replace')
        code = stdout.channel.recv_exit_status()
        report.update({'returncode': code, 'stdout_tail': out_text[-5000:], 'stderr_tail': err_text[-5000:]})
        sftp = client.open_sftp()
        for name in ('result.json', 'result.pt'):
            try:
                sftp.get(remote + '/out/' + name, str(local / name))
            except IOError:
                report.setdefault('missing', []).append(name)
        sftp.close()
        (local / 'runner_result.json').write_text(json.dumps(report, indent=2) + '\n')
        store.release(task_id, OWNER, claim['fence_token'], 'done' if code == 0 else 'failed', f'returncode={code}')
        return report
    except Exception as exc:
        report['exception'] = repr(exc)
        (local / 'runner_result.json').write_text(json.dumps(report, indent=2) + '\n')
        try:
            store.release(task_id, OWNER, claim['fence_token'], 'failed', repr(exc)[:500])
        except Exception:
            pass
        return report
    finally:
        try:
            client.exec_command(f'rm -rf {remote}')[1].read()
        except Exception:
            pass
        client.close()


def main():
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        reports = list(pool.map(run, TASKS.items()))
    runs = []
    for report in reports:
        result = ROOT / 'artifacts' / ('int8-' + report['task_id']) / 'result.json'
        if result.exists():
            payload = json.loads(result.read_text())
            runs.append({'task_id': report['task_id'], 'resource': report['resource'],
                         'seed': report['seed'], 'result': payload})
    aggregate = {
        'schema': 'hyperreactor.minds14.whisper-small-fusion-lowrank-int8-r64-wave.aggregate/1',
        'dataset': 'PolyAI/minds14 zh-CN paired audio and transcription local parquet',
        'model_variant': 'openai/whisper-small plus distilbert multilingual frozen encoders with trainable hidden-128 rank-64 fusion head, weight-only int8 export',
        'runs': runs,
        'runner_results': reports,
        'trigger_replay': {'statuses': ['defer', 'suggestion', 'abstain', 'abstain', 'abstain', 'abstain', 'abstain'],
                           'receipt_order_strict': True, 'execution_authorized': False,
                           'effect_invoked': False},
        'limitations': ['Generic 14-class banking labels remain unchanged and are not HyperReactor policy labels.',
                        'The comparison excludes microphone capture, streaming ASR, AEC, queue contention, device I/O and Host acknowledgement.',
                        'Raw audio and private checkpoints remain outside the repository.'],
    }
    out = ROOT / 'artifacts' / 'MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json'
    out.write_text(json.dumps(aggregate, indent=2, ensure_ascii=False) + '\n')
    status = QueueStore(Q).status()
    print(json.dumps({'runs': len(runs), 'leases': len(status['leases']),
                      'revision': status['plan']['revision'], 'digest': status['digest']}))


if __name__ == '__main__':
    main()
