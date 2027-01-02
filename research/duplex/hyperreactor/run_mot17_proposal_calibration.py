from __future__ import annotations

import concurrent.futures
import hashlib
import json
import os
import pathlib
import random
import sys
import time

import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = (ROOT.parent / 'resource-queue').resolve()
if str(QUEUE) not in sys.path:
    sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore

PRIVATE = pathlib.Path.home() / '.codex/mot17-private-20270101'
GT_SRC = PRIVATE / 'train/MOT17-02-FRCNN/gt/gt.txt'
DET_SRC = PRIVATE / 'train/MOT17-02-FRCNN/det/det.txt'
CFG = json.loads((pathlib.Path.home() / '.hyperreactor/resource-queue/providers.local.json').read_text())
OWNER = 'codex-mot17-proposal-calibration-20270102'
GROUP = 'model-training'
SCRIPT = ROOT / 'mot17_proposal_calibration_head.py'
BASE = '/tmp/hr-mot17-proposal-calibration-20270102'
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'seed': 421},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'seed': 422},
}
ARTIFACT_ROOT = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-WAVE-20270102'
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
SPLIT_ARGS = ['--train-end', '300', '--calib-start', '301', '--calib-end', '400', '--holdout-start', '401', '--holdout-end', '600']
REQUIRED_TOP = ['schema', 'source', 'sequence', 'seed', 'splits', 'training', 'metrics', 'raw_detector_baseline', 'contract', 'limitations', 'provenance', 'timing', 'device', 'checkpoint_sha256']
REQUIRED_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'threshold', 'proposal_count', 'gt_count', 'frame_gt_recall', 'p50_ms_head_only', 'p95_ms_head_only', 'p99_ms_head_only']
REQUIRED_RAW = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'threshold', 'proposal_count', 'gt_count', 'frame_gt_recall']


def log(message):
    print(f'[{time.strftime("%Y-%m-%dT%H:%M:%S")}] {message}', flush=True)


def task_obj(tid, m):
    return {
        'id': tid,
        'purpose': 'MOT17 detector-proposal calibration head (train/calib/holdout frame split)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration/{tid}',
            'owner_label': GROUP,
            'notes': 'train 1-300/calib 301-400/holdout 401-600; raw detector confidence baseline; advisory-only, effect-free',
        },
        'checkpoint': None,
    }


def mkdir(sftp, path):
    cur = ''
    for part in str(path).strip('/').split('/'):
        cur += '/' + part
        try:
            sftp.stat(cur)
        except IOError:
            sftp.mkdir(cur)


def put(sftp, src, dst):
    mkdir(sftp, str(pathlib.PurePosixPath(dst).parent))
    sftp.put(str(src), dst, confirm=True)


def connect(resource):
    v = CFG[resource]
    c = paramiko.SSHClient()
    c.load_system_host_keys()
    c.set_missing_host_key_policy(paramiko.RejectPolicy())
    c.connect(
        v['host'], port=int(v['port']), username=v['user'],
        look_for_keys=False, allow_agent=False,
        timeout=30, banner_timeout=30, auth_timeout=30,
        key_filename=os.path.expandvars(os.path.expanduser(v['identity_file'])),
    )
    return c


