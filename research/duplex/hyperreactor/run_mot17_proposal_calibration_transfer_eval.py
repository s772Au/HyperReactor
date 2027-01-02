from __future__ import annotations

import concurrent.futures
import hashlib
import json
import os
import pathlib
import sys
import time

import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = (ROOT.parent / 'resource-queue').resolve()
if str(QUEUE) not in sys.path:
    sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore

PRIVATE = pathlib.Path.home() / '.codex/mot17-private-20270101'
SEQUENCES = ['MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
SEQUENCE_FILES = ['gt.txt', 'det.txt', 'seqinfo.ini']
EXPECTED_SEQINFO = {
    'MOT17-04-FRCNN': {'frame_count': 1050, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-05-FRCNN': {'frame_count': 837, 'imWidth': 640, 'imHeight': 480},
    'MOT17-09-FRCNN': {'frame_count': 525, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-10-FRCNN': {'frame_count': 654, 'imWidth': 1920, 'imHeight': 1080},
}
CFG = json.loads((pathlib.Path.home() / '.hyperreactor/resource-queue/providers.local.json').read_text())
OWNER = 'codex-mot17-proposal-transfer-20270102'
GROUP = 'model-training'
SCRIPT = ROOT / 'mot17_proposal_calibration_transfer_eval.py'
BASE = '/tmp/hr-mot17-proposal-transfer-20270102'
SOURCE_WAVE = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-WAVE-20270102'
SEED_DIRS = {
    '421': SOURCE_WAVE / 'mot17-target-presence-wide-gpuhub-a-20270101',
    '422': SOURCE_WAVE / 'mot17-target-presence-wide-gpuhub-b-20270101',
}
EXPECTED_SEEDS = {
    '421': {'temperature': 1.575, 'threshold': 0.26},
    '422': {'temperature': 1.825, 'threshold': 0.29},
}
RAW_THRESHOLD = 0.19
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'role': 'replica-a', 'original_seed': 421},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'role': 'replica-b', 'original_seed': 422},
}
ARTIFACT_ROOT = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-TRANSFER-WAVE-20270102'
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
REFERENCE_PATH = ARTIFACT_ROOT / 'reference-02.json'
SOURCE_AGGREGATE = SOURCE_WAVE / 'aggregate.json'
SCHEMA = 'hyperreactor.mot17.proposal-calibration-transfer/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-transfer-wave.aggregate/1'
LATENCY_KEYS = ['p50_ms_head_only', 'p95_ms_head_only', 'p99_ms_head_only']
REQUIRED_TOP = ['schema', 'source', 'sequence_list', 'seed_checkpoints', 'evaluation_protocol', 'sequences', 'seed_mean', 'aggregation', 'comparison_02_holdout', 'contract', 'limitations', 'provenance', 'timing', 'device', 'determinism']
REQUIRED_HEAD_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall', 'p50_ms_head_only', 'p95_ms_head_only', 'p99_ms_head_only']
REQUIRED_RAW_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall']
REFERENCE_LABELS = ['precision', 'recall', 'f1', 'accuracy', 'auroc']


def log(message):
    print('[' + time.strftime('%Y-%m-%dT%H:%M:%S') + '] ' + message, flush=True)


