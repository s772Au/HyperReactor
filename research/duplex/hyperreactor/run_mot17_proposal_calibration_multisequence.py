from __future__ import annotations

import concurrent.futures
import hashlib
import json
import os
import pathlib
import shlex
import sys
import threading
import time

import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = (ROOT.parent / 'resource-queue').resolve()
if str(QUEUE) not in sys.path:
    sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore

PRIVATE = pathlib.Path.home() / '.codex/mot17-private-20270101'
CFG = json.loads((pathlib.Path.home() / '.hyperreactor/resource-queue/providers.local.json').read_text())
SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
SOURCE_FILES = {
    'MOT17-02-FRCNN': {
        'gt.txt': PRIVATE / 'train/MOT17-02-FRCNN/gt/gt.txt',
        'det.txt': PRIVATE / 'train/MOT17-02-FRCNN/det/det.txt',
        'seqinfo.ini': PRIVATE / 'train/MOT17-02-FRCNN/seqinfo.ini',
    },
}
for _seq in ('MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN'):
    SOURCE_FILES[_seq] = {
        'gt.txt': PRIVATE / 'sequences' / _seq / 'gt.txt',
        'det.txt': PRIVATE / 'sequences' / _seq / 'det.txt',
        'seqinfo.ini': PRIVATE / 'sequences' / _seq / 'seqinfo.ini',
    }
EXPECTED_SPLITS = {
    'MOT17-02-FRCNN': {'train': [1, 300], 'calib': [301, 400], 'holdout': [401, 600]},
    'MOT17-04-FRCNN': {'train': [1, 700], 'calib': [701, 900], 'holdout': [901, 1050]},
    'MOT17-05-FRCNN': {'train': None, 'calib': None, 'holdout': [1, 837]},
    'MOT17-09-FRCNN': {'train': [1, 350], 'calib': [351, 450], 'holdout': [451, 525]},
    'MOT17-10-FRCNN': {'train': [1, 400], 'calib': [401, 500], 'holdout': [501, 654]},
}
OWNER = 'codex-mot17-multiseq-20270102'
GROUP = 'model-training'
SCRIPT = ROOT / 'mot17_proposal_calibration_multisequence.py'
BASE = '/tmp/hr-mot17-multiseq-20270102'
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'seed': 431},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'seed': 432},
}
ARTIFACT_ROOT = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ-WAVE-20270102'
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
SCHEMA = 'hyperreactor.mot17.proposal-calibration-multisequence/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-multisequence.aggregate/1'
VARIANTS = ['native', 'fixed1920']
REQUIRED_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall']
REQUIRED_GROUPS = ['seen_seq_holdouts', 'unseen_05', 'all']
TRANSFER_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-TRANSFER-WAVE-20270102/aggregate.json'
CALIB_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-WAVE-20270102/aggregate.json'
QUEUE_LOCK = threading.Lock()


def log(message):
    print(f'[{time.strftime("%Y-%m-%dT%H:%M:%S")}] {message}', flush=True)