def verify_local_result(local, seed):
    errors = []
    json_path = local / 'result.json'
    pt_path = local / 'result.pt'
    if not json_path.exists():
        errors.append('missing result.json')
    if not pt_path.exists():
        errors.append('missing result.pt')
    if errors:
        return {'ok': False, 'errors': errors}
    try:
        payload = json.loads(json_path.read_text(encoding='utf-8'))
    except Exception as exc:
        return {'ok': False, 'errors': [f'invalid result.json: {exc!r}']}
    sha_local = hashlib.sha256(pt_path.read_bytes()).hexdigest()
    sha_json = payload.get('checkpoint_sha256')
    sha_match = bool(sha_json) and sha_local == sha_json
    if not sha_match:
        errors.append(f'checkpoint sha256 mismatch: local={sha_local} json={sha_json}')
    missing_top = [k for k in REQUIRED_TOP if k not in payload]
    if missing_top:
        errors.append('missing top-level keys: ' + ','.join(missing_top))
    if payload.get('schema') != 'hyperreactor.mot17.proposal-calibration-head/1':
        errors.append(f"unexpected schema: {payload.get('schema')!r}")
    if payload.get('seed') != seed:
        errors.append(f"seed mismatch: payload={payload.get('seed')!r} expected={seed}")
    missing_metrics = [k for k in REQUIRED_METRICS if k not in payload.get('metrics', {})]
    if missing_metrics:
        errors.append('missing metrics keys: ' + ','.join(missing_metrics))
    raw = payload.get('raw_detector_baseline', {})
    missing_raw = [k for k in REQUIRED_RAW if k not in raw]
    if missing_raw:
        errors.append('missing raw_detector_baseline keys: ' + ','.join(missing_raw))
    contract = payload.get('contract', {})
    contract_ok = (
        contract.get('execution_authorized') is False
        and contract.get('effect_invoked') is False
        and contract.get('effect_free') is True
        and contract.get('receipt_order_strict') is True
        and contract.get('advisory_only') is True
    )
    if not contract_ok:
        errors.append('contract flags mismatch')
    splits = payload.get('splits', {})
    expected = {'train': [1, 300], 'calib': [301, 400], 'holdout': [401, 600]}
    for name, frames in expected.items():
        if splits.get(name, {}).get('frames') != frames:
            errors.append(f'split {name} frames mismatch: {splits.get(name, {}).get("frames")!r}')
    return {'ok': not errors, 'errors': errors, 'checkpoint_sha256': {'local': sha_local, 'json': sha_json, 'match': sha_match}}