def sha256_file(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def _strip_latency(node):
    if isinstance(node, dict):
        for key in LATENCY_KEYS:
            node.pop(key, None)
        for value in node.values():
            _strip_latency(value)
    elif isinstance(node, list):
        for value in node:
            _strip_latency(value)


def deterministic_view(payload):
    view = json.loads(json.dumps(payload))
    for key in ('timing', 'device', 'determinism'):
        view.pop(key, None)
    _strip_latency(view)
    return view


def deterministic_digest(payload):
    canonical = deterministic_view(payload)
    text = json.dumps(canonical, sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    return hashlib.sha256(text.encode('utf-8')).hexdigest()


def task_obj(tid, m):
    return {
        'id': tid,
        'purpose': 'MOT17 proposal calibration head cross-sequence transfer evaluation (04/05/09/10; seeds 421/422; advisory-only)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': 'experiment://mot17-proposal-calibration-transfer/' + tid,
            'owner_label': GROUP,
            'notes': 'cross-sequence transfer eval on MOT17-04/05/09/10 using frozen seeds421/422 checkpoints and 02-calib temperature/threshold; advisory-only, effect-free',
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


def build_reference_02():
    agg = json.loads(SOURCE_AGGREGATE.read_text(encoding='utf-8'))
    head = agg['mean_metrics']
    raw = agg['mean_raw_detector_baseline']
    ref = {
        'source': 'Published MOT17 proposal calibration wave aggregate (seed mean over seeds 421/422)',
        'source_artifact': 'artifacts/MOT17-PROPOSAL-CALIBRATION-WAVE-20270102/aggregate.json',
        'source_artifact_sha256': sha256_file(SOURCE_AGGREGATE),
        'source_scope': 'MOT17-02-FRCNN same-sequence temporal holdout frames 401-600; mean_metrics and mean_raw_detector_baseline',
        'head': {k: float(head[k]) for k in REFERENCE_LABELS},
        'raw_detector_baseline': {k: float(raw[k]) for k in REFERENCE_LABELS},
        'quoted_only': True,
        'note': 'Quoted known 02 holdout means from the prior published wave; not recomputed on target sequences in this transfer wave.',
    }
    REFERENCE_PATH.parent.mkdir(parents=True, exist_ok=True)
    REFERENCE_PATH.write_text(json.dumps(ref, indent=2) + chr(10), encoding='utf-8')
    return ref


def verify_local_result(local, expected_source_hashes, expected_private_hashes):
    errors = []
    json_path = local / 'result.json'
    if not json_path.exists():
        return {'ok': False, 'errors': ['missing result.json']}
    try:
        payload = json.loads(json_path.read_text(encoding='utf-8'))
    except Exception as exc:
        return {'ok': False, 'errors': ['invalid result.json: ' + repr(exc)]}
    if payload.get('schema') != SCHEMA:
        errors.append('unexpected schema: ' + repr(payload.get('schema')))
    if payload.get('sequence_list') != SEQUENCES:
        errors.append('sequence_list mismatch')
    missing_top = [k for k in REQUIRED_TOP if k not in payload]
    if missing_top:
        errors.append('missing top-level keys: ' + ','.join(missing_top))
    seeds = payload.get('seed_checkpoints', {})
    if set(seeds) != {'421', '422'}:
        errors.append('seed_checkpoints keys mismatch: ' + repr(sorted(seeds)))
    for seed, vals in EXPECTED_SEEDS.items():
        info = seeds.get(seed, {})
        for field, expected in (('temperature', vals['temperature']), ('threshold', vals['threshold']), ('raw_threshold', RAW_THRESHOLD)):
            try:
                if abs(float(info.get(field)) - expected) > 1e-9:
                    errors.append(seed + ' ' + field + ' mismatch: ' + repr(info.get(field)))
            except Exception:
                errors.append(seed + ' ' + field + ' missing or invalid')
        if info.get('checkpoint_sha256') != expected_source_hashes[seed]['checkpoint_sha256']:
            errors.append(seed + ' checkpoint sha256 mismatch')
        if info.get('pretrained_result_json_sha256') != expected_source_hashes[seed]['result_json_sha256']:
            errors.append(seed + ' result.json sha256 mismatch')
    seq_list = payload.get('sequences', [])
    by_name = {s.get('sequence'): s for s in seq_list if isinstance(s, dict)}
    if [s.get('sequence') for s in seq_list if isinstance(s, dict)] != SEQUENCES:
        errors.append('sequences order/content mismatch')
    for name in SEQUENCES:
        s = by_name.get(name, {})
        exp = EXPECTED_SEQINFO[name]
        for field in ('imWidth', 'imHeight', 'frame_count'):
            if s.get(field) != exp[field]:
                errors.append(name + ' ' + field + ' mismatch: ' + repr(s.get(field)))
        expected_differs = (exp['imWidth'] != 1920) or (exp['imHeight'] != 1080)
        if s.get('resolution_differs_from_fixed_training_normalization') is not expected_differs:
            errors.append(name + ' resolution_differs flag mismatch')
        prov = s.get('provenance', {})
        for field, filename in (('gt_sha256', 'gt.txt'), ('det_sha256', 'det.txt'), ('seqinfo_sha256', 'seqinfo.ini')):
            if prov.get(field) != expected_private_hashes[name][filename]:
                errors.append(name + ' ' + filename + ' provenance sha256 mismatch')
        seed_blocks = s.get('seeds', {})
        if set(seed_blocks) != {'421', '422'}:
            errors.append(name + ' seed blocks mismatch')
        for seed in ('421', '422'):
            blk = seed_blocks.get(seed, {})
            metrics = blk.get('metrics', {})
            raw = blk.get('raw_detector_baseline', {})
            missing_head = [k for k in REQUIRED_HEAD_METRICS if k not in metrics]
            missing_raw = [k for k in REQUIRED_RAW_METRICS if k not in raw]
            if missing_head:
                errors.append(name + ' ' + seed + ' missing head metrics: ' + ','.join(missing_head))
            if missing_raw:
                errors.append(name + ' ' + seed + ' missing raw metrics: ' + ','.join(missing_raw))
            for label, m in (('metrics', metrics), ('raw_detector_baseline', raw)):
                if not m:
                    continue
                if int(m.get('tp', -1)) + int(m.get('fp', -1)) + int(m.get('fn', -1)) + int(m.get('tn', -1)) != int(m.get('proposal_count', -2)):
                    errors.append(name + ' ' + seed + ' ' + label + ' confusion counts do not sum to proposal_count')
                if int(m.get('tp', -1)) + int(m.get('fn', -1)) != int(m.get('matched_gt', -2)):
                    errors.append(name + ' ' + seed + ' ' + label + ' tp+fn != matched_gt')
            try:
                if abs(float(blk.get('threshold')) - EXPECTED_SEEDS[seed]['threshold']) > 1e-9:
                    errors.append(name + ' ' + seed + ' threshold mismatch')
                if abs(float(metrics.get('threshold')) - EXPECTED_SEEDS[seed]['threshold']) > 1e-9:
                    errors.append(name + ' ' + seed + ' metric threshold mismatch')
                if abs(float(blk.get('temperature')) - EXPECTED_SEEDS[seed]['temperature']) > 1e-9:
                    errors.append(name + ' ' + seed + ' temperature mismatch')
                if abs(float(raw.get('threshold')) - RAW_THRESHOLD) > 1e-9:
                    errors.append(name + ' ' + seed + ' raw threshold mismatch')
            except Exception:
                errors.append(name + ' ' + seed + ' threshold/temperature fields invalid')
        if not isinstance(s.get('seed_mean'), dict):
            errors.append(name + ' missing seed_mean')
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
    agg = payload.get('aggregation', {})
    for key in ('same_resolution_1920x1080', 'all_sequences', 'domain_shift_05_640x480'):
        if key not in agg:
            errors.append('missing aggregation key: ' + key)
    if 'reference' not in payload.get('comparison_02_holdout', {}):
        errors.append('missing comparison_02_holdout reference')
    det_block = payload.get('determinism', {})
    computed = deterministic_digest(payload)
    if det_block.get('canonical_sha256') != computed:
        errors.append('reported determinism.canonical_sha256 does not match recomputed digest')
    if errors:
        return {'ok': False, 'errors': errors[:50], 'error_count': len(errors)}
    return {'ok': True, 'errors': [], 'canonical_sha256': computed, 'result_schema': payload.get('schema')}


def find_differences(a, b, path='', out=None, limit=30):
    if out is None:
        out = []
    if len(out) >= limit:
        return out
    if type(a) is not type(b):
        out.append(path + ': type ' + type(a).__name__ + ' != ' + type(b).__name__)
        return out
    if isinstance(a, dict):
        for key in sorted(set(a) | set(b)):
            if key not in a or key not in b:
                out.append(path + '.' + str(key) + ': missing on one side')
            else:
                find_differences(a[key], b[key], path + '.' + str(key), out, limit)
            if len(out) >= limit:
                break
    elif isinstance(a, list):
        if len(a) != len(b):
            out.append(path + ': length ' + str(len(a)) + ' != ' + str(len(b)))
        for i in range(min(len(a), len(b))):
            find_differences(a[i], b[i], path + '[' + str(i) + ']', out, limit)
            if len(out) >= limit:
                break
    else:
        if a != b:
            out.append(path + ': ' + repr(a) + ' != ' + repr(b))
    return out


def consistency_check(payload_a, payload_b, label_a, label_b):
    if payload_a is None or payload_b is None:
        return {'ok': False, 'errors': ['missing result payload for one or both replicas']}
    digest_a = deterministic_digest(payload_a)
    digest_b = deterministic_digest(payload_b)
    reported_a = payload_a.get('determinism', {}).get('canonical_sha256')
    reported_b = payload_b.get('determinism', {}).get('canonical_sha256')
    view_a = deterministic_view(payload_a)
    view_b = deterministic_view(payload_b)
    deep_equal = view_a == view_b
    differences = [] if deep_equal else find_differences(view_a, view_b)
    ok = (
        deep_equal
        and digest_a == digest_b
        and reported_a == digest_a
        and reported_b == digest_b
        and reported_a == reported_b
    )
    return {
        'ok': ok,
        'deep_equal_after_exclusions': deep_equal,
        'digest': {label_a: digest_a, label_b: digest_b},
        'reported_digest': {label_a: reported_a, label_b: reported_b},
        'reported_digest_matches_recomputed': {'replica_a': reported_a == digest_a, 'replica_b': reported_b == digest_b},
        'differences': differences,
        'excluded_nondeterministic_fields': ['timing', 'device', 'determinism', 'any p50_ms_head_only/p95_ms_head_only/p99_ms_head_only latency fields at any nesting depth'],
        'note': 'Both replicas run the same 4-sequence x 2-seed evaluation on separate GPUHub resources; deterministic_view excludes wall timing, device label and measured head-only latency before deep comparison.',
    }


def run_node(tid, m, expected_source_hashes, expected_private_hashes):
    st = QueueStore(QUEUE)
    tasks = {x['id']: x for x in st.status()['plan']['tasks']}
    if tid not in tasks:
        st.enqueue(task_obj(tid, m), OWNER)
        log(tid + ': enqueued')
    elif tasks[tid]['state'] in TERMINAL_STATES:
        st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for proposal calibration transfer eval seeds 421/422 on 4 target sequences')
        log(tid + ': requeued terminal task (was ' + str(tasks[tid]['state']) + ')')
    else:
        log(tid + ': existing task state=' + str(tasks[tid]['state']) + ' (not requeued)')
    while True:
        try:
            claim = st.claim_next(OWNER, GROUP, task_id=tid, lease_us=LEASE_US)
            break
        except Exception as exc:
            if 'capacity is occupied' not in str(exc):
                raise
            log(tid + ': capacity occupied, sleeping 15.0s before retry')
            time.sleep(15.0)
    log(tid + ': claimed on ' + str(claim['resource_id']) + ' (fence_epoch=' + str(claim['fence_epoch']) + ', lease_expires_at_us=' + str(claim['lease_expires_at_us']) + ')')
    remote = BASE + '/' + tid
    local = ARTIFACT_ROOT / tid
    local.mkdir(parents=True, exist_ok=True)
    try:
        (local / 'result.json').unlink()
    except FileNotFoundError:
        pass
    rr = {
        'task_id': tid,
        'resource': m['resource'],
        'role': m['role'],
        'original_seed': m['original_seed'],
        'owner': OWNER,
        'group': GROUP,
        'lease': {'fence_epoch': claim['fence_epoch'], 'lease_expires_at_us': claim['lease_expires_at_us']},
    }
    outcome = 'failed'
    detail = 'not completed'
    client = None
    try:
        client = connect(m['resource'])
        seq_dirs = ' '.join(remote + '/sequences/' + name for name in SEQUENCES)
        client.exec_command('rm -rf ' + remote + ' && mkdir -p ' + remote + '/scripts ' + remote + '/checkpoints/seed421 ' + remote + '/checkpoints/seed422 ' + seq_dirs + ' ' + remote + '/reference ' + remote + '/out')[1].read()
        sftp = client.open_sftp()
        uploaded = {}
        script_rel = 'scripts/mot17_proposal_calibration_transfer_eval.py'
        put(sftp, SCRIPT, remote + '/' + script_rel)
        uploaded[script_rel] = sftp.stat(remote + '/' + script_rel).st_size
        for seed in ('421', '422'):
            for filename in ('result.pt', 'result.json'):
                rel = 'checkpoints/seed' + seed + '/' + filename
                put(sftp, SEED_DIRS[seed] / filename, remote + '/' + rel)
                uploaded[rel] = sftp.stat(remote + '/' + rel).st_size
        for name in SEQUENCES:
            for filename in SEQUENCE_FILES:
                rel = 'sequences/' + name + '/' + filename
                put(sftp, PRIVATE / 'sequences' / name / filename, remote + '/' + rel)
                uploaded[rel] = sftp.stat(remote + '/' + rel).st_size
        put(sftp, REFERENCE_PATH, remote + '/reference/reference-02.json')
        uploaded['reference/reference-02.json'] = sftp.stat(remote + '/reference/reference-02.json').st_size
        sftp.close()
        rr['uploaded_bytes'] = uploaded
        cmd = (
            'cd ' + remote + ' && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 '
            'python3 -u scripts/mot17_proposal_calibration_transfer_eval.py '
            '--checkpoint-dir checkpoints --sequences sequences '
            '--reference-02 reference/reference-02.json --out out/result.json --device cuda:0'
        )
        rr['command'] = cmd
        _, out_stream, err_stream = client.exec_command(cmd)
        stdout = out_stream.read().decode('utf-8', 'replace')
        stderr = err_stream.read().decode('utf-8', 'replace')
        code = out_stream.channel.recv_exit_status()
        rr['returncode'] = code
        rr['stdout_tail'] = stdout[-6000:]
        rr['stderr_tail'] = stderr[-6000:]
        sftp = client.open_sftp()
        try:
            sftp.get(remote + '/out/result.json', str(local / 'result.json'))
        except IOError:
            rr.setdefault('missing', []).append('result.json')
        try:
            rr['remote_out_listing'] = client.exec_command('ls -la ' + remote + '/out')[1].read().decode('utf-8', 'replace')[-1200:]
        except Exception:
            pass
        sftp.close()
        verification = verify_local_result(local, expected_source_hashes, expected_private_hashes)
        rr['verification'] = verification
        if code == 0 and verification['ok']:
            outcome = 'done'
            detail = 'returncode=0; canonical_sha256=' + verification['canonical_sha256']
            rr['result_sha256'] = sha256_file(local / 'result.json')
        else:
            outcome = 'failed'
            detail = 'returncode=' + str(code) + '; verification_errors=' + '; '.join(verification.get('errors', []))[:300]
    except Exception as exc:
        rr['exception'] = repr(exc)
        outcome = 'failed'
        detail = repr(exc)[:400]
    finally:
        if client is not None:
            try:
                cleaned = client.exec_command('rm -rf ' + remote + ' && test ! -e ' + remote + ' && echo REMOTE_CLEANED')[1].read().decode('utf-8', 'replace').strip()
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
            log(tid + ': released outcome=' + outcome)
        except Exception as exc:
            rr['release_error'] = repr(exc)
            log(tid + ': release failed: ' + repr(exc))
        (local / 'runner_result.json').write_text(json.dumps(rr, indent=2) + chr(10), encoding='utf-8')
    return rr


def safe_run(tid, m, expected_source_hashes, expected_private_hashes):
    try:
        return run_node(tid, m, expected_source_hashes, expected_private_hashes)
    except Exception as exc:
        log(tid + ': runner exception ' + repr(exc))
        return {'task_id': tid, 'resource': m['resource'], 'role': m['role'], 'original_seed': m['original_seed'], 'returncode': -1, 'error': repr(exc)}


def pick_metrics(metrics):
    keys = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall']
    return {k: metrics[k] for k in keys}


def built_aggregate(payloads, res):
    key_metrics = None
    canonical = payloads.get('replica-a') or payloads.get('replica-b')
    if canonical is not None:
        seq_summary = {}
        for seq in canonical['sequences']:
            seq_summary[seq['sequence']] = {
                'imWidth': seq['imWidth'],
                'imHeight': seq['imHeight'],
                'frame_count': seq['frame_count'],
                'resolution_differs_from_fixed_training_normalization': seq['resolution_differs_from_fixed_training_normalization'],
                'head_seed_mean': pick_metrics(seq['seed_mean']['metrics']),
                'raw_seed_mean': pick_metrics(seq['seed_mean']['raw_detector_baseline']),
                'head_per_seed': {seed: pick_metrics(blk['metrics']) for seed, blk in seq['seeds'].items()},
                'raw_per_seed': {seed: pick_metrics(blk['raw_detector_baseline']) for seed, blk in seq['seeds'].items()},
            }
        agg = canonical['aggregation']
        key_metrics = {
            'sequences': seq_summary,
            'same_resolution_1920x1080': {
                'head_seed_mean_macro': pick_metrics(agg['same_resolution_1920x1080']['seed_mean']['metrics']['macro']),
                'head_seed_mean_pooled': pick_metrics(agg['same_resolution_1920x1080']['seed_mean']['metrics']['pooled']),
                'raw_seed_mean_macro': pick_metrics(agg['same_resolution_1920x1080']['seed_mean']['raw_detector_baseline']['macro']),
                'raw_seed_mean_pooled': pick_metrics(agg['same_resolution_1920x1080']['seed_mean']['raw_detector_baseline']['pooled']),
            },
            'all_sequences': {
                'head_seed_mean_macro': pick_metrics(agg['all_sequences']['seed_mean']['metrics']['macro']),
                'head_seed_mean_pooled': pick_metrics(agg['all_sequences']['seed_mean']['metrics']['pooled']),
                'raw_seed_mean_macro': pick_metrics(agg['all_sequences']['seed_mean']['raw_detector_baseline']['macro']),
                'raw_seed_mean_pooled': pick_metrics(agg['all_sequences']['seed_mean']['raw_detector_baseline']['pooled']),
            },
            'domain_shift_05_640x480': {
                'head_seed_mean': pick_metrics(agg['domain_shift_05_640x480']['seed_mean']['metrics']),
                'raw_seed_mean': pick_metrics(agg['domain_shift_05_640x480']['seed_mean']['raw_detector_baseline']),
                'delta_head_minus_raw_seed_mean': agg['domain_shift_05_640x480']['delta_head_minus_raw_seed_mean'],
                'delta_vs_same_resolution_seed_mean': agg['domain_shift_05_640x480']['delta_vs_same_resolution_seed_mean'],
            },
        }
    return key_metrics


def main():
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    for path, label in ((SCRIPT, 'eval script'), (SOURCE_AGGREGATE, '02 aggregate')):
        if not path.exists():
            raise FileNotFoundError(label + ' not found: ' + str(path))
    for seed, seed_dir in SEED_DIRS.items():
        for filename in ('result.pt', 'result.json'):
            if not (seed_dir / filename).exists():
                raise FileNotFoundError('seed ' + seed + ' missing ' + filename + ': ' + str(seed_dir / filename))
    for name in SEQUENCES:
        for filename in SEQUENCE_FILES:
            if not (PRIVATE / 'sequences' / name / filename).exists():
                raise FileNotFoundError('private sequence file missing: ' + name + '/' + filename)
    expected_source_hashes = {seed: {
        'checkpoint_sha256': sha256_file(seed_dir / 'result.pt'),
        'result_json_sha256': sha256_file(seed_dir / 'result.json'),
    } for seed, seed_dir in SEED_DIRS.items()}
    expected_private_hashes = {name: {filename: sha256_file(PRIVATE / 'sequences' / name / filename) for filename in SEQUENCE_FILES} for name in SEQUENCES}
    reference = build_reference_02()
    wave_started = time.perf_counter()
    started_unix = time.time()
    log('starting transfer wave owner=' + OWNER + ' tasks=' + str(list(TASKS)) + ' base=' + BASE)
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        futures = [pool.submit(safe_run, tid, m, expected_source_hashes, expected_private_hashes) for tid, m in TASKS.items()]
        res = [fut.result() for fut in futures]
    payloads = {}
    runs = []
    for x in res:
        tid = x['task_id']
        m = TASKS[tid]
        local = ARTIFACT_ROOT / tid
        result_path = local / 'result.json'
        entry = {'task_id': tid, 'resource': m['resource'], 'role': m['role'], 'original_seed': m['original_seed'], 'result_path': str(result_path)}
        if result_path.exists():
            try:
                payload = json.loads(result_path.read_text(encoding='utf-8'))
                payloads[m['role']] = payload
                entry.update({'result_sha256': sha256_file(result_path), 'result': payload})
            except Exception as exc:
                entry['error'] = repr(exc)
        else:
            entry['error'] = 'result.json missing'
        runs.append(entry)
    consistency = consistency_check(payloads.get('replica-a'), payloads.get('replica-b'), 'replica-a', 'replica-b')
    qst = QueueStore(QUEUE).status()
    tasks_by_id = {t['id']: t for t in qst['plan']['tasks']}
    our_leases = [lease for lease in qst['leases'] if lease.get('owner') == OWNER]
    our_tasks = []
    for tid in TASKS:
        t = tasks_by_id.get(tid, {})
        our_tasks.append({'id': tid, 'state': t.get('state'), 'owner': t.get('owner'), 'detail': t.get('detail')})
    queue_info = {
        'digest': qst['digest'],
        'revision': qst['plan']['revision'],
        'leases': qst['leases'],
        'our_leases': our_leases,
        'our_tasks': our_tasks,
        'owner': OWNER,
        'leases_clear_of_owner': len(our_leases) == 0,
        'audit': qst['audit'],
    }
    key_metrics = built_aggregate(payloads, res)
    run_ok = all(x.get('returncode') == 0 and x.get('verification', {}).get('ok') is True for x in res)
    contract_ok = all(r.get('result', {}).get('contract', {}).get('receipt_order_strict') is True for r in runs) and len(runs) == len(TASKS)
    wave_ok = run_ok and consistency.get('ok') is True and contract_ok and len(our_leases) == 0 and key_metrics is not None
    status = 'done' if wave_ok else 'failed'
    wave_seconds = float(time.perf_counter() - wave_started)
    agg = {
        'schema': AGG_SCHEMA,
        'wave': 'MOT17-PROPOSAL-CALIBRATION-TRANSFER-WAVE-20270102',
        'owner': OWNER,
        'group': GROUP,
        'status': status,
        'wave_ok': bool(wave_ok),
        'config': {
            'task_ids': list(TASKS),
            'resources': {tid: m['resource'] for tid, m in TASKS.items()},
            'sequence_list': SEQUENCES,
            'seeds': ['421', '422'],
            'seed_checkpoints': {seed: {
                'source_dir': str(SEED_DIRS[seed]),
                'checkpoint_sha256': expected_source_hashes[seed]['checkpoint_sha256'],
                'result_json_sha256': expected_source_hashes[seed]['result_json_sha256'],
            } for seed in ('421', '422')},
            'baseline_transfer': {'temperature': {s: v['temperature'] for s, v in EXPECTED_SEEDS.items()}, 'threshold': {s: v['threshold'] for s, v in EXPECTED_SEEDS.items()}, 'raw_threshold': RAW_THRESHOLD, 'source': 'MOT17-02-FRCNN calib (prior wave, not re-selected on target sequences)'},
            'remote_base': BASE,
            'reference_02': reference,
            'evaluation_protocol': 'Both GPUHub replicas upload the same 2 seed checkpoints and 4 target sequence gt/det/seqinfo and run the same full evaluation script; each writes result.json; deterministic payloads are compared across replicas.',
        },
        'runs': runs,
        'runner_results': res,
        'consistency_check': consistency,
        'key_metrics': key_metrics,
        'queue': queue_info,
        'contract': {
            'execution_authorized': False,
            'effect_invoked': False,
            'effect_free': True,
            'receipt_order_strict': bool(contract_ok),
            'advisory_only': True,
            'statuses': ['suggestion', 'defer', 'abstain'],
        },
        'limitations': [
            'Features are normalized with the fixed 1920x1080 image size from the published training script; MOT17-05-FRCNN is natively 640x480 and is therefore a resolution-domain-shift evaluation.',
            'Temperature and both head thresholds (seed-specific) and raw detector threshold are transferred from the MOT17-02-FRCNN calib split; no target-sequence threshold or temperature re-selection is performed.',
            'Proposal matching is single-frame IoU>=0.5 confidence-greedy one-to-one GT assignment; duplicate/unmatched detections are FP. No tracking or association conclusion is drawn.',
            'The calibration head is advisory-only and effect-free; no execution path is invoked and no execution permission is granted.',
            'Raw frames, GT annotations and detector proposal files remain private; only hashes, counts and aggregate metrics are written locally and published to this artifact root.',
            'MOT17-02 holdout values are quoted from the prior published wave for comparison only.',
        ],
        'timing': {'wall_seconds_total': wave_seconds, 'started_unix': float(started_unix), 'finished_unix': float(time.time())},
        'artifact_root': str(ARTIFACT_ROOT),
    }
    agg_path = ARTIFACT_ROOT / 'aggregate.json'
    agg_path.write_text(json.dumps(agg, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')
    summary = {
        'aggregate': str(agg_path),
        'status': status,
        'wave_ok': bool(wave_ok),
        'consistency': {k: consistency.get(k) for k in ('ok', 'deep_equal_after_exclusions', 'digest', 'reported_digest', 'differences')},
        'runs': [{'task_id': x['task_id'], 'resource': x['resource'], 'returncode': x.get('returncode'), 'verification_ok': x.get('verification', {}).get('ok'), 'remote_cleanup': x.get('remote_cleanup'), 'released': x.get('released', {}).get('outcome'), 'result_sha256': next((r.get('result_sha256') for r in runs if r['task_id'] == x['task_id']), None)} for x in res],
        'key_metrics': key_metrics,
        'queue': {'digest': qst['digest'], 'revision': qst['plan']['revision'], 'leases_total': len(qst['leases']), 'our_leases': len(our_leases), 'our_tasks': our_tasks, 'leases_clear_of_owner': len(our_leases) == 0},
        'timing': {'wall_seconds_total': wave_seconds},
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)


if __name__ == '__main__':
    main()