def sha256_file(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def task_obj(tid, m):
    return {
        'id': tid,
        'purpose': 'MOT17 multi-sequence detector-proposal calibration head (native vs fixed1920 normalization; seeds 431/432)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration-multiseq/{tid}',
            'owner_label': GROUP,
            'notes': 'multi-seq train/calib/holdout; native vs fixed1920; MOT17-05 fully held out; advisory-only, effect-free',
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


def remote_sha256(client, paths):
    cmd = 'sha256sum ' + ' '.join(shlex.quote(p) for p in paths)
    _, stdout, stderr = client.exec_command(cmd)
    out = stdout.read().decode('utf-8', 'replace')
    err = stderr.read().decode('utf-8', 'replace')
    code = stdout.channel.recv_exit_status()
    if code != 0:
        raise RuntimeError(f'sha256sum failed rc={code}: {err[:300]}')
    hashes = {}
    for line in out.strip().splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2:
            hashes[parts[1].strip()] = parts[0].strip()
    return hashes


def verify_local_result(local, seed):
    errors = []
    result_path = local / 'result.json'
    ckpt_paths = {v: local / f'mot17-proposal-multiseq-seed{seed}-{v}.pt' for v in VARIANTS}
    if not result_path.exists():
        errors.append('missing result.json')
    for v, p in ckpt_paths.items():
        if not p.exists():
            errors.append(f'missing {p.name}')
    if errors:
        return {'ok': False, 'errors': errors}
    try:
        payload = json.loads(result_path.read_text(encoding='utf-8'))
    except Exception as exc:
        return {'ok': False, 'errors': [f'invalid result.json: {exc!r}']}
    if payload.get('schema') != SCHEMA:
        errors.append(f"unexpected schema: {payload.get('schema')!r}")
    if payload.get('seed') != seed:
        errors.append(f"seed mismatch: payload={payload.get('seed')!r} expected={seed}")
    if payload.get('seeds') != [seed]:
        errors.append(f"seeds mismatch: payload={payload.get('seeds')!r} expected={[seed]!r}")
    if payload.get('variants') != VARIANTS:
        errors.append(f"variants mismatch: {payload.get('variants')!r}")
    contract = payload.get('contract', {})
    contract_ok = (
        contract.get('execution_authorized') is False
        and contract.get('effect_invoked') is False
        and contract.get('effect_free') is True
        and contract.get('receipt_order_strict') is True
        and contract.get('advisory_only') is True
        and contract.get('statuses') == ['suggestion', 'defer', 'abstain']
    )
    if not contract_ok:
        errors.append('contract flags mismatch')
    splits = payload.get('splits', {}).get('per_sequence', {})
    for seq, expected in EXPECTED_SPLITS.items():
        ent = splits.get(seq, {})
        for key in ('train', 'calib', 'holdout'):
            if ent.get(key) != expected[key]:
                errors.append(f'split {seq}/{key} mismatch: {ent.get(key)!r} != {expected[key]!r}')
    prov = payload.get('provenance', {}).get('sequences', {})
    for seq in SEQUENCES:
        pe = prov.get(seq, {})
        for key in ('gt_sha256', 'det_sha256', 'seqinfo_sha256'):
            val = pe.get(key)
            if not (isinstance(val, str) and len(val) == 64 and all(ch in '0123456789abcdef' for ch in val)):
                errors.append(f'provenance {seq}/{key} missing or invalid')
    refs = payload.get('comparison_references', {})
    if refs.get('quoted') is not True:
        errors.append('comparison_references.quoted is not True')
    transfer_ref = refs.get('existing_02_only_transfer', {})
    if transfer_ref.get('quoted') is not True:
        errors.append('existing_02_only_transfer.quoted is not True')
    if not isinstance(transfer_ref.get('per_sequence_seed_mean'), dict):
        errors.append('existing_02_only_transfer.per_sequence_seed_mean missing')
    ckpt_verify = {}
    for v in VARIANTS:
        detail = payload.get('variants_detail', {}).get(v, {})
        ck = detail.get('checkpoint', {})
        local_bytes = ckpt_paths[v].stat().st_size
        local_sha = sha256_file(ckpt_paths[v])
        json_sha = payload.get('checkpoint_sha256', {}).get(v)
        det_sha = ck.get('sha256')
        det_bytes = ck.get('bytes')
        match = bool(local_sha) and local_sha == json_sha == det_sha
        if not match:
            errors.append(f'{v}: checkpoint sha mismatch local={local_sha} json={json_sha} detail={det_sha}')
        if local_bytes != det_bytes or local_bytes != payload.get('checkpoint_bytes', {}).get(v):
            errors.append(f'{v}: checkpoint bytes mismatch local={local_bytes} detail={det_bytes} json={payload.get("checkpoint_bytes", {}).get(v)}')
        if ck.get('file') != f'result_{v}.pt':
            errors.append(f'{v}: unexpected checkpoint file field {ck.get("file")!r}')
        if ck.get('seed') != seed:
            errors.append(f'{v}: checkpoint seed mismatch {ck.get("seed")!r}')
        if ck.get('feature_names') != ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']:
            errors.append(f'{v}: checkpoint feature_names mismatch')
        temp = payload.get('temperature', {}).get(v)
        thr = payload.get('threshold', {}).get(v)
        raw_thr = payload.get('raw_threshold', {}).get(v)
        sel = detail.get('calibration_selection', {})
        if sel.get('holdout_used_for_selection') is not False:
            errors.append(f'{v}: holdout_used_for_selection is not False')
        if sel.get('temperature', {}).get('selected') != temp:
            errors.append(f'{v}: temperature alias mismatch')
        if sel.get('head_threshold', {}).get('selected') != thr:
            errors.append(f'{v}: threshold alias mismatch')
        if sel.get('raw_detector_threshold', {}).get('selected') != raw_thr:
            errors.append(f'{v}: raw_threshold alias mismatch')
        if detail.get('temperature') != temp or detail.get('threshold') != thr or detail.get('raw_threshold') != raw_thr:
            errors.append(f'{v}: variant temperature/threshold mismatch')
        if not (temp and 0.5 <= float(temp) <= 3.0):
            errors.append(f'{v}: temperature out of grid {temp!r}')
        if not (thr and 0.05 <= float(thr) <= 1.0):
            errors.append(f'{v}: threshold out of grid {thr!r}')
        metrics = detail.get('metrics', {})
        per_seq = metrics.get('per_sequence', {})
        for seq in SEQUENCES:
            ent = per_seq.get(seq, {})
            for branch in ('head', 'raw_detector_baseline'):
                bm = ent.get(branch, {})
                miss = [k for k in REQUIRED_METRICS if k not in bm]
                if miss:
                    errors.append(f'{v}/{seq}/{branch} missing metrics: ' + ','.join(miss))
            if 'head_auroc_threshold_independent' not in ent:
                errors.append(f'{v}/{seq}: missing head_auroc_threshold_independent')
            elif ent.get('head', {}).get('auroc') != ent.get('head_auroc_threshold_independent'):
                errors.append(f'{v}/{seq}: head AUROC vs threshold-independent mismatch')
        agg = metrics.get('aggregation', {})
        for grp in REQUIRED_GROUPS:
            gent = agg.get(grp, {})
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    if not isinstance(gent.get(aggname, {}).get(branch), dict):
                        errors.append(f'{v}/{grp}/{aggname}/{branch} missing')
        alias_pm = payload.get('per_sequence_metrics', {}).get(v, {})
        for seq in SEQUENCES:
            for branch in ('head', 'raw_detector_baseline'):
                a = alias_pm.get(seq, {}).get(branch, {})
                b = per_seq.get(seq, {}).get(branch, {})
                if a != b:
                    errors.append(f'{v}/{seq}/{branch}: per_sequence_metrics alias differs from variants_detail')
        ckpt_verify[v] = {
            'local': local_sha, 'json': json_sha, 'detail': det_sha, 'match': match,
            'bytes_local': local_bytes, 'bytes_json': det_bytes,
        }
    return {
        'ok': not errors, 'errors': errors, 'checkpoint_sha256': ckpt_verify,
        'temperature': payload.get('temperature'), 'threshold': payload.get('threshold'),
        'raw_threshold': payload.get('raw_threshold'),
        'split_frames': {seq: splits.get(seq, {}) for seq in SEQUENCES},
    }


def run_node(tid, m):
    with QUEUE_LOCK:
        st = QueueStore(QUEUE)
        tasks = {x['id']: x for x in st.status()['plan']['tasks']}
        if tid not in tasks:
            st.enqueue(task_obj(tid, m), OWNER)
            log(f'{tid}: enqueued')
        elif tasks[tid]['state'] in TERMINAL_STATES:
            st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for multiseq calibration head seeds 431/432 (native vs fixed1920)')
            log(f'{tid}: requeued terminal task (was {tasks[tid]["state"]})')
        else:
            log(f'{tid}: existing task state={tasks[tid]["state"]} (not requeued)')

    while True:
        try:
            with QUEUE_LOCK:
                claim = st.claim_next(OWNER, GROUP, task_id=tid, lease_us=LEASE_US)
            break
        except Exception as exc:
            if 'capacity is occupied' not in str(exc):
                raise
            log(f'{tid}: capacity occupied, sleeping 15.0s before retry')
            time.sleep(15.0)
    log(f'{tid}: claimed on {claim["resource_id"]} (fence_epoch={claim["fence_epoch"]}, lease_expires_at_us={claim["lease_expires_at_us"]})')

    remote = f'{BASE}/{tid}'
    local = ARTIFACT_ROOT / tid
    local.mkdir(parents=True, exist_ok=True)
    seed = int(m['seed'])
    rr = {
        'task_id': tid, 'resource': m['resource'], 'seed': seed,
        'owner': OWNER, 'group': GROUP, 'base_remote': BASE,
        'lease': {'fence_epoch': claim.get('fence_epoch'), 'lease_expires_at_us': claim.get('lease_expires_at_us')},
    }
    outcome = 'failed'
    detail = 'not completed'
    client = None
    sftp = None
    try:
        client = connect(m['resource'])
        client.get_transport().set_keepalive(30)
        client.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/out')[1].read()
        sftp = client.open_sftp()
        upload_plan = [('scripts/mot17_proposal_calibration_multisequence.py', SCRIPT)]
        put(sftp, SCRIPT, remote + '/scripts/mot17_proposal_calibration_multisequence.py')
        for seq in SEQUENCES:
            for name in ('gt.txt', 'det.txt', 'seqinfo.ini'):
                src = SOURCE_FILES[seq][name]
                rel = f'data/{seq}/{name}'
                put(sftp, src, remote + '/' + rel)
                upload_plan.append((rel, src))
        uploaded = {rel: sftp.stat(remote + '/' + rel).st_size for rel, _ in upload_plan}
        sftp.close()
        sftp = None
        local_sha = {rel: sha256_file(src) for rel, src in upload_plan}
        remote_sha = remote_sha256(client, [remote + '/' + rel for rel, _ in upload_plan])
        remote_sha_rel = {rel: remote_sha.get(remote + '/' + rel) for rel, _ in upload_plan}
        mismatches = [rel for rel in local_sha if local_sha[rel] != remote_sha_rel.get(rel)]
        rr['upload_plan'] = {
            'files': list(local_sha.keys()),
            'remote_root': remote + '/data',
            'local_sha256': local_sha,
            'remote_sha256': remote_sha_rel,
            'sha_match': not mismatches,
        }
        rr['uploaded_bytes'] = uploaded
        if mismatches:
            raise RuntimeError('upload sha256 mismatch: ' + ','.join(mismatches))
        cmd = (
            f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 '
            f'python3 -u scripts/mot17_proposal_calibration_multisequence.py '
            f'--data-root data --out out --device cuda:0 --seed {seed} --epochs 80 --batch-size 512'
        )
        rr['command'] = cmd
        _, out_stream, err_stream = client.exec_command(cmd)
        stdout = out_stream.read().decode('utf-8', 'replace')
        stderr = err_stream.read().decode('utf-8', 'replace')
        code = out_stream.channel.recv_exit_status()
        rr['returncode'] = code
        rr['stdout_tail'] = stdout[-6000:]
        rr['stderr_tail'] = stderr[-8000:]
        remote_out_shas = {}
        for name in ('result.json', 'result_native.pt', 'result_fixed1920.pt'):
            try:
                rsha = remote_sha256(client, [remote + '/out/' + name])
                remote_out_shas[name] = rsha.get(remote + '/out/' + name)
            except Exception as exc:
                rr.setdefault('remote_hash_errors', []).append(f'{name}: {exc!r}')
        sftp = client.open_sftp()
        downloads = [('result.json', 'result.json')]
        for v in VARIANTS:
            downloads.append((f'result_{v}.pt', f'mot17-proposal-multiseq-seed{seed}-{v}.pt'))
        for remote_name, local_name in downloads:
            try:
                sftp.get(remote + '/out/' + remote_name, str(local / local_name))
            except IOError:
                rr.setdefault('missing', []).append(remote_name)
        try:
            rr['remote_out_listing'] = client.exec_command(f'ls -la {remote}/out')[1].read().decode('utf-8', 'replace')[-1600:]
        except Exception:
            pass
        sftp.close()
        sftp = None
        rr['remote_artifact_sha256'] = remote_out_shas
        local_out_shas = {}
        for remote_name, local_name in downloads:
            lp = local / local_name
            if lp.exists():
                local_out_shas[local_name] = sha256_file(lp)
        rr['local_artifact_sha256'] = local_out_shas
        xcheck = {}
        for remote_name, local_name in downloads:
            rs = remote_out_shas.get(remote_name)
            ls = local_out_shas.get(local_name)
            xcheck[local_name] = {'remote_sha256': rs, 'local_sha256': ls, 'match': bool(rs) and rs == ls}
        rr['download_sha_check'] = xcheck
        if (local / 'result.json').exists():
            verification = verify_local_result(local, seed)
        else:
            verification = {'ok': False, 'errors': ['result.json missing after download']}
        if any(not x['match'] for x in xcheck.values()):
            verification.setdefault('errors', []).append('downloaded artifact sha256 differs from remote sha256')
            verification['ok'] = False
        rr['verification'] = verification
        if code == 0 and verification['ok']:
            outcome = 'done'
            detail = f"returncode=0; checkpoint_sha256={json.dumps({v: verification['checkpoint_sha256'][v]['local'] for v in VARIANTS}, sort_keys=True)}"
        else:
            outcome = 'failed'
            detail = f"returncode={code}; verification_errors={'; '.join(verification.get('errors', []))[:400]}"
    except Exception as exc:
        rr['exception'] = repr(exc)
        outcome = 'failed'
        detail = repr(exc)[:400]
    finally:
        if sftp is not None:
            try:
                sftp.close()
            except Exception:
                pass
        if client is not None:
            try:
                cleaned = client.exec_command(f'rm -rf {remote} && test ! -e {remote} && echo REMOTE_CLEANED')[1].read().decode('utf-8', 'replace').strip()
                rr['remote_cleanup'] = cleaned
            except Exception as exc:
                rr['remote_cleanup_error'] = repr(exc)
            try:
                absent = client.exec_command(f'test ! -e {remote} && echo REMOTE_ABSENT')[1].read().decode('utf-8', 'replace').strip()
                rr['remote_absent_after_cleanup'] = absent == 'REMOTE_ABSENT'
            except Exception as exc:
                rr['remote_absent_check_error'] = repr(exc)
            try:
                client.close()
            except Exception:
                pass
        try:
            with QUEUE_LOCK:
                release = st.release(tid, OWNER, claim['fence_token'], outcome, detail)
            rr['released'] = {'outcome': outcome, 'detail': detail, 'digest': release.get('digest') if isinstance(release, dict) else None}
            log(f'{tid}: released outcome={outcome}')
        except Exception as exc:
            rr['release_error'] = repr(exc)
            log(f'{tid}: release failed: {exc!r}')
        (local / 'runner_result.json').write_text(json.dumps(rr, indent=2) + chr(10), encoding='utf-8')
    return rr


def safe_run(tid, m):
    try:
        return run_node(tid, m)
    except Exception as exc:
        log(f'{tid}: runner exception {exc!r}')
        return {'task_id': tid, 'resource': m['resource'], 'seed': m['seed'], 'returncode': -1, 'error': repr(exc)}


def mean_dicts(dicts):
    dicts = [d for d in dicts if isinstance(d, dict)]
    if not dicts:
        return None
    keys = [k for k in dicts[0].keys() if all(isinstance(d.get(k), (int, float)) and not isinstance(d.get(k), bool) for d in dicts)]
    return {k: float(sum(float(d[k]) for d in dicts) / len(dicts)) for k in keys}


def aggregate_seed_mean(payloads):
    out = {}
    if not payloads:
        return out
    for v in VARIANTS:
        if not all(v in p.get('aggregation', {}) and v in p.get('per_sequence_metrics', {}) for p in payloads):
            continue
        per_seq = {}
        for seq in SEQUENCES:
            ent = {
                'head': mean_dicts([p['per_sequence_metrics'][v][seq]['head'] for p in payloads]),
                'head_auroc_threshold_independent': float(sum(float(p['per_sequence_metrics'][v][seq]['head_auroc_threshold_independent']) for p in payloads) / len(payloads)),
                'raw_detector_baseline': mean_dicts([p['per_sequence_metrics'][v][seq]['raw_detector_baseline'] for p in payloads]),
                'raw_auroc_threshold_independent': float(sum(float(p['per_sequence_metrics'][v][seq]['raw_auroc_threshold_independent']) for p in payloads) / len(payloads)),
            }
            ent['delta_head_minus_raw'] = {k: float(ent['head'][k]) - float(ent['raw_detector_baseline'][k]) for k in ent['head'] if k in ent['raw_detector_baseline']}
            per_seq[seq] = ent
        groups = {}
        for grp in payloads[0]['aggregation'][v].keys():
            g_out = {
                'sequences': payloads[0]['aggregation'][v][grp].get('sequences'),
                'sequence_count': payloads[0]['aggregation'][v][grp].get('sequence_count'),
                'pooled': {}, 'macro': {},
                'head_auroc_threshold_independent': {},
            }
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    g_out[aggname][branch] = mean_dicts([p['aggregation'][v][grp][aggname][branch] for p in payloads])
            for key in ('pooled', 'macro'):
                vals = [p['aggregation'][v][grp].get('head_auroc_threshold_independent', {}).get(key) for p in payloads]
                vals = [x for x in vals if isinstance(x, (int, float)) and not isinstance(x, bool)]
                if vals:
                    g_out['head_auroc_threshold_independent'][key] = float(sum(vals) / len(vals))
            groups[grp] = g_out
        out[v] = {'per_sequence': per_seq, 'aggregation': groups}
    return out


def metric_subset(m):
    return {k: float(m[k]) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc') if k in m}


def delta(a, b):
    return {k: float(a[k]) - float(b[k]) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc') if k in a and k in b}


def build_comparison(seed_mean, refs, payloads):
    if not refs or not seed_mean or len(seed_mean) != len(VARIANTS):
        return None, None
    transfer = refs.get('existing_02_only_transfer', {})
    same_seq = refs.get('existing_02_only_same_sequence_holdout', {})
    base_per_seq = transfer.get('per_sequence_seed_mean', {})
    base_groups = transfer.get('aggregation_seed_mean', {})
    dims = {}
    for p in payloads:
        for seq, ent in p.get('splits', {}).get('per_sequence', {}).items():
            dims[seq] = {'imWidth': ent.get('imWidth'), 'imHeight': ent.get('imHeight'), 'seqLength': ent.get('seqLength'), 'holdout': ent.get('holdout')}

    def baseline_for_seq(seq):
        if seq == 'MOT17-02-FRCNN':
            return {
                'scope': 'existing_02_only_same_sequence_holdout', 'quoted': True,
                'source': same_seq.get('source_artifact'),
                'head': metric_subset(same_seq.get('head', {})),
                'raw_detector_baseline': metric_subset(same_seq.get('raw_detector_baseline', {})),
            }
        ent = base_per_seq.get(seq)
        if not ent:
            return None
        return {
            'scope': 'existing_02_only_transfer', 'quoted': True,
            'source': transfer.get('source_artifact'),
            'head': metric_subset(ent.get('head', {})),
            'raw_detector_baseline': metric_subset(ent.get('raw_detector_baseline', {})),
        }

    table_per_seq = {}
    comparison_per_seq = {}
    for seq in SEQUENCES:
        raw = metric_subset(seed_mean['native']['per_sequence'][seq]['raw_detector_baseline'])
        native = metric_subset(seed_mean['native']['per_sequence'][seq]['head'])
        fixed = metric_subset(seed_mean['fixed1920']['per_sequence'][seq]['head'])
        base = baseline_for_seq(seq)
        row = {
            'imWidth': dims.get(seq, {}).get('imWidth'),
            'imHeight': dims.get(seq, {}).get('imHeight'),
            'seqLength': dims.get(seq, {}).get('seqLength'),
            'holdout_frames': dims.get(seq, {}).get('holdout'),
            'resolution_differs_from_fixed1920': bool(dims.get(seq, {}).get('imWidth') is not None and (dims.get(seq, {}).get('imWidth'), dims.get(seq, {}).get('imHeight')) != (1920, 1080)),
            'raw': raw,
            'native_seed_mean': native,
            'fixed1920_seed_mean': fixed,
            'existing_02_only_baseline': base,
            'delta_native_minus_raw': delta(native, raw),
            'delta_fixed1920_minus_raw': delta(fixed, raw),
            'delta_native_minus_fixed1920': delta(native, fixed),
        }
        if base:
            row['delta_native_minus_baseline_head'] = delta(native, base['head'])
            row['delta_fixed1920_minus_baseline_head'] = delta(fixed, base['head'])
            row['delta_raw_minus_baseline_raw'] = delta(raw, base['raw_detector_baseline'])
        table_per_seq[seq] = row
        comparison_per_seq[seq] = row

    table_groups = {}
    for grp in ('seen_seq_holdouts', 'unseen_05', 'all', 'prior_transfer_scope_04_05_09_10', 'prior_same_resolution_04_09_10'):
        if grp not in seed_mean['native']['aggregation']:
            continue
        g_native = seed_mean['native']['aggregation'][grp]
        g_fixed = seed_mean['fixed1920']['aggregation'][grp]
        grow = {'sequences': g_native.get('sequences'), 'sequence_count': g_native.get('sequence_count')}
        base_g = None
        if grp == 'prior_transfer_scope_04_05_09_10' and base_groups.get('all_sequences'):
            b = base_groups['all_sequences']
            base_g = {
                'scope': 'existing_02_only_transfer.all_sequences', 'quoted': True,
                'head': {'macro': metric_subset(b['head']['macro']), 'pooled': metric_subset(b['head']['pooled'])},
                'raw_detector_baseline': {'macro': metric_subset(b['raw_detector_baseline']['macro']), 'pooled': metric_subset(b['raw_detector_baseline']['pooled'])},
            }
        elif grp == 'prior_same_resolution_04_09_10' and base_groups.get('same_resolution_1920x1080'):
            b = base_groups['same_resolution_1920x1080']
            base_g = {
                'scope': 'existing_02_only_transfer.same_resolution_1920x1080', 'quoted': True,
                'head': {'macro': metric_subset(b['head']['macro']), 'pooled': metric_subset(b['head']['pooled'])},
                'raw_detector_baseline': {'macro': metric_subset(b['raw_detector_baseline']['macro']), 'pooled': metric_subset(b['raw_detector_baseline']['pooled'])},
            }
        elif grp == 'unseen_05' and base_per_seq.get('MOT17-05-FRCNN'):
            ent = base_per_seq['MOT17-05-FRCNN']
            b = metric_subset(ent['head'])
            br = metric_subset(ent['raw_detector_baseline'])
            base_g = {
                'scope': 'existing_02_only_transfer.MOT17-05-FRCNN', 'quoted': True,
                'head': {'macro': b, 'pooled': b},
                'raw_detector_baseline': {'macro': br, 'pooled': br},
            }
        for aggname in ('pooled', 'macro'):
            n = metric_subset(g_native[aggname]['head'])
            f = metric_subset(g_fixed[aggname]['head'])
            r = metric_subset(g_native[aggname]['raw_detector_baseline'])
            grow[aggname] = {
                'raw': r, 'native_seed_mean': n, 'fixed1920_seed_mean': f,
                'delta_native_minus_raw': delta(n, r),
                'delta_fixed1920_minus_raw': delta(f, r),
                'delta_native_minus_fixed1920': delta(n, f),
            }
            if base_g:
                bg = base_g['head'][aggname]
                bgr = base_g['raw_detector_baseline'][aggname]
                grow[aggname]['existing_02_only_baseline'] = {'scope': base_g['scope'], 'head': bg, 'raw_detector_baseline': bgr}
                grow[aggname]['delta_native_minus_baseline_head'] = delta(n, bg)
                grow[aggname]['delta_fixed1920_minus_baseline_head'] = delta(f, bg)
                grow[aggname]['delta_raw_minus_baseline_raw'] = delta(r, bgr)
            else:
                grow[aggname]['existing_02_only_baseline'] = None
                grow[aggname]['baseline_note'] = 'No directly comparable prior aggregate for this group: existing 02-only transfer covers only 04/05/09/10 (prior_transfer_scope_04_05_09_10) and 04/09/10 (prior_same_resolution_04_09_10); 02 baseline is same-sequence holdout only.'
        table_groups[grp] = grow

    def summarize_scope(seqs):
        vs_base = {}
        for variant in VARIANTS:
            f1_cmp = {}
            auroc_cmp = {}
            for seq in seqs:
                base = baseline_for_seq(seq)
                if not base:
                    continue
                nv = metric_subset(seed_mean[variant]['per_sequence'][seq]['head'])
                for key, out in (('f1', f1_cmp), ('auroc', auroc_cmp)):
                    d = float(nv[key]) - float(base['head'][key])
                    verdict = 'improved' if d > 1e-12 else ('degraded' if d < -1e-12 else 'equal')
                    out[seq] = {'delta': d, 'verdict': verdict}
            vs_base[variant] = {
                'f1_vs_baseline_head': f1_cmp,
                'auroc_vs_baseline_head': auroc_cmp,
                'f1_improved_count': sum(1 for x in f1_cmp.values() if x['verdict'] == 'improved'),
                'f1_degraded_count': sum(1 for x in f1_cmp.values() if x['verdict'] == 'degraded'),
                'auroc_improved_count': sum(1 for x in auroc_cmp.values() if x['verdict'] == 'improved'),
                'auroc_degraded_count': sum(1 for x in auroc_cmp.values() if x['verdict'] == 'degraded'),
            }
        vs_raw = {}
        for variant in VARIANTS:
            f1_better = f1_worse = a_better = a_worse = 0
            for seq in seqs:
                h = metric_subset(seed_mean[variant]['per_sequence'][seq]['head'])
                r = metric_subset(seed_mean[variant]['per_sequence'][seq]['raw_detector_baseline'])
                f1_better += int(h['f1'] > r['f1'])
                f1_worse += int(h['f1'] < r['f1'])
                a_better += int(h['auroc'] > r['auroc'])
                a_worse += int(h['auroc'] < r['auroc'])
            vs_raw[variant] = {
                'f1_better_than_raw_count': f1_better, 'f1_worse_than_raw_count': f1_worse,
                'auroc_better_than_raw_count': a_better, 'auroc_worse_than_raw_count': a_worse,
            }
        return {'vs_baseline_head': vs_base, 'vs_new_raw': vs_raw}

    summary_counts = {
        'seen_seq_holdouts_02_04_09_10': summarize_scope(['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']),
        'transfer_sequences_04_05_09_10': summarize_scope(['MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']),
        'unseen_05': summarize_scope(['MOT17-05-FRCNN']),
    }

    seq05_native = metric_subset(seed_mean['native']['per_sequence']['MOT17-05-FRCNN']['head'])
    seq05_fixed = metric_subset(seed_mean['fixed1920']['per_sequence']['MOT17-05-FRCNN']['head'])
    seq05_raw = metric_subset(seed_mean['native']['per_sequence']['MOT17-05-FRCNN']['raw_detector_baseline'])
    b05 = baseline_for_seq('MOT17-05-FRCNN')
    b05_head = b05['head'] if b05 else {}
    domain_shift_05 = {
        'sequence': 'MOT17-05-FRCNN',
        'native_resolution': '640x480 (837 frames, fully unseen)',
        'raw': seq05_raw,
        'native_seed_mean': seq05_native,
        'fixed1920_seed_mean': seq05_fixed,
        'existing_02_only_transfer_head': b05_head,
        'delta_native_minus_raw': delta(seq05_native, seq05_raw),
        'delta_fixed1920_minus_raw': delta(seq05_fixed, seq05_raw),
        'delta_native_minus_fixed1920': delta(seq05_native, seq05_fixed),
        'delta_native_minus_existing_02only_head': delta(seq05_native, b05_head) if b05_head else None,
        'delta_fixed1920_minus_existing_02only_head': delta(seq05_fixed, b05_head) if b05_head else None,
        'native_auroc_ge_raw_auroc': bool(seq05_native['auroc'] >= seq05_raw['auroc']),
        'fixed1920_auroc_ge_raw_auroc': bool(seq05_fixed['auroc'] >= seq05_raw['auroc']),
    }

    comparison = {
        'quoted': True,
        'note': 'All existing 02-only baseline numbers are quoted from prior local artifacts (SHA-verified in config.reference_sha_checks) and were not recomputed in this wave. Deltas are new minus baseline (head/raw) or head minus raw where labelled. MOT17-02 baseline is the prior same-sequence holdout; 04/05/09/10 baselines are the prior 02-only transfer evaluation (PR #1214).',
        'baseline_sources': {
            'existing_02_only_transfer': {'source_artifact': transfer.get('source_artifact'), 'public_evidence': transfer.get('public_evidence')},
            'existing_02_only_same_sequence_holdout': {'source_artifact': same_seq.get('source_artifact')},
        },
        'protocol_caveat': 'Existing 02-only transfer evaluated MOT17-04/05/09/10 over all frames of each sequence; this wave evaluates 04 frames 901-1050, 05 frames 1-837, 09 frames 451-525, 10 frames 501-654 (task holdout splits), and 02 frames 401-600. Frame ranges coincide for 02 and 05 only; 04/09/10 comparisons are on the wave holdout tail subset, which is included in but smaller than the prior full-sequence evaluation. New raw baseline metrics on 04/09/10 therefore differ from prior quoted transfer raw metrics because the evaluated frame ranges differ; For 02 and 05 raw AUROC matches the prior quoted values, but raw F1 differs because the raw threshold was reselected at 0.23 instead of the prior 0.19 (02 0.915884 -> 0.914644; 05 0.972320 -> 0.970993).',
        'per_sequence': comparison_per_seq,
        'group_apples_to_apples': {grp: table_groups[grp] for grp in ('prior_transfer_scope_04_05_09_10', 'prior_same_resolution_04_09_10', 'unseen_05') if grp in table_groups},
        'summary_counts': summary_counts,
        'domain_shift_05': domain_shift_05,
    }
    table = {
        'seed_mean_note': 'Unweighted mean across seeds available (431/432); the raw detector baseline is identical across seeds within a variant.',
        'per_sequence': table_per_seq,
        'groups': table_groups,
        'columns_f1_auroc': ['raw_f1', 'raw_auroc', 'native_seed_mean_f1', 'native_seed_mean_auroc', 'fixed1920_seed_mean_f1', 'fixed1920_seed_mean_auroc', 'existing_02_only_baseline_f1', 'existing_02_only_baseline_auroc'],
    }
    return table, comparison


def main():
    started = time.perf_counter()
    started_unix = time.time()
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    for path, label in [(SCRIPT, 'multiseq script')]:
        if not path.exists():
            raise FileNotFoundError(f'{label} not found: {path}')
    for seq in SEQUENCES:
        for name in ('gt.txt', 'det.txt', 'seqinfo.ini'):
            path = SOURCE_FILES[seq][name]
            if not path.exists():
                raise FileNotFoundError(f'{seq}/{name} not found: {path}')
    reference_sha_checks = {
        'transfer_aggregate': {'path': str(TRANSFER_AGG), 'sha256': sha256_file(TRANSFER_AGG)},
        'calibration_aggregate': {'path': str(CALIB_AGG), 'sha256': sha256_file(CALIB_AGG)},
    }
    log(f'starting wave owner={OWNER} tasks={list(TASKS)} base={BASE} artifact_root={ARTIFACT_ROOT}')
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        futures = [pool.submit(safe_run, tid, m) for tid, m in TASKS.items()]
        res = [fut.result() for fut in futures]
    res_by_tid = {x.get('task_id'): x for x in res}
    res = [res_by_tid.get(tid, {'task_id': tid, 'resource': m['resource'], 'seed': m['seed'], 'returncode': -1, 'error': 'runner result missing'}) for tid, m in TASKS.items()]

    runs = []
    payloads = []
    for x in res:
        tid = x['task_id']
        m = TASKS[tid]
        seed = int(m['seed'])
        local = ARTIFACT_ROOT / tid
        result_path = local / 'result.json'
        entry = {'task_id': tid, 'resource': m['resource'], 'seed': seed, 'returncode': x.get('returncode'), 'runner_result': x}
        if result_path.exists():
            try:
                payload = json.loads(result_path.read_text(encoding='utf-8'))
                payloads.append(payload)
                ckpts = {}
                for v in VARIANTS:
                    fp = local / f'mot17-proposal-multiseq-seed{seed}-{v}.pt'
                    local_sha = sha256_file(fp) if fp.exists() else None
                    json_sha = payload.get('checkpoint_sha256', {}).get(v)
                    det_sha = payload.get('variants_detail', {}).get(v, {}).get('checkpoint', {}).get('sha256')
                    ckpts[v] = {
                        'path': str(fp), 'file': fp.name, 'exists': fp.exists(),
                        'bytes': int(fp.stat().st_size) if fp.exists() else None,
                        'sha256': local_sha, 'json_sha256': json_sha, 'detail_sha256': det_sha,
                        'match': bool(local_sha) and local_sha == json_sha == det_sha,
                    }
                entry.update({
                    'run_seed': payload.get('seed'),
                    'temperature': payload.get('temperature'),
                    'threshold': payload.get('threshold'),
                    'raw_threshold': payload.get('raw_threshold'),
                    'checkpoints': ckpts,
                    'per_sequence_metrics': payload.get('per_sequence_metrics'),
                    'aggregation': payload.get('aggregation'),
                    'training': payload.get('training'),
                    'splits': payload.get('splits'),
                    'calibration_selection': payload.get('calibration_selection'),
                    'comparison_references': payload.get('comparison_references'),
                    'determinism': payload.get('determinism'),
                    'timing': payload.get('timing'),
                    'device': payload.get('device'),
                    'device_info': payload.get('device_info'),
                    'result': payload,
                })
            except Exception as exc:
                entry['error'] = repr(exc)
        else:
            entry['error'] = 'result.json missing'
        runs.append(entry)

    seed_mean = aggregate_seed_mean(payloads)
    refs = payloads[0].get('comparison_references') if payloads else None
    table, comparison = build_comparison(seed_mean, refs, payloads)
    expected_refs = {
        'transfer_aggregate': (refs or {}).get('existing_02_only_transfer', {}).get('source_artifact', {}).get('sha256'),
        'calibration_aggregate': (refs or {}).get('existing_02_only_same_sequence_holdout', {}).get('source_artifact', {}).get('sha256'),
    }
    ref_sha_ok = bool(refs) and all(expected_refs[k] and reference_sha_checks[k]['sha256'] == expected_refs[k] for k in expected_refs)
    run_ok = len(payloads) == len(TASKS) and all(
        entry.get('returncode') == 0
        and len(entry.get('checkpoints', {})) == len(VARIANTS)
        and all(c.get('match') for c in entry.get('checkpoints', {}).values())
        for entry in runs
    )
    queue_leases_released = all(isinstance((entry.get('runner_result') or {}).get('released'), dict) and (entry.get('runner_result') or {}).get('released', {}).get('outcome') == 'done' for entry in runs)
    wave_ok = bool(run_ok and len(seed_mean) == len(VARIANTS) and table is not None and comparison is not None and ref_sha_ok and queue_leases_released)

    qst = QueueStore(QUEUE).status()
    our_tasks_now = [t for t in qst['plan']['tasks'] if t['id'] in TASKS]
    our_leases = [lease for lease in qst['leases'] if lease.get('owner') == OWNER]
    queue_info = {
        'digest': qst['digest'],
        'revision': qst['plan']['revision'],
        'leases': qst['leases'],
        'lease_count': len(qst['leases']),
        'our_leases': our_leases,
        'our_tasks': [{'id': t['id'], 'state': t.get('state'), 'owner': t.get('owner'), 'assignee': t.get('assignee')} for t in our_tasks_now],
        'owner': OWNER,
        'leases_clear_of_owner': len(our_leases) == 0,
        'audit_tail': qst.get('audit', [])[-20:] if isinstance(qst.get('audit'), list) else [],
    }
    receipt_flags = [bool(entry.get('result', {}).get('contract', {}).get('receipt_order_strict') is True) for entry in runs]
    agg = {
        'schema': AGG_SCHEMA,
        'wave': 'MOT17-PROPOSAL-CALIBRATION-MULTISEQ-WAVE-20270102',
        'owner': OWNER,
        'group': GROUP,
        'status': 'done' if wave_ok else 'failed',
        'wave_ok': wave_ok,
        'config': {
            'task_ids': list(TASKS.keys()),
            'resources': {tid: m['resource'] for tid, m in TASKS.items()},
            'seeds': {tid: m['seed'] for tid, m in TASKS.items()},
            'base_remote': BASE,
            'sequences_uploaded': list(SEQUENCES),
            'splits': {'per_sequence': EXPECTED_SPLITS, 'note': 'train/calib merged over 02/04/09/10; MOT17-05-FRCNN completely held out (no train/calib); holdout/test includes 02/04/09/10/05'},
            'normalization_variants': {'native': 'per-sequence own seqinfo imWidth/imHeight; area=(w/imW)*(h/imH); aspect=w/h', 'fixed1920': 'fixed 1920x1080; area=(w*h)/(1920*1080); aspect=w/h'},
            'training': {'model': 'MLP 7->16->8->1 (GELU)', 'loss': 'weighted_bce pos_weight=train_neg/train_pos per variant', 'optimizer': 'AdamW(lr=0.01, weight_decay=1e-4)', 'epochs': 80, 'batch_size': 512, 'seeds': [431, 432], 'paired_seeding_across_variants': True},
            'calibration_protocol': {'temperature': 'NLL grid [0.5,3.0] on merged calib', 'head_threshold': 'F1 grid [0.05,1.0,0.01] on merged calib', 'raw_threshold': 'F1 grid [0.05,1.0,0.01] on merged calib raw detector confidence', 'holdout_used_for_selection': False},
            'reference_sha_checks': reference_sha_checks,
            'expected_reference_shas': expected_refs,
            'reference_sha_match': ref_sha_ok,
        },
        'runs': runs,
        'seed_mean': seed_mean,
        'summary_table': table,
        'comparison_existing_02_only': comparison,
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
            'All temporal splits derive from public MOT17 annotations; raw frames, GT annotations and detector proposal files remain private and were uploaded only to temporary remote GPUHub directories, then deleted.',
            'MOT17-05-FRCNN (640x480, 837 frames) is completely unseen: no train or calib rows and no threshold/temperature selection rows; it is the resolution-domain-shift test.',
            'Single fixed temporal split per sequence; seeds 431/432 vary initialization/shuffling only; no cross-seed positional replacement or repeated-split uncertainty estimates.',
            'Proposal matching is single-frame IoU>=0.5 confidence-greedy one-to-one; duplicate/unmatched detections are FP; results do not establish tracking or association performance.',
            'Calibration head and raw detector threshold are advisory-only and effect-free; no execution path is invoked.',
            'Existing 02-only comparison numbers are quoted from prior local artifacts (SHA-verified) and were not recomputed in this wave; the prior transfer evaluation used seeds 421/422 with fixed1920 normalization and transferred 02-calibrated thresholds.',
            'MOT17-09-FRCNN contains very few negative proposals (24 in the prior transfer evidence), so AUROC estimates are high variance.',
        ],
        'timing': {
            'wall_seconds_total': float(time.perf_counter() - started),
            'started_unix': float(started_unix),
            'finished_unix': float(time.time()),
        },
        'artifact_root': str(ARTIFACT_ROOT),
    }
    agg_path = ARTIFACT_ROOT / 'aggregate.json'
    agg_path.write_text(json.dumps(agg, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')
    summary = {
        'aggregate': str(agg_path),
        'wave_ok': wave_ok,
        'runs': [{
            'task_id': e['task_id'], 'seed': e.get('run_seed', e['seed']), 'returncode': e.get('returncode'),
            'checkpoints': {v: {'file': c['file'], 'bytes': c['bytes'], 'sha256': c['sha256'], 'match': c['match']} for v, c in (e.get('checkpoints') or {}).items()},
            'temperature': e.get('temperature'), 'threshold': e.get('threshold'), 'raw_threshold': e.get('raw_threshold'),
        } for e in runs],
        'summary_table': table,
        'comparison_summary': {
            'summary_counts': (comparison or {}).get('summary_counts'),
            'domain_shift_05': (comparison or {}).get('domain_shift_05'),
            'group_apples_to_apples': (comparison or {}).get('group_apples_to_apples'),
        },
        'queue': {'digest': qst['digest'], 'revision': qst['plan']['revision'], 'lease_count': len(qst['leases']), 'our_leases': len(our_leases), 'leases_clear_of_owner': queue_info['leases_clear_of_owner'], 'our_tasks': queue_info['our_tasks']},
        'reference_sha_checks': reference_sha_checks,
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)


if __name__ == '__main__':
    main()