def run_node(tid, m):
    st = QueueStore(QUEUE)
    tasks = {x['id']: x for x in st.status()['plan']['tasks']}
    if tid not in tasks:
        st.enqueue(task_obj(tid, m), OWNER)
        log(f'{tid}: enqueued')
    elif tasks[tid]['state'] in TERMINAL_STATES:
        st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for proposal calibration head seeds 421/422')
        log(f'{tid}: requeued terminal task (was {tasks[tid]["state"]})')
    else:
        log(f'{tid}: existing task state={tasks[tid]["state"]} (not requeued)')

    while True:
        try:
            claim = st.claim_next(OWNER, GROUP, task_id=tid, lease_us=LEASE_US)
            break
        except Exception as exc:
            if 'capacity is occupied' not in str(exc):
                raise
            wait = random.uniform(15.0, 20.0)
            log(f'{tid}: capacity occupied, sleeping {wait:.1f}s before retry')
            time.sleep(wait)
    log(f'{tid}: claimed on {claim["resource_id"]} (fence_epoch={claim["fence_epoch"]}, lease_expires_at_us={claim["lease_expires_at_us"]})')

    remote = f'{BASE}/{tid}'
    local = ARTIFACT_ROOT / tid
    local.mkdir(parents=True, exist_ok=True)
    rr = {
        'task_id': tid,
        'resource': m['resource'],
        'seed': m['seed'],
        'owner': OWNER,
        'group': GROUP,
        'lease': {'fence_epoch': claim['fence_epoch'], 'lease_expires_at_us': claim['lease_expires_at_us']},
    }
    outcome = 'failed'
    detail = 'not completed'
    client = None
    try:
        client = connect(m['resource'])
        client.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/out')[1].read()
        sftp = client.open_sftp()
        put(sftp, SCRIPT, remote + '/scripts/mot17_proposal_calibration_head.py')
        put(sftp, GT_SRC, remote + '/data/gt.txt')
        put(sftp, DET_SRC, remote + '/data/det.txt')
        uploaded = {rel: sftp.stat(remote + '/' + rel).st_size for rel in ('scripts/mot17_proposal_calibration_head.py', 'data/gt.txt', 'data/det.txt')}
        sftp.close()
        rr['uploaded_bytes'] = uploaded
        cmd = (
            f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 '
            f'python3 -u scripts/mot17_proposal_calibration_head.py '
            f'--gt data/gt.txt --det data/det.txt --out out/result.json '
            f'--device cuda:0 --seed {m["seed"]} --epochs 80 ' + ' '.join(SPLIT_ARGS)
        )
        rr['command'] = cmd
        _, out_stream, err_stream = client.exec_command(cmd)
        stdout = out_stream.read().decode('utf-8', 'replace')
        stderr = err_stream.read().decode('utf-8', 'replace')
        code = out_stream.channel.recv_exit_status()
        rr['returncode'] = code
        rr['stdout_tail'] = stdout[-4000:]
        rr['stderr_tail'] = stderr[-6000:]
        sftp = client.open_sftp()
        for name in ('result.json', 'result.pt'):
            try:
                sftp.get(remote + '/out/' + name, str(local / name))
            except IOError:
                rr.setdefault('missing', []).append(name)
        try:
            rr['remote_out_listing'] = client.exec_command(f'ls -la {remote}/out')[1].read().decode('utf-8', 'replace')[-1200:]
        except Exception:
            pass
        sftp.close()
        verification = verify_local_result(local, m['seed'])
        rr['verification'] = verification
        if code == 0 and verification['ok']:
            outcome = 'done'
            detail = f"returncode=0; checkpoint_sha256={verification['checkpoint_sha256']['local']}"
        else:
            outcome = 'failed'
            detail = f"returncode={code}; verification_errors={'; '.join(verification.get('errors', []))[:300]}"
    except Exception as exc:
        rr['exception'] = repr(exc)
        outcome = 'failed'
        detail = repr(exc)[:400]
    finally:
        if client is not None:
            try:
                cleaned = client.exec_command(f'rm -rf {remote} && test ! -e {remote} && echo REMOTE_CLEANED')[1].read().decode('utf-8', 'replace').strip()
                rr['remote_cleanup'] = cleaned
            except Exception as exc:
                rr['remote_cleanup_error'] = repr(exc)
            try:
                client.close()
            except Exception:
                pass
        try:
            release = st.release(tid, OWNER, claim['fence_token'], outcome, detail)
            rr['released'] = {'outcome': outcome, 'detail': detail, 'digest': release.get('digest')}
            log(f'{tid}: released outcome={outcome}')
        except Exception as exc:
            rr['release_error'] = repr(exc)
            log(f'{tid}: release failed: {exc!r}')
        (local / 'runner_result.json').write_text(json.dumps(rr, indent=2) + '\n', encoding='utf-8')
    return rr


def safe_run(tid, m):
    try:
        return run_node(tid, m)
    except Exception as exc:
        log(f'{tid}: runner exception {exc!r}')
        return {'task_id': tid, 'resource': m['resource'], 'seed': m['seed'], 'returncode': -1, 'error': repr(exc)}


def mean_metrics(runs, field):
    values = {}
    for run in runs:
        src = run.get(field)
        if not isinstance(src, dict):
            continue
        for key, value in src.items():
            if isinstance(value, (int, float)) and not isinstance(value, bool):
                values.setdefault(key, []).append(float(value))
    return {key: sum(vals) / len(vals) for key, vals in values.items()}


def main():
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    for path, label in ((SCRIPT, 'head script'), (GT_SRC, 'gt.txt'), (DET_SRC, 'det.txt')):
        if not path.exists():
            raise FileNotFoundError(f'{label} not found: {path}')
    log(f'starting wave owner={OWNER} tasks={list(TASKS)} base={BASE}')
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        futures = [pool.submit(safe_run, tid, m) for tid, m in TASKS.items()]
        res = [fut.result() for fut in futures]
    runs = []
    for x in res:
        tid = x['task_id']
        m = TASKS[tid]
        local = ARTIFACT_ROOT / tid
        result_path = local / 'result.json'
        ckpt_path = local / 'result.pt'
        entry = {'task_id': tid, 'resource': m['resource'], 'seed': m['seed']}
        if result_path.exists():
            try:
                payload = json.loads(result_path.read_text(encoding='utf-8'))
                sha_local = hashlib.sha256(ckpt_path.read_bytes()).hexdigest() if ckpt_path.exists() else None
                entry.update({
                    'run_seed': payload.get('seed'),
                    'metrics': payload.get('metrics'),
                    'raw_detector_baseline': payload.get('raw_detector_baseline'),
                    'splits': payload.get('splits'),
                    'training': {k: payload.get('training', {}).get(k) for k in ('loss', 'positive_weight', 'temperature', 'threshold')},
                    'checkpoint': {
                        'path': str(ckpt_path),
                        'sha256': sha_local,
                        'json_sha256': payload.get('checkpoint_sha256'),
                        'match': sha_local == payload.get('checkpoint_sha256'),
                    },
                    'result': payload,
                })
            except Exception as exc:
                entry['error'] = repr(exc)
        else:
            entry['error'] = 'result.json missing'
        runs.append(entry)

    mean_head = mean_metrics(runs, 'metrics')
    mean_raw = mean_metrics(runs, 'raw_detector_baseline')
    shared = sorted(set(mean_head) & set(mean_raw))
    mean_delta = {k: mean_head[k] - mean_raw[k] for k in shared}

    qst = QueueStore(QUEUE).status()
    queue_info = {
        'digest': qst['digest'],
        'revision': qst['plan']['revision'],
        'leases': qst['leases'],
        'our_leases': [lease for lease in qst['leases'] if lease.get('owner') == OWNER],
        'audit': qst['audit'],
    }
    receipt_flags = [entry.get('result', {}).get('contract', {}).get('receipt_order_strict') is True for entry in runs]
    agg = {
        'schema': 'hyperreactor.mot17.proposal-calibration-wave.aggregate/1',
        'sequence': 'MOT17-02-FRCNN',
        'owner': OWNER,
        'group': GROUP,
        'config': {
            'splits': {'train': [1, 300], 'calib': [301, 400], 'holdout': [401, 600]},
            'epochs': 80,
            'seeds': {tid: m['seed'] for tid, m in TASKS.items()},
            'base_remote': BASE,
        },
        'runs': runs,
        'mean_metrics': mean_head,
        'mean_raw_detector_baseline': mean_raw,
        'mean_delta_head_minus_raw': mean_delta,
        'runner_results': res,
        'queue': queue_info,
        'contract': {
            'execution_authorized': False,
            'effect_invoked': False,
            'effect_free': True,
            'receipt_order_strict': bool(receipt_flags) and all(receipt_flags) and len(runs) == len(TASKS),
            'advisory_only': True,
            'statuses': ['suggestion', 'defer', 'abstain'],
        },
        'limitations': [
            'Same-sequence temporal holdout only (MOT17-02-FRCNN frames 401-600); no cross-sequence generalization is established.',
            'Features are normalized with the fixed 1920x1080 image size.',
            'Calibration heads and raw detector thresholds are advisory-only and effect-free.',
            'Raw frames, GT annotations and detector proposal files remain private and are not uploaded to any repository.',
            'Raw detector confidence baselines use a calib-selected threshold; holdout is never used for threshold selection.',
        ],
    }
    agg_path = ARTIFACT_ROOT / 'aggregate.json'
    agg_path.write_text(json.dumps(agg, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    summary = {
        'aggregate': str(agg_path),
        'runs': [
            {
                'task_id': entry['task_id'],
                'seed': entry.get('run_seed', entry['seed']),
                'metrics': entry.get('metrics'),
                'raw_detector_baseline': entry.get('raw_detector_baseline'),
                'checkpoint': entry.get('checkpoint'),
                'returncode': next((x.get('returncode') for x in res if x['task_id'] == entry['task_id']), None),
            }
            for entry in runs
        ],
        'mean_metrics': mean_head,
        'mean_raw_detector_baseline': mean_raw,
        'queue': {'digest': qst['digest'], 'revision': qst['plan']['revision'], 'leases': len(qst['leases']), 'our_leases': len(queue_info['our_leases']) },
    }
    print(json.dumps(summary, indent=2), flush=True)


if __name__ == '__main__':
    main()
