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
SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN', 'MOT17-05-FRCNN']
SEEN_HOLDOUT = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
UNSEEN = ['MOT17-05-FRCNN']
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
OWNER = 'codex-mot17-multiseq3-20270102'
GROUP = 'model-training'
SCRIPT = ROOT / 'mot17_proposal_calibration_multiseq_large_seeds435.py'
BASE = '/tmp/hr-mot17-multiseq3-20270102'
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'seed': 435},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'seed': 436},
}
ARTIFACT_ROOT = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-WAVE-20270102'
WAVE = 'MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-WAVE-20270102'
PREV_WAVE = 'MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102'
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-capacity/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-capacity.aggregate/1'
VARIANTS = ['large_macro']
REQUIRED_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall']
REQUIRED_GROUPS = ['seen_seq_holdouts', 'unseen_05', 'all']
ALL_GROUPS = ['seen_seq_holdouts', 'unseen_05', 'all', 'prior_transfer_scope_04_05_09_10', 'prior_same_resolution_04_09_10']
THRESHOLD_RULE = 'macro_f1_calib_4seq'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
EXPECTED_ARCH = {
    'large_macro': {'description': 'MLP 7->64->32->1', 'hidden_sizes': [64, 32], 'layers': ['Linear(7,64)', 'GELU', 'Linear(64,32)', 'GELU', 'Linear(32,1)'], 'parameter_count': 2625},
}
PREV_MULTISEQ2_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102/aggregate.json'
PREV_MULTISEQ2_AGG_SHA = '60cffef43ec7300ce9b72d733a797b4cb21e257e13f31463207663c804b4bc77'
PREV_SEEDS = [433, 434]
NEW_SEEDS = [435, 436]
SEED_KEYS = ['433', '434', '435', '436']
QUEUE_LOCK = threading.Lock()


def task_obj(tid, m):
    return {
        'id': tid,
        'purpose': 'MOT17 multi-sequence detector-proposal calibration large_macro seed replication (seeds 435/436; 7->64->32->1 MLP; macro-F1 threshold rule; fixed1920)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration-multiseq3/{tid}',
            'owner_label': GROUP,
            'notes': 'large_macro only (64,32) fixed1920 seed replication 435/436; macro-F1 thresholds on 4 calib seqs; pooled control recorded; MOT17-05 fully held out; advisory-only, effect-free',
        },
        'checkpoint': None,
    }


def log(message):
    print(f'[{time.strftime("%Y-%m-%dT%H:%M:%S")}] {message}', flush=True)


def sha256_file(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def task_obj(tid, m):
    return {
        'id': tid,
        'purpose': 'MOT17 multi-sequence detector-proposal calibration head capacity/threshold comparison (seeds 433/434; small vs large MLP; macro-F1 threshold rule; fixed1920)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration-multiseq2/{tid}',
            'owner_label': GROUP,
            'notes': 'multi-seq fixed1920; small(16,8) vs large(64,32) MLP; macro-F1 thresholds on 4 calib seqs; pooled control recorded; MOT17-05 fully held out; advisory-only, effect-free',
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
    ckpt_path = local / 'result_large_macro.pt'
    if not result_path.exists():
        errors.append('missing result.json')
    if not ckpt_path.exists():
        errors.append('missing result_large_macro.pt')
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
        errors.append(f"variants mismatch: payload={payload.get('variants')!r}")
    if payload.get('wave') != WAVE:
        errors.append(f"wave mismatch: payload={payload.get('wave')!r}")
    if payload.get('replication_of', {}).get('previous_aggregate_sha256') != PREV_MULTISEQ2_AGG_SHA:
        errors.append('replication_of previous sha mismatch')
    if payload.get('normalization') != 'fixed1920':
        errors.append(f"normalization mismatch: {payload.get('normalization')!r}")
    if payload.get('normalization_description', {}).get('variant') != 'fixed1920':
        errors.append('normalization_description.variant is not fixed1920')
    if payload.get('threshold_rule', {}).get('name') != THRESHOLD_RULE:
        errors.append(f"threshold_rule mismatch: {payload.get('threshold_rule', {}).get('name')!r}")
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
    for key in ('source', 'splits', 'normalization', 'proposal_matching', 'architecture', 'training', 'calibration_selection', 'limitations', 'provenance', 'timing', 'device'):
        if key not in payload:
            errors.append(f'missing top-level {key}')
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
    if payload.get('provenance', {}).get('reference_artifact_sha256', {}).get('previous_multiseq_capacity_aggregate') != PREV_MULTISEQ2_AGG_SHA:
        errors.append('provenance previous_multiseq_capacity_aggregate sha mismatch')
    refs = payload.get('comparison_references', {})
    if refs.get('quoted') is not True:
        errors.append('comparison_references.quoted is not True')
    prev_ref = refs.get('previous_multiseq_capacity_large_seeds433_434', {})
    if prev_ref.get('quoted') is not True:
        errors.append('previous_multiseq_capacity_large_seeds433_434.quoted is not True')
    if prev_ref.get('threshold_rule') != THRESHOLD_RULE:
        errors.append('previous_multiseq_capacity_large_seeds433_434.threshold_rule mismatch')
    if prev_ref.get('source_artifact', {}).get('sha256') != PREV_MULTISEQ2_AGG_SHA:
        errors.append('previous_multiseq_capacity_large_seeds433_434 source sha mismatch')
    if set(prev_ref.get('per_seed', {}).keys()) != {'433', '434'}:
        errors.append(f"previous quoted per_seed keys mismatch: {sorted(prev_ref.get('per_seed', {}).keys())}")
    if set(prev_ref.get('per_sequence_seed_mean', {}).keys()) != set(SEQUENCES):
        errors.append('previous quoted per_sequence_seed_mean missing sequences')
    for ps in prev_ref.get('per_seed', {}).values():
        if set(ps.get('per_sequence', {}).keys()) != set(SEQUENCES):
            errors.append('previous quoted per-seed per_sequence missing sequences')
    if prev_ref.get('previous_gate', {}).get('status') != 'advisory_candidate':
        errors.append(f"previous quoted gate status unexpected: {prev_ref.get('previous_gate', {}).get('status')!r}")
    arch_top = payload.get('architecture', {})
    if not isinstance(arch_top.get('large_macro'), dict):
        errors.append('top-level architecture missing large_macro')
    if set(arch_top.keys()) != set(VARIANTS):
        errors.append(f"unexpected architecture variants: {sorted(arch_top.keys())}")
    detail = payload.get('variants_detail', {}).get('large_macro')
    if not isinstance(detail, dict):
        return {'ok': False, 'errors': errors + ['variants_detail.large_macro missing']}
    arch = detail.get('architecture', {})
    for key, expected in EXPECTED_ARCH['large_macro'].items():
        if arch.get(key) != expected:
            errors.append(f'large_macro: architecture {key} mismatch: {arch.get(key)!r}')
    if arch_top.get('large_macro') != arch:
        errors.append('large_macro: top-level architecture differs from variant detail')
    ck = detail.get('checkpoint', {})
    local_bytes = ckpt_path.stat().st_size
    local_sha = sha256_file(ckpt_path)
    json_sha = payload.get('checkpoint_sha256', {}).get('large_macro')
    det_sha = ck.get('sha256')
    det_bytes = ck.get('bytes')
    match = bool(local_sha) and local_sha == json_sha == det_sha
    if not match:
        errors.append(f'large_macro: checkpoint sha mismatch local={local_sha} json={json_sha} detail={det_sha}')
    if local_bytes != det_bytes or local_bytes != payload.get('checkpoint_bytes', {}).get('large_macro'):
        errors.append(f'large_macro: checkpoint bytes mismatch local={local_bytes} detail={det_bytes} json={payload.get("checkpoint_bytes", {}).get("large_macro")}')
    if ck.get('file') != 'result_large_macro.pt':
        errors.append(f"large_macro: unexpected checkpoint file field {ck.get('file')!r}")
    if ck.get('seed') != seed:
        errors.append(f"large_macro: checkpoint seed mismatch {ck.get('seed')!r}")
    if ck.get('feature_names') != FEATURE_NAMES:
        errors.append('large_macro: checkpoint feature_names mismatch')
    if ck.get('architecture') != arch:
        errors.append('large_macro: checkpoint architecture differs from detail')
    if ck.get('normalization', {}).get('variant') != 'fixed1920' or detail.get('normalization', {}).get('variant') != 'fixed1920':
        errors.append('large_macro: checkpoint normalization is not fixed1920')
    if ck.get('threshold_rule') != THRESHOLD_RULE:
        errors.append('large_macro: checkpoint threshold_rule mismatch')
    for key in ('temperature', 'threshold', 'raw_threshold'):
        if set(payload.get(key, {}).keys()) != set(VARIANTS):
            errors.append(f'top-level {key} keys mismatch')
        if payload.get(key, {}).get('large_macro') != detail.get(key):
            errors.append(f'top-level {key} alias differs from variant detail')
    temp = payload.get('temperature', {}).get('large_macro')
    thr = payload.get('threshold', {}).get('large_macro')
    raw_thr = payload.get('raw_threshold', {}).get('large_macro')
    sel = detail.get('calibration_selection', {})
    if payload.get('calibration_selection', {}).get('large_macro') != sel:
        errors.append('top-level calibration_selection differs from variant detail')
    if sel.get('holdout_used_for_selection') is not False:
        errors.append('large_macro: holdout_used_for_selection is not False')
    if sel.get('threshold_rule') != THRESHOLD_RULE:
        errors.append('large_macro: calibration threshold_rule mismatch')
    if sel.get('temperature', {}).get('selected') != temp:
        errors.append('large_macro: temperature alias mismatch')
    head_sel = sel.get('head_threshold', {})
    raw_sel = sel.get('raw_detector_threshold', {})
    if head_sel.get('rule') != THRESHOLD_RULE:
        errors.append('large_macro: head threshold rule mismatch')
    if head_sel.get('selected') != thr:
        errors.append('large_macro: threshold alias mismatch')
    if raw_sel.get('rule') != THRESHOLD_RULE:
        errors.append('large_macro: raw threshold rule mismatch')
    if raw_sel.get('selected') != raw_thr:
        errors.append('large_macro: raw_threshold alias mismatch')
    for key in ('macro_calib', 'pooled_calib_at_selected_threshold'):
        if not isinstance(head_sel.get(key), dict):
            errors.append(f'large_macro: head_threshold.{key} missing')
        if not isinstance(raw_sel.get(key), dict):
            errors.append(f'large_macro: raw_detector_threshold.{key} missing')
    pooled_ctrl = sel.get('pooled_f1_threshold_control', {})
    pooled_head = pooled_ctrl.get('head_threshold', {}).get('selected')
    pooled_raw = pooled_ctrl.get('raw_detector_threshold', {}).get('selected')
    if not isinstance(pooled_head, (int, float)) or isinstance(pooled_head, bool) or not (0.05 <= float(pooled_head) <= 1.0):
        errors.append(f'large_macro: pooled head threshold invalid {pooled_head!r}')
    if not isinstance(pooled_raw, (int, float)) or isinstance(pooled_raw, bool) or not (0.05 <= float(pooled_raw) <= 1.0):
        errors.append(f'large_macro: pooled raw threshold invalid {pooled_raw!r}')
    if detail.get('pooled_f1_threshold_control') != {'head_threshold': pooled_head, 'raw_detector_threshold': pooled_raw}:
        errors.append('large_macro: variant pooled_f1_threshold_control mismatch')
    if payload.get('pooled_f1_threshold_control', {}).get('large_macro') != detail.get('pooled_f1_threshold_control'):
        errors.append('large_macro: top-level pooled_f1_threshold_control mismatch')
    if detail.get('temperature') != temp or detail.get('threshold') != thr or detail.get('raw_threshold') != raw_thr:
        errors.append('large_macro: variant temperature/threshold mismatch')
    if ck.get('temperature') != temp or ck.get('threshold') != thr or ck.get('raw_threshold') != raw_thr:
        errors.append('large_macro: checkpoint temperature/threshold metadata mismatch')
    if ck.get('pooled_f1_head_threshold') != pooled_head or ck.get('pooled_f1_raw_threshold') != pooled_raw:
        errors.append('large_macro: checkpoint pooled threshold metadata mismatch')
    if not (temp and 0.5 <= float(temp) <= 3.0):
        errors.append(f'large_macro: temperature out of grid {temp!r}')
    if not (thr and 0.05 <= float(thr) <= 1.0):
        errors.append(f'large_macro: threshold out of grid {thr!r}')
    if not (raw_thr and 0.05 <= float(raw_thr) <= 1.0):
        errors.append(f'large_macro: raw threshold out of grid {raw_thr!r}')
    metrics = detail.get('metrics', {})
    per_seq = metrics.get('per_sequence', {})
    for seq in SEQUENCES:
        ent = per_seq.get(seq, {})
        for branch in ('head', 'raw_detector_baseline'):
            bm = ent.get(branch, {})
            miss = [k for k in REQUIRED_METRICS if k not in bm]
            if miss:
                errors.append(f'large_macro/{seq}/{branch} missing metrics: ' + ','.join(miss))
        if 'head_auroc_threshold_independent' not in ent:
            errors.append(f'large_macro/{seq}: missing head_auroc_threshold_independent')
        elif ent.get('head', {}).get('auroc') != ent.get('head_auroc_threshold_independent'):
            errors.append(f'large_macro/{seq}: head AUROC vs threshold-independent mismatch')
        if 'raw_auroc_threshold_independent' not in ent:
            errors.append(f'large_macro/{seq}: missing raw_auroc_threshold_independent')
        elif ent.get('raw_detector_baseline', {}).get('auroc') != ent.get('raw_auroc_threshold_independent'):
            errors.append(f'large_macro/{seq}: raw AUROC vs threshold-independent mismatch')
        if ent.get('head', {}).get('threshold') != thr:
            errors.append(f'large_macro/{seq}: head metric threshold differs from selected threshold')
        if ent.get('raw_detector_baseline', {}).get('threshold') != raw_thr:
            errors.append(f'large_macro/{seq}: raw metric threshold differs from selected raw threshold')
        for ctrl_key, expected_thr in (('head_pooled_threshold_control', pooled_head), ('raw_pooled_threshold_control', pooled_raw)):
            ctrl = ent.get(ctrl_key, {})
            miss = [k for k in REQUIRED_METRICS if k not in ctrl]
            if miss:
                errors.append(f'large_macro/{seq}/{ctrl_key} missing metrics: ' + ','.join(miss))
            if ctrl.get('threshold') != expected_thr:
                errors.append(f'large_macro/{seq}/{ctrl_key} threshold mismatch')
    agg = metrics.get('aggregation', {})
    for grp in REQUIRED_GROUPS:
        gent = agg.get(grp, {})
        for aggname in ('pooled', 'macro'):
            for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                if not isinstance(gent.get(aggname, {}).get(branch), dict):
                    errors.append(f'large_macro/{grp}/{aggname}/{branch} missing')
        ctrl_g = gent.get('pooled_threshold_control', {})
        if ctrl_g.get('thresholds', {}).get('head_threshold') != pooled_head:
            errors.append(f'large_macro/{grp}: control head threshold mismatch')
        if ctrl_g.get('thresholds', {}).get('raw_detector_threshold') != pooled_raw:
            errors.append(f'large_macro/{grp}: control raw threshold mismatch')
        for aggname in ('pooled', 'macro'):
            for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                if not isinstance(ctrl_g.get(aggname, {}).get(branch), dict):
                    errors.append(f'large_macro/{grp}/pooled_threshold_control/{aggname}/{branch} missing')
    controls = metrics.get('pooled_threshold_control', {})
    if controls.get('thresholds', {}).get('head_threshold') != pooled_head or controls.get('thresholds', {}).get('raw_detector_threshold') != pooled_raw:
        errors.append('large_macro: metrics.pooled_threshold_control thresholds mismatch')
    for grp in REQUIRED_GROUPS:
        if not isinstance(controls.get('aggregation', {}).get(grp), dict):
            errors.append(f'large_macro: metrics.pooled_threshold_control aggregation missing {grp}')
    alias_pm = payload.get('per_sequence_metrics', {}).get('large_macro', {})
    if set(alias_pm.keys()) != set(SEQUENCES):
        errors.append('per_sequence_metrics.large_macro sequence mismatch')
    for seq in SEQUENCES:
        for branch in ('head', 'raw_detector_baseline'):
            a = alias_pm.get(seq, {}).get(branch, {})
            b = per_seq.get(seq, {}).get(branch, {})
            if a != b:
                errors.append(f'large_macro/{seq}/{branch}: per_sequence_metrics alias differs from variants_detail')
    if set(payload.get('aggregation', {}).get('large_macro', {}).keys()) != set(agg.keys()):
        errors.append('top-level aggregation differs from variant detail')
    ckpt_verify = {
        'large_macro': {'local': local_sha, 'json': json_sha, 'detail': det_sha, 'match': match,
                        'bytes_local': local_bytes, 'bytes_json': det_bytes},
    }
    return {
        'ok': not errors, 'errors': errors, 'checkpoint_sha256': ckpt_verify,
        'temperature': payload.get('temperature'), 'threshold': payload.get('threshold'),
        'raw_threshold': payload.get('raw_threshold'),
        'pooled_f1_threshold_control': payload.get('pooled_f1_threshold_control'),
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
            st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for multiseq3 large_macro seed replication 435/436')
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
        upload_plan = [('scripts/mot17_proposal_calibration_multiseq_large_seeds435.py', SCRIPT)]
        put(sftp, SCRIPT, remote + '/scripts/mot17_proposal_calibration_multiseq_large_seeds435.py')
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
            f'python3 -u scripts/mot17_proposal_calibration_multiseq_large_seeds435.py '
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
        remote_out_names = ['result.json', 'result_large_macro.pt']
        remote_out_shas = {}
        for name in remote_out_names:
            try:
                rsha = remote_sha256(client, [remote + '/out/' + name])
                remote_out_shas[name] = rsha.get(remote + '/out/' + name)
            except Exception as exc:
                rr.setdefault('remote_hash_errors', []).append(f'{name}: {exc!r}')
        sftp = client.open_sftp()
        downloads = [('result.json', 'result.json')]
        for v in VARIANTS:
            downloads.append((f'result_{v}.pt', f'result_{v}.pt'))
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
        if not all(v in p.get('aggregation', {}) and v in p.get('per_sequence_metrics', {}) and v in p.get('variants_detail', {}) for p in payloads):
            continue
        per_seq = {}
        for seq in SEQUENCES:
            heads = [p['per_sequence_metrics'][v][seq]['head'] for p in payloads]
            raws = [p['per_sequence_metrics'][v][seq]['raw_detector_baseline'] for p in payloads]
            ctrl_heads = {str(p['seed']): p['variants_detail'][v]['metrics']['per_sequence'][seq]['head_pooled_threshold_control'] for p in payloads}
            ctrl_raws = {str(p['seed']): p['variants_detail'][v]['metrics']['per_sequence'][seq]['raw_pooled_threshold_control'] for p in payloads}
            ent = {
                'head': mean_dicts(heads),
                'head_auroc_threshold_independent': float(sum(float(p['per_sequence_metrics'][v][seq]['head_auroc_threshold_independent']) for p in payloads) / len(payloads)),
                'raw_detector_baseline': mean_dicts(raws),
                'raw_auroc_threshold_independent': float(sum(float(p['per_sequence_metrics'][v][seq]['raw_auroc_threshold_independent']) for p in payloads) / len(payloads)),
                'head_per_seed': {str(p['seed']): p['per_sequence_metrics'][v][seq]['head'] for p in payloads},
                'raw_detector_baseline_per_seed': {str(p['seed']): p['per_sequence_metrics'][v][seq]['raw_detector_baseline'] for p in payloads},
                'head_pooled_threshold_control_per_seed': ctrl_heads,
                'raw_pooled_threshold_control_per_seed': ctrl_raws,
            }
            ent['head_pooled_threshold_control'] = mean_dicts(list(ctrl_heads.values()))
            ent['raw_pooled_threshold_control'] = mean_dicts(list(ctrl_raws.values()))
            ent['delta_head_minus_raw'] = {k: float(ent['head'][k]) - float(ent['raw_detector_baseline'][k]) for k in ent['head'] if k in ent['raw_detector_baseline']}
            ent['delta_head_pooled_minus_raw_pooled_control'] = {
                k: float(ent['head_pooled_threshold_control'][k]) - float(ent['raw_pooled_threshold_control'][k])
                for k in ent['head_pooled_threshold_control'] if k in ent['raw_pooled_threshold_control']
            }
            per_seq[seq] = ent
        groups = {}
        for grp in payloads[0]['aggregation'][v].keys():
            g0 = payloads[0]['aggregation'][v][grp]
            g_out = {
                'sequences': g0.get('sequences'), 'sequence_count': g0.get('sequence_count'),
                'pooled': {}, 'macro': {}, 'head_auroc_threshold_independent': {},
            }
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    g_out[aggname][branch] = mean_dicts([p['aggregation'][v][grp][aggname][branch] for p in payloads])
            for key in ('pooled', 'macro'):
                vals = [p['aggregation'][v][grp].get('head_auroc_threshold_independent', {}).get(key) for p in payloads]
                vals = [x for x in vals if isinstance(x, (int, float)) and not isinstance(x, bool)]
                if vals:
                    g_out['head_auroc_threshold_independent'][key] = float(sum(vals) / len(vals))
            ctrl = [p['aggregation'][v][grp]['pooled_threshold_control'] for p in payloads]
            g_out['pooled_threshold_control'] = {'pooled': {}, 'macro': {}, 'thresholds': {}}
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    g_out['pooled_threshold_control'][aggname][branch] = mean_dicts([c[aggname][branch] for c in ctrl])
            for key in ('head_threshold', 'raw_detector_threshold'):
                vals = [c['thresholds'][key] for c in ctrl]
                g_out['pooled_threshold_control']['thresholds'][key] = float(sum(vals) / len(vals))
            groups[grp] = g_out
        out[v] = {'per_sequence': per_seq, 'aggregation': groups}
    return out



def metric_subset(m):
    return {k: float(m[k]) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc') if k in m}


def delta(a, b):
    return {k: float(a[k]) - float(b[k]) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc') if k in a and k in b}


def _range(values):
    vals = [float(v) for v in values if isinstance(v, (int, float)) and not isinstance(v, bool)]
    if not vals:
        return None
    return float(max(vals) - min(vals))


def _mean(values):
    vals = [float(v) for v in values if isinstance(v, (int, float)) and not isinstance(v, bool)]
    if not vals:
        return None
    return float(sum(vals) / len(vals))


def seed_stats(per_seed):
    keys = sorted(set().union(*[set(d.keys()) for d in per_seed.values()])) if per_seed else []
    mean = {}
    rng = {}
    mn = {}
    mx = {}
    for k in keys:
        vals = [float(d[k]) for d in per_seed.values() if isinstance(d.get(k), (int, float)) and not isinstance(d.get(k), bool)]
        if len(vals) != len(per_seed):
            continue
        mean[k] = float(sum(vals) / len(vals))
        rng[k] = float(max(vals) - min(vals))
        mn[k] = float(min(vals))
        mx[k] = float(max(vals))
    return {'per_seed': per_seed, 'mean': mean, 'range': rng, 'min': mn, 'max': mx}


def normalize_payload_seed(payload):
    det = payload['variants_detail']['large_macro']
    return {
        'seed': int(payload['seed']),
        'temperature': float(det['temperature']),
        'threshold': float(det['threshold']),
        'raw_threshold': float(det['raw_threshold']),
        'pooled_f1_threshold_control': det['pooled_f1_threshold_control'],
        'checkpoint': {
            'file': det['checkpoint']['file'], 'bytes': det['checkpoint']['bytes'], 'sha256': det['checkpoint']['sha256'],
        },
        'per_sequence': {
            seq: {
                'head': payload['per_sequence_metrics']['large_macro'][seq]['head'],
                'raw_detector_baseline': payload['per_sequence_metrics']['large_macro'][seq]['raw_detector_baseline'],
            } for seq in SEQUENCES
        },
        'aggregation': {
            grp: {
                aggname: {
                    'head': payload['aggregation']['large_macro'][grp][aggname]['head'],
                    'raw_detector_baseline': payload['aggregation']['large_macro'][grp][aggname]['raw_detector_baseline'],
                } for aggname in ('pooled', 'macro')
            } for grp in ALL_GROUPS if grp in payload['aggregation']['large_macro']
        },
    }


def extract_previous_large(prev_agg):
    per_seed = {}
    for r in prev_agg.get('runs', []):
        seed = int(r.get('seed'))
        pay = r.get('result') or {}
        det = pay.get('variants_detail', {}).get('large_macro')
        if not det:
            continue
        norm = normalize_payload_seed(pay)
        norm['quoted'] = True
        norm['task_id'] = r.get('task_id')
        norm['resource'] = r.get('resource')
        norm['returncode'] = r.get('returncode')
        norm['head_calib_macro_f1'] = det['calibration_selection']['head_threshold']['macro_calib']['macro_f1']
        norm['raw_calib_macro_f1'] = det['calibration_selection']['raw_detector_threshold']['macro_calib']['macro_f1']
        norm['previous_checkpoint_file'] = det['checkpoint']['file']
        per_seed[str(seed)] = norm
    sm = prev_agg.get('seed_mean', {}).get('large_macro', {})
    prev_mean = {
        'per_sequence': {
            seq: {
                'head': sm.get('per_sequence', {}).get(seq, {}).get('head'),
                'raw_detector_baseline': sm.get('per_sequence', {}).get(seq, {}).get('raw_detector_baseline'),
                'head_auroc_threshold_independent': sm.get('per_sequence', {}).get(seq, {}).get('head_auroc_threshold_independent'),
                'raw_auroc_threshold_independent': sm.get('per_sequence', {}).get(seq, {}).get('raw_auroc_threshold_independent'),
            } for seq in SEQUENCES
        },
        'aggregation': {
            grp: {
                'pooled': {
                    'head': sm.get('aggregation', {}).get(grp, {}).get('pooled', {}).get('head'),
                    'raw_detector_baseline': sm.get('aggregation', {}).get(grp, {}).get('pooled', {}).get('raw_detector_baseline'),
                },
                'macro': {
                    'head': sm.get('aggregation', {}).get(grp, {}).get('macro', {}).get('head'),
                    'raw_detector_baseline': sm.get('aggregation', {}).get(grp, {}).get('macro', {}).get('raw_detector_baseline'),
                },
                'sequences': sm.get('aggregation', {}).get(grp, {}).get('sequences'),
                'sequence_count': sm.get('aggregation', {}).get(grp, {}).get('sequence_count'),
            } for grp in ALL_GROUPS if grp in sm.get('aggregation', {})
        },
    }
    assessment = None
    for a in prev_agg.get('checkpoint_assessments', []):
        if a.get('variant') == 'large_macro':
            assessment = a
            break
    return {
        'quoted': True,
        'source_artifact': {
            'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102/aggregate.json',
            'sha256': PREV_MULTISEQ2_AGG_SHA,
            'schema': prev_agg.get('schema'),
            'wave': prev_agg.get('wave'),
        },
        'seeds': PREV_SEEDS,
        'per_seed': per_seed,
        'seed_mean': prev_mean,
        'seed_mean_raw': sm,
        'checkpoint_assessment': assessment,
    }


def build_four_seed(prev_info, new_payloads):
    new_seed_map = {}
    for p in new_payloads:
        norm = normalize_payload_seed(p)
        new_seed_map[str(norm['seed'])] = norm
    all_map = dict(prev_info['per_seed'])
    all_map.update(new_seed_map)
    for s in SEED_KEYS:
        if s not in all_map:
            return None
    per_sequence = {}
    for seq in SEQUENCES:
        head_ps = {s: all_map[s]['per_sequence'][seq]['head'] for s in SEED_KEYS}
        raw_ps = {s: all_map[s]['per_sequence'][seq]['raw_detector_baseline'] for s in SEED_KEYS}
        per_sequence[seq] = {
            'head': seed_stats(head_ps),
            'raw_detector_baseline': seed_stats(raw_ps),
            'head_auroc_threshold_independent': seed_stats({s: {'auroc': float(head_ps[s]['auroc'])} for s in SEED_KEYS}),
            'raw_auroc_threshold_independent': seed_stats({s: {'auroc': float(raw_ps[s]['auroc'])} for s in SEED_KEYS}),
        }
    aggregation = {}
    for grp in ALL_GROUPS:
        if not all(grp in all_map[s]['aggregation'] for s in SEED_KEYS):
            continue
        groups = {}
        for aggname in ('pooled', 'macro'):
            head_ps = {s: all_map[s]['aggregation'][grp][aggname]['head'] for s in SEED_KEYS}
            raw_ps = {s: all_map[s]['aggregation'][grp][aggname]['raw_detector_baseline'] for s in SEED_KEYS}
            groups[aggname] = {'head': seed_stats(head_ps), 'raw_detector_baseline': seed_stats(raw_ps)}
        groups['sequences'] = list(prev_info['seed_mean']['aggregation'].get(grp, {}).get('sequences') or [])
        groups['sequence_count'] = len(groups['sequences'])
        aggregation[grp] = groups
    thresholds = {}
    for key in ('temperature', 'threshold', 'raw_threshold'):
        vals = {s: float(all_map[s][key]) for s in SEED_KEYS}
        thresholds[key] = {
            'per_seed': vals,
            'mean': _mean(vals.values()),
            'range': _range(vals.values()),
            'min': min(vals.values()),
            'max': max(vals.values()),
            'range_433_434': _range([vals['433'], vals['434']]),
            'range_435_436': _range([vals['435'], vals['436']]),
        }
    two_seed = {}
    for label, ss in (('seeds433_434_quoted', ['433', '434']), ('seeds435_436', ['435', '436'])):
        pseq = {}
        for seq in SEQUENCES:
            h = {s: all_map[s]['per_sequence'][seq]['head'] for s in ss}
            r = {s: all_map[s]['per_sequence'][seq]['raw_detector_baseline'] for s in ss}
            pseq[seq] = {
                'head_f1_mean': _mean([h[s]['f1'] for s in ss]),
                'head_f1_range': _range([h[s]['f1'] for s in ss]),
                'head_auroc_mean': _mean([h[s]['auroc'] for s in ss]),
                'head_auroc_range': _range([h[s]['auroc'] for s in ss]),
                'raw_f1': float(r[ss[0]]['f1']),
                'raw_auroc': float(r[ss[0]]['auroc']),
            }
        two_seed[label] = pseq
    delta_means = {}
    for seq in SEQUENCES:
        a = two_seed['seeds435_436'][seq]
        b = two_seed['seeds433_434_quoted'][seq]
        delta_means[seq] = {
            'head_f1': float(a['head_f1_mean'] - b['head_f1_mean']),
            'head_auroc': float(a['head_auroc_mean'] - b['head_auroc_mean']),
            'head_f1_range_change': float(a['head_f1_range'] - b['head_f1_range']),
            'head_auroc_range_change': float(a['head_auroc_range'] - b['head_auroc_range']),
        }
    return {
        'note': 'Unweighted mean and max-min range over seeds 433/434 (quoted from the previous capacity-wave aggregate, SHA-verified) and 435/436 (this wave), same protocol and holdout frames. Raw baseline is identical across all seeds (same raw threshold selected on shared calib), so raw ranges are 0.',
        'seeds': [433, 434, 435, 436],
        'per_sequence': per_sequence,
        'aggregation': aggregation,
        'thresholds': thresholds,
        'two_seed_comparison': {
            **two_seed,
            'delta_means_new_435_436_minus_prev_433_434': delta_means,
        },
        'per_seed_inputs': {
            s: {
                'temperature': float(all_map[s]['temperature']),
                'head_threshold': float(all_map[s]['threshold']),
                'raw_threshold': float(all_map[s]['raw_threshold']),
                'checkpoint_sha256': all_map[s]['checkpoint']['sha256'],
                'quoted': s in ('433', '434'),
            } for s in SEED_KEYS
        },
    }


def build_summary_table(seed_mean, prev_info, four, payloads):
    if not seed_mean or not four:
        return None
    new_mean = seed_mean['large_macro']
    prev_mean = prev_info['seed_mean']
    dims = {}
    if payloads:
        for seq, ent in payloads[0].get('splits', {}).get('per_sequence', {}).items():
            dims[seq] = {k: ent.get(k) for k in ('holdout', 'imWidth', 'imHeight', 'seqLength')}
    per_sequence = {}
    range_keys = ('precision', 'recall', 'f1', 'accuracy', 'auroc')
    for seq in SEQUENCES:
        raw = metric_subset(new_mean['per_sequence'][seq]['raw_detector_baseline'])
        new_head = metric_subset(new_mean['per_sequence'][seq]['head'])
        prev_head = metric_subset(prev_mean['per_sequence'][seq]['head'])
        f4h = four['per_sequence'][seq]['head']
        f4r = four['per_sequence'][seq]['raw_detector_baseline']
        four_mean = metric_subset(f4h['mean'])
        four_range = {k: float(f4h['range'][k]) for k in range_keys if k in f4h['range']}
        dim = dims.get(seq, {})
        per_sequence[seq] = {
            'holdout_frames': dim.get('holdout'),
            'imWidth': dim.get('imWidth'),
            'imHeight': dim.get('imHeight'),
            'seqLength': dim.get('seqLength'),
            'resolution_differs_from_fixed1920': bool(dim.get('imWidth') is not None and (dim.get('imWidth'), dim.get('imHeight')) != (1920, 1080)),
            'raw': raw,
            'raw_range_four_seed': {k: float(f4r['range'][k]) for k in range_keys if k in f4r['range']},
            'large_macro_seeds435_436_seed_mean': new_head,
            'large_macro_seeds433_434_quoted_seed_mean': prev_head,
            'large_macro_four_seed_mean': four_mean,
            'large_macro_four_seed_range': four_range,
            'large_macro_per_seed': {s: metric_subset(f4h['per_seed'][s]) for s in SEED_KEYS},
            'raw_per_seed': {s: metric_subset(f4r['per_seed'][s]) for s in SEED_KEYS},
            'thresholds_per_seed': {s: float(four['thresholds']['threshold']['per_seed'][s]) for s in SEED_KEYS},
            'temperatures_per_seed': {s: float(four['thresholds']['temperature']['per_seed'][s]) for s in SEED_KEYS},
            'raw_thresholds_per_seed': {s: float(four['thresholds']['raw_threshold']['per_seed'][s]) for s in SEED_KEYS},
            'delta_seeds435_436_minus_raw': delta(new_head, raw),
            'delta_seeds433_434_quoted_minus_raw': delta(prev_head, raw),
            'delta_four_seed_mean_minus_raw': delta(four_mean, raw),
            'delta_seeds435_436_minus_seeds433_434_quoted': delta(new_head, prev_head),
        }
    groups = {}
    for grp in ALL_GROUPS:
        if grp not in new_mean['aggregation'] or grp not in prev_mean['aggregation'] or grp not in four['aggregation']:
            continue
        row = {'sequences': new_mean['aggregation'][grp].get('sequences'), 'sequence_count': new_mean['aggregation'][grp].get('sequence_count')}
        for aggname in ('pooled', 'macro'):
            raw = metric_subset(new_mean['aggregation'][grp][aggname]['raw_detector_baseline'])
            new_h = metric_subset(new_mean['aggregation'][grp][aggname]['head'])
            prev_h = metric_subset(prev_mean['aggregation'][grp][aggname]['head'])
            f4h = four['aggregation'][grp][aggname]['head']
            f4r = four['aggregation'][grp][aggname]['raw_detector_baseline']
            row[aggname] = {
                'raw': raw,
                'seeds435_436_head': new_h,
                'seeds433_434_quoted_head': prev_h,
                'four_seed_head_mean': metric_subset(f4h['mean']),
                'four_seed_head_range': {k: float(f4h['range'][k]) for k in range_keys if k in f4h['range']},
                'four_seed_raw_range': {k: float(f4r['range'][k]) for k in range_keys if k in f4r['range']},
                'per_seed_head': {s: metric_subset(f4h['per_seed'][s]) for s in SEED_KEYS},
                'delta_seeds435_436_minus_raw': delta(new_h, raw),
                'delta_seeds433_434_quoted_minus_raw': delta(prev_h, raw),
                'delta_four_seed_mean_minus_raw': delta(metric_subset(f4h['mean']), raw),
                'delta_seeds435_436_minus_seeds433_434_quoted': delta(new_h, prev_h),
            }
        groups[grp] = row
    return {
        'note': 'Seed means over seeds 435/436 (this wave), quoted seeds 433/434 (previous capacity wave, SHA-verified prior aggregate), and the unweighted four-seed 433-436 mean/range. Raw baseline is identical across seeds and waves because its macro-F1 calib threshold is shared.',
        'per_sequence': per_sequence,
        'groups': groups,
        'columns_f1_auroc': ['raw_f1', 'raw_auroc', 'seeds435_436_mean_f1', 'seeds435_436_mean_auroc', 'seeds433_434_quoted_mean_f1', 'seeds433_434_quoted_mean_auroc', 'four_seed_mean_f1', 'four_seed_mean_auroc', 'four_seed_range_f1', 'four_seed_range_auroc'],
        'quoted_previous': {'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102/aggregate.json', 'sha256': PREV_MULTISEQ2_AGG_SHA, 'threshold_rule': THRESHOLD_RULE, 'seeds': [433, 434]},
    }


def build_comparison(prev_info, seed_mean, four):
    if not seed_mean or not four:
        return None
    new_mean = seed_mean['large_macro']
    prev_mean = prev_info['seed_mean']
    per_sequence = {}
    for seq in SEQUENCES:
        raw = metric_subset(new_mean['per_sequence'][seq]['raw_detector_baseline'])
        new_head = metric_subset(new_mean['per_sequence'][seq]['head'])
        prev_head = metric_subset(prev_mean['per_sequence'][seq]['head'])
        f4h = four['per_sequence'][seq]['head']
        four_mean = metric_subset(f4h['mean'])
        per_sequence[seq] = {
            'raw': raw,
            'seeds435_436_head': new_head,
            'seeds433_434_quoted_head': prev_head,
            'four_seed_head_mean': four_mean,
            'four_seed_head_range': {k: float(f4h['range'][k]) for k in ('f1', 'auroc')},
            'per_seed_head': {s: metric_subset(f4h['per_seed'][s]) for s in SEED_KEYS},
            'delta_new_435_436_minus_prev_433_434': delta(new_head, prev_head),
            'delta_new_435_436_minus_raw': delta(new_head, raw),
            'delta_prev_433_434_minus_raw': delta(prev_head, raw),
            'delta_four_seed_mean_minus_raw': delta(four_mean, raw),
            'delta_four_seed_mean_minus_prev_433_434': delta(four_mean, prev_head),
        }
    groups = {}
    for grp in ALL_GROUPS:
        if grp not in new_mean['aggregation'] or grp not in prev_mean['aggregation'] or grp not in four['aggregation']:
            continue
        g = {'sequences': new_mean['aggregation'][grp].get('sequences'), 'sequence_count': new_mean['aggregation'][grp].get('sequence_count')}
        for aggname in ('pooled', 'macro'):
            raw = metric_subset(new_mean['aggregation'][grp][aggname]['raw_detector_baseline'])
            new_h = metric_subset(new_mean['aggregation'][grp][aggname]['head'])
            prev_h = metric_subset(prev_mean['aggregation'][grp][aggname]['head'])
            f4h = four['aggregation'][grp][aggname]['head']
            four_mean = metric_subset(f4h['mean'])
            g[aggname] = {
                'raw': raw,
                'seeds435_436_head': new_h,
                'seeds433_434_quoted_head': prev_h,
                'four_seed_head_mean': four_mean,
                'four_seed_head_range': {k: float(f4h['range'][k]) for k in ('f1', 'auroc')},
                'per_seed_head': {s: metric_subset(f4h['per_seed'][s]) for s in SEED_KEYS},
                'delta_new_435_436_minus_prev_433_434': delta(new_h, prev_h),
                'delta_new_435_436_minus_raw': delta(new_h, raw),
                'delta_prev_433_434_minus_raw': delta(prev_head, raw),
                'delta_four_seed_mean_minus_raw': delta(four_mean, raw),
            }
        groups[grp] = g
    return {
        'quoted': True,
        'note': 'Seeds 433/434 values are quoted from the prior capacity-wave aggregate artifact (SHA-256 verified, not recomputed); seeds 435/436 are this wave. Deltas are new minus prior, or head minus raw, as labelled. Four-seed mean/range merges both waves because the protocol, splits, architecture and selection rule are identical.',
        'previous_source': prev_info['source_artifact'],
        'per_sequence': per_sequence,
        'groups': groups,
    }


def build_seed_stability(prev_info, four):
    if not four:
        return None
    out = {'note': 'Per-sequence head F1/AUROC and selected thresholds across seeds 433-436 (433/434 quoted from prior aggregate artifact; 435/436 this wave). Range = max-min across seeds.', 'head_f1': {}, 'head_auroc': {}, 'thresholds': four['thresholds']}
    for seq in SEQUENCES:
        ps_h = four['per_sequence'][seq]['head']['per_seed']
        ps_r = four['per_sequence'][seq]['raw_detector_baseline']['per_seed']
        out['head_f1'][seq] = {
            **{s: float(ps_h[s]['f1']) for s in SEED_KEYS},
            'mean': float(four['per_sequence'][seq]['head']['mean']['f1']),
            'range': float(four['per_sequence'][seq]['head']['range']['f1']),
            'range_433_434': _range([ps_h['433']['f1'], ps_h['434']['f1']]),
            'range_435_436': _range([ps_h['435']['f1'], ps_h['436']['f1']]),
        }
        out['head_auroc'][seq] = {
            **{s: float(ps_h[s]['auroc']) for s in SEED_KEYS},
            'mean': float(four['per_sequence'][seq]['head']['mean']['auroc']),
            'range': float(four['per_sequence'][seq]['head']['range']['auroc']),
            'range_433_434': _range([ps_h['433']['auroc'], ps_h['434']['auroc']]),
            'range_435_436': _range([ps_h['435']['auroc'], ps_h['436']['auroc']]),
        }
        out.setdefault('raw_f1', {})[seq] = {
            **{s: float(ps_r[s]['f1']) for s in SEED_KEYS},
            'range': float(four['per_sequence'][seq]['raw_detector_baseline']['range']['f1']),
        }
        out.setdefault('raw_auroc', {})[seq] = {
            **{s: float(ps_r[s]['auroc']) for s in SEED_KEYS},
            'range': float(four['per_sequence'][seq]['raw_detector_baseline']['range']['auroc']),
        }
    return out


def build_ten_analysis(prev_info, seed_mean, four):
    if not seed_mean or not four:
        return None
    new_mean = seed_mean['large_macro']
    for seq in ['MOT17-10-FRCNN']:
        raw = new_mean['per_sequence'][seq]['raw_detector_baseline']
        raw_prev = prev_info['seed_mean']['per_sequence'][seq]['raw_detector_baseline']
        ps = four['per_sequence'][seq]['head']['per_seed']
        per_seed_f1 = {s: float(ps[s]['f1']) for s in SEED_KEYS}
        per_seed_auroc = {s: float(ps[s]['auroc']) for s in SEED_KEYS}
        per_seed_thr = {s: float(four['thresholds']['threshold']['per_seed'][s]) for s in SEED_KEYS}
        return {
            'sequence': seq,
            'holdout_frames': [501, 654],
            'raw_f1': float(raw['f1']),
            'raw_auroc': float(raw['auroc']),
            'raw_f1_previous_quoted': float(raw_prev['f1']),
            'raw_auroc_previous_quoted': float(raw_prev['auroc']),
            'head_f1_per_seed': per_seed_f1,
            'head_auroc_per_seed': per_seed_auroc,
            'head_threshold_per_seed': per_seed_thr,
            'seeds433_434_quoted_mean_f1': _mean([per_seed_f1['433'], per_seed_f1['434']]),
            'seeds433_434_quoted_range_f1': _range([per_seed_f1['433'], per_seed_f1['434']]),
            'seeds435_436_mean_f1': _mean([per_seed_f1['435'], per_seed_f1['436']]),
            'seeds435_436_range_f1': _range([per_seed_f1['435'], per_seed_f1['436']]),
            'four_seed_mean_f1': float(four['per_sequence'][seq]['head']['mean']['f1']),
            'four_seed_range_f1': float(four['per_sequence'][seq]['head']['range']['f1']),
            'four_seed_mean_auroc': float(four['per_sequence'][seq]['head']['mean']['auroc']),
            'four_seed_range_auroc': float(four['per_sequence'][seq]['head']['range']['auroc']),
            'both_seeds_435_436_ge_raw_f1': all(float(per_seed_f1[s]) >= float(raw['f1']) - 1e-12 for s in ('435', '436')),
            'all_four_seeds_ge_raw_f1': all(float(per_seed_f1[s]) >= float(raw['f1']) - 1e-12 for s in SEED_KEYS),
            'previous_433_434_both_ge_raw_f1': all(float(per_seed_f1[s]) >= float(raw['f1']) - 1e-12 for s in ('433', '434')),
            'seeds435_436_threshold_range': _range([per_seed_thr['435'], per_seed_thr['436']]),
            'four_seed_threshold_range': float(four['thresholds']['threshold']['range']),
        }
    return None


def build_05_analysis(prev_info, seed_mean, four):
    if not seed_mean or not four:
        return None
    seq = 'MOT17-05-FRCNN'
    new_mean = seed_mean['large_macro']
    raw = new_mean['per_sequence'][seq]['raw_detector_baseline']
    prev_head = metric_subset(prev_info['seed_mean']['per_sequence'][seq]['head'])
    new_head = metric_subset(new_mean['per_sequence'][seq]['head'])
    f4h = four['per_sequence'][seq]['head']
    four_mean = metric_subset(f4h['mean'])
    ps = f4h['per_seed']
    return {
        'sequence': seq,
        'native_resolution': '640x480 (837 frames, fully unseen)',
        'raw': metric_subset(raw),
        'seeds433_434_quoted_head': prev_head,
        'seeds435_436_head': new_head,
        'four_seed_head_mean': four_mean,
        'four_seed_range_f1': float(f4h['range']['f1']),
        'per_seed_head': {s: metric_subset(ps[s]) for s in SEED_KEYS},
        'delta_seeds435_436_minus_raw': delta(new_head, metric_subset(raw)),
        'delta_four_seed_mean_minus_raw': delta(four_mean, metric_subset(raw)),
        'delta_seeds435_436_minus_seeds433_434_quoted': delta(new_head, prev_head),
        'seeds435_436_f1_ge_raw_minus_0_01': bool(new_head['f1'] >= float(raw['f1']) - 0.01),
        'four_seed_f1_ge_raw_minus_0_01': bool(four_mean['f1'] >= float(raw['f1']) - 0.01),
        'all_four_seed_f1_ge_raw_minus_0_01': all(float(ps[s]['f1']) >= float(raw['f1']) - 0.01 for s in SEED_KEYS),
        'all_four_seed_f1_ge_raw': all(float(ps[s]['f1']) >= float(raw['f1']) - 1e-12 for s in SEED_KEYS),
        'seeds435_436_auroc_ge_raw': bool(new_head['auroc'] >= float(raw['auroc'])),
        'four_seed_auroc_mean_ge_raw': bool(four_mean['auroc'] >= float(raw['auroc'])),
    }


def build_assessments(payloads, seed_mean, runs, prev_info, four):
    assessments = []
    if not payloads or not seed_mean or not four:
        return assessments
    v = 'large_macro'
    run_by_seed = {e.get('seed'): e for e in runs}
    new_seeds = sorted(int(p['seed']) for p in payloads)
    raw_f1 = {seq: float(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']['f1']) for seq in SEQUENCES}
    raw_auroc = {seq: float(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']['auroc']) for seq in SEQUENCES}
    verified = len(payloads) == 2 and all(
        run_by_seed.get(seed, {}).get('returncode') == 0
        and (run_by_seed.get(seed, {}).get('checkpoints', {}).get(v, {}).get('exists') is True)
        and (run_by_seed.get(seed, {}).get('checkpoints', {}).get(v, {}).get('match') is True)
        for seed in new_seeds
    )
    checks = {'verified_artifacts_and_zero_returncodes': bool(verified)}
    ten_f1 = {str(p['seed']): float(p['per_sequence_metrics'][v]['MOT17-10-FRCNN']['head']['f1']) for p in payloads}
    checks['fixes_mot17_10_both_seeds'] = all(float(f1) >= raw_f1['MOT17-10-FRCNN'] - 1e-12 for f1 in ten_f1.values())
    checks['seen_holdout_f1_non_inferior_seed_mean'] = all(
        float(seed_mean[v]['per_sequence'][seq]['head']['f1']) >= float(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']['f1']) - 1e-12
        for seq in SEEN_HOLDOUT
    )
    checks['seen_holdout_auroc_greater_seed_mean'] = all(
        float(seed_mean[v]['per_sequence'][seq]['head']['auroc']) > float(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']['auroc'])
        for seq in SEEN_HOLDOUT
    )
    raw05 = float(seed_mean[v]['per_sequence']['MOT17-05-FRCNN']['raw_detector_baseline']['f1'])
    head05 = float(seed_mean[v]['per_sequence']['MOT17-05-FRCNN']['head']['f1'])
    checks['unseen_05_f1_non_inferior_within_0_01_seed_mean'] = bool(head05 >= raw05 - 0.01)
    thr_vals = [float(p['threshold'][v]) for p in payloads]
    checks['head_threshold_seed_range_le_0_05'] = bool((max(thr_vals) - min(thr_vals)) <= 0.05 + 1e-12)
    status = 'advisory_candidate' if all(checks.values()) else 'diagnostic_only'
    assessments.append({
        'variant': v,
        'scope': 'seeds_435_436',
        'seeds': new_seeds,
        'checkpoints': {
            str(seed): {
                'file': 'result_large_macro.pt',
                'sha256': run_by_seed.get(seed, {}).get('checkpoints', {}).get(v, {}).get('sha256'),
            } for seed in new_seeds
        },
        'status': status,
        'rule': 'Same admission rule as the previous capacity wave: advisory_candidate only if all listed checks pass; otherwise diagnostic_only. Even an advisory_candidate remains advisory-only/effect-free, single-split, private-data research evidence and is not a release or execution authorization.',
        'checks': checks,
        'evidence': {
            'mot17_10_raw_f1': raw_f1['MOT17-10-FRCNN'],
            'mot17_10_head_f1_per_seed': ten_f1,
            'seen_holdout_head_f1_seed_mean': {seq: float(seed_mean[v]['per_sequence'][seq]['head']['f1']) for seq in SEEN_HOLDOUT},
            'seen_holdout_raw_f1_seed_mean': {seq: raw_f1[seq] for seq in SEEN_HOLDOUT},
            'seen_holdout_head_auroc_seed_mean': {seq: float(seed_mean[v]['per_sequence'][seq]['head']['auroc']) for seq in SEEN_HOLDOUT},
            'seen_holdout_raw_auroc_seed_mean': {seq: raw_auroc[seq] for seq in SEEN_HOLDOUT},
            'unseen_05_head_f1_seed_mean': head05,
            'unseen_05_raw_f1_seed_mean': raw05,
            'head_threshold_per_seed': {str(p['seed']): float(p['threshold'][v]) for p in payloads},
            'head_threshold_range': float(max(thr_vals) - min(thr_vals)),
        },
        'failed_checks': [k for k, ok in checks.items() if not ok],
        'note': 'Advisory assessment is a transparent post-run summary gate, not a promotion decision. Single fixed split, private data, no tracking; any use is advisory-only and effect-free.',
    })
    ten_f1_4 = {s: float(four['per_sequence']['MOT17-10-FRCNN']['head']['per_seed'][s]['f1']) for s in SEED_KEYS}
    checks4 = {
        'verified_artifacts_and_zero_returncodes': bool(verified and all(prev_info['per_seed'][s].get('returncode') == 0 and prev_info['per_seed'][s].get('quoted') is True for s in ('433', '434'))),
        'fixes_mot17_10_all_four_seeds': all(float(f1) >= raw_f1['MOT17-10-FRCNN'] - 1e-12 for f1 in ten_f1_4.values()),
        'seen_holdout_f1_non_inferior_four_seed_mean': all(
            float(four['per_sequence'][seq]['head']['mean']['f1']) >= float(four['per_sequence'][seq]['raw_detector_baseline']['mean']['f1']) - 1e-12
            for seq in SEEN_HOLDOUT
        ),
        'seen_holdout_auroc_greater_four_seed_mean': all(
            float(four['per_sequence'][seq]['head']['mean']['auroc']) > float(four['per_sequence'][seq]['raw_detector_baseline']['mean']['auroc'])
            for seq in SEEN_HOLDOUT
        ),
        'unseen_05_f1_non_inferior_within_0_01_four_seed_mean': bool(
            float(four['per_sequence']['MOT17-05-FRCNN']['head']['mean']['f1']) >= float(four['per_sequence']['MOT17-05-FRCNN']['raw_detector_baseline']['mean']['f1']) - 0.01
        ),
        'head_threshold_seed_range_le_0_05_four_seed': bool(float(four['thresholds']['threshold']['range']) <= 0.05 + 1e-12),
    }
    status4 = 'advisory_candidate' if all(checks4.values()) else 'diagnostic_only'
    assessments.append({
        'variant': v,
        'scope': 'four_seed_433_436',
        'seeds': [433, 434, 435, 436],
        'checkpoints': {
            '433': {'file': 'mot17-proposal-multiseq2-seed433-large_macro.pt', 'sha256': prev_info['per_seed']['433']['checkpoint']['sha256'], 'quoted': True},
            '434': {'file': 'mot17-proposal-multiseq2-seed434-large_macro.pt', 'sha256': prev_info['per_seed']['434']['checkpoint']['sha256'], 'quoted': True},
            '435': {'file': 'result_large_macro.pt', 'sha256': run_by_seed.get(435, {}).get('checkpoints', {}).get(v, {}).get('sha256'), 'quoted': False},
            '436': {'file': 'result_large_macro.pt', 'sha256': run_by_seed.get(436, {}).get('checkpoints', {}).get(v, {}).get('sha256'), 'quoted': False},
        },
        'status': status4,
        'rule': 'Same admission rule applied to the combined four seeds 433-436 (433/434 quoted from the prior aggregate artifact, 435/436 this wave); advisory_candidate only if all listed checks pass, otherwise diagnostic_only. Still advisory-only/effect-free.',
        'checks': checks4,
        'evidence': {
            'mot17_10_raw_f1': raw_f1['MOT17-10-FRCNN'],
            'mot17_10_head_f1_per_seed': ten_f1_4,
            'seen_holdout_head_f1_four_seed_mean': {seq: float(four['per_sequence'][seq]['head']['mean']['f1']) for seq in SEEN_HOLDOUT},
            'seen_holdout_raw_f1_four_seed_mean': {seq: float(four['per_sequence'][seq]['raw_detector_baseline']['mean']['f1']) for seq in SEEN_HOLDOUT},
            'seen_holdout_head_auroc_four_seed_mean': {seq: float(four['per_sequence'][seq]['head']['mean']['auroc']) for seq in SEEN_HOLDOUT},
            'seen_holdout_raw_auroc_four_seed_mean': {seq: float(four['per_sequence'][seq]['raw_detector_baseline']['mean']['auroc']) for seq in SEEN_HOLDOUT},
            'unseen_05_head_f1_four_seed_mean': float(four['per_sequence']['MOT17-05-FRCNN']['head']['mean']['f1']),
            'unseen_05_raw_f1_four_seed_mean': float(four['per_sequence']['MOT17-05-FRCNN']['raw_detector_baseline']['mean']['f1']),
            'head_threshold_per_seed': {s: float(four['thresholds']['threshold']['per_seed'][s]) for s in SEED_KEYS},
            'head_threshold_range': float(four['thresholds']['threshold']['range']),
        },
        'failed_checks': [k for k, ok in checks4.items() if not ok],
        'note': 'Combined four-seed summary gate; seeds 433/434 values are quoted from the previous capacity-wave aggregate artifact and were not recomputed. Not a promotion decision.',
    })
    return assessments


def verify_embedded_quote(payloads, prev_info):
    errors = []
    for p in payloads:
        refs = p.get('comparison_references', {})
        q = refs.get('previous_multiseq_capacity_large_seeds433_434', {})
        if refs.get('quoted') is not True or q.get('quoted') is not True:
            errors.append('comparison_references quoted flag missing')
        if q.get('source_artifact', {}).get('sha256') != PREV_MULTISEQ2_AGG_SHA:
            errors.append('embedded quote source sha mismatch')
        qps = q.get('per_seed', {})
        for s in ('433', '434'):
            if s not in qps:
                errors.append(f'embedded quote missing seed {s}')
                continue
            ps = prev_info['per_seed'][s]
            for key in ('temperature', 'threshold', 'raw_threshold'):
                if abs(float(qps[s].get(key)) - float(ps[key])) > 1e-12:
                    errors.append(f'embedded quote seed {s} {key} differs from previous aggregate')
            if qps[s].get('checkpoint_sha256') != ps['checkpoint']['sha256']:
                errors.append(f'embedded quote seed {s} checkpoint sha differs from previous aggregate')
            for seq in SEQUENCES:
                qh = qps[s].get('per_sequence', {}).get(seq, {}).get('head', {})
                ph = ps['per_sequence'][seq]['head']
                for key in ('f1', 'auroc', 'precision', 'recall'):
                    if abs(float(qh.get(key)) - float(ph[key])) > 1e-12:
                        errors.append(f'embedded quote seed {s} {seq} head {key} differs from previous aggregate')
                qr = qps[s].get('per_sequence', {}).get(seq, {}).get('raw_detector_baseline', {})
                pr = ps['per_sequence'][seq]['raw_detector_baseline']
                for key in ('f1', 'auroc'):
                    if abs(float(qr.get(key)) - float(pr[key])) > 1e-12:
                        errors.append(f'embedded quote seed {s} {seq} raw {key} differs from previous aggregate')
        qsm = q.get('per_sequence_seed_mean', {})
        for seq in SEQUENCES:
            qh = qsm.get(seq, {}).get('head', {})
            ph = prev_info['seed_mean']['per_sequence'][seq]['head']
            for key in ('f1', 'auroc', 'precision', 'recall'):
                if abs(float(qh.get(key)) - float(ph[key])) > 1e-12:
                    errors.append(f'embedded quote seed-mean {seq} head {key} differs from previous aggregate')
        qgm = q.get('aggregation_seed_mean', {})
        for grp in ALL_GROUPS:
            pg = prev_info['seed_mean']['aggregation'].get(grp)
            if not pg:
                continue
            for aggname in ('pooled', 'macro'):
                qg = qgm.get(grp, {}).get(aggname, {}).get('head', {})
                pgh = pg[aggname]['head']
                for key in ('f1', 'auroc'):
                    if abs(float(qg.get(key)) - float(pgh[key])) > 1e-12:
                        errors.append(f'embedded quote seed-mean {grp}/{aggname} head {key} differs from previous aggregate')
    return {'ok': not errors, 'errors': errors}


def verify_prev_mean_reproduction(prev_info):
    errors = []
    sm = prev_info['seed_mean']
    for seq in SEQUENCES:
        for key in ('f1', 'auroc', 'precision', 'recall'):
            vals = [prev_info['per_seed'][s]['per_sequence'][seq]['head'][key] for s in ('433', '434')]
            expected = sm['per_sequence'][seq]['head'][key]
            if abs(_mean(vals) - float(expected)) > 1e-12:
                errors.append(f'previous seed_mean head {seq}/{key} != mean of quoted per-seed results')
            rvals = [prev_info['per_seed'][s]['per_sequence'][seq]['raw_detector_baseline'][key] for s in ('433', '434')]
            rexpected = sm['per_sequence'][seq]['raw_detector_baseline'][key]
            if abs(_mean(rvals) - float(rexpected)) > 1e-12:
                errors.append(f'previous seed_mean raw {seq}/{key} != mean of quoted per-seed results')
    return {'ok': not errors, 'errors': errors}


def check_raw_consistency(prev_info, seed_mean):
    errors = []
    if not seed_mean:
        return {'ok': False, 'errors': ['no new seed_mean']}
    for seq in SEQUENCES:
        pr = prev_info['seed_mean']['per_sequence'][seq]['raw_detector_baseline']
        nr = seed_mean['large_macro']['per_sequence'][seq]['raw_detector_baseline']
        for key in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold', 'tp', 'fp', 'fn', 'tn'):
            if key in pr and key in nr and abs(float(pr[key]) - float(nr[key])) > 1e-12:
                errors.append(f'raw baseline {seq}/{key} changed vs quoted previous wave: prev={pr[key]!r} new={nr[key]!r}')
    return {'ok': not errors, 'errors': errors}


def main():
    started = time.perf_counter()
    started_unix = time.time()
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    for path, label in [(SCRIPT, 'training script'), (PREV_MULTISEQ2_AGG, 'previous multiseq capacity aggregate')]:
        if not path.exists():
            raise FileNotFoundError(f'{label} not found: {path}')
    for seq in SEQUENCES:
        for name in ('gt.txt', 'det.txt', 'seqinfo.ini'):
            path = SOURCE_FILES[seq][name]
            if not path.exists():
                raise FileNotFoundError(f'{seq}/{name} not found: {path}')
    prev_sha = sha256_file(PREV_MULTISEQ2_AGG)
    reference_sha_checks = {
        'previous_multiseq_capacity_aggregate': {
            'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102/aggregate.json',
            'sha256': prev_sha,
            'expected_sha256': PREV_MULTISEQ2_AGG_SHA,
            'match': prev_sha == PREV_MULTISEQ2_AGG_SHA,
        },
    }
    prev_agg = json.loads(PREV_MULTISEQ2_AGG.read_text(encoding='utf-8'))
    prev_info = extract_previous_large(prev_agg)
    prev_ckpt_checks = {}
    for seed, tid in ((433, 'mot17-target-presence-wide-gpuhub-a-20270101'), (434, 'mot17-target-presence-wide-gpuhub-b-20270101')):
        root_prev = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102'
        fp = root_prev / tid / f'mot17-proposal-multiseq2-seed{seed}-large_macro.pt'
        expected = prev_info['per_seed'][str(seed)]['checkpoint']['sha256']
        sha = sha256_file(fp) if fp.exists() else None
        prev_ckpt_checks[str(seed)] = {
            'path': str(fp.relative_to(ROOT)), 'file': fp.name, 'exists': fp.exists(),
            'bytes': int(fp.stat().st_size) if fp.exists() else None,
            'sha256': sha, 'expected_sha256': expected, 'match': bool(sha) and sha == expected,
        }
    prev_mean_reproduction = verify_prev_mean_reproduction(prev_info)
    log(f'starting wave owner={OWNER} tasks={list(TASKS)} seeds={ {tid: m["seed"] for tid, m in TASKS.items()} } base={BASE} artifact_root={ARTIFACT_ROOT}')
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
                    fp = local / f'result_{v}.pt'
                    local_sha = sha256_file(fp) if fp.exists() else None
                    json_sha = payload.get('checkpoint_sha256', {}).get(v)
                    det_sha = payload.get('variants_detail', {}).get(v, {}).get('checkpoint', {}).get('sha256')
                    ckpts[v] = {
                        'path': str(fp.relative_to(ROOT)), 'file': fp.name, 'exists': fp.exists(),
                        'bytes': int(fp.stat().st_size) if fp.exists() else None,
                        'sha256': local_sha, 'json_sha256': json_sha, 'detail_sha256': det_sha,
                        'match': bool(local_sha) and local_sha == json_sha == det_sha,
                    }
                entry.update({
                    'run_seed': payload.get('seed'),
                    'normalization': payload.get('normalization'),
                    'threshold_rule': payload.get('threshold_rule'),
                    'temperature': payload.get('temperature'),
                    'threshold': payload.get('threshold'),
                    'raw_threshold': payload.get('raw_threshold'),
                    'pooled_f1_threshold_control': payload.get('pooled_f1_threshold_control'),
                    'checkpoints': ckpts,
                    'per_sequence_metrics': payload.get('per_sequence_metrics'),
                    'aggregation': payload.get('aggregation'),
                    'training': payload.get('training'),
                    'architecture': payload.get('architecture'),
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
    four = build_four_seed(prev_info, payloads) if len(payloads) == 2 else None
    summary_table = build_summary_table(seed_mean, prev_info, four, payloads) if len(seed_mean) == len(VARIANTS) else None
    comparison = build_comparison(prev_info, seed_mean, four) if len(seed_mean) == len(VARIANTS) else None
    seed_stability = build_seed_stability(prev_info, four)
    ten_analysis = build_ten_analysis(prev_info, seed_mean, four)
    domain_shift_05 = build_05_analysis(prev_info, seed_mean, four)
    assessments = build_assessments(payloads, seed_mean, runs, prev_info, four)
    quote_consistency = verify_embedded_quote(payloads, prev_info) if payloads else {'ok': False, 'errors': ['no payloads']}
    raw_consistency = check_raw_consistency(prev_info, seed_mean) if seed_mean else {'ok': False, 'errors': ['no seed_mean']}
    ref_sha_ok = all(reference_sha_checks[k]['match'] for k in reference_sha_checks)
    prev_ckpt_ok = all(c['match'] for c in prev_ckpt_checks.values())
    run_ok = len(payloads) == len(TASKS) and all(
        entry.get('returncode') == 0
        and len(entry.get('checkpoints', {})) == len(VARIANTS)
        and all(c.get('exists') and c.get('match') for c in entry.get('checkpoints', {}).values())
        for entry in runs
    )
    queue_leases_released = all(
        isinstance((entry.get('runner_result') or {}).get('released'), dict)
        and (entry.get('runner_result') or {}).get('released', {}).get('outcome') == 'done'
        for entry in runs
    )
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
    wave_ok = bool(
        run_ok and len(seed_mean) == len(VARIANTS) and four is not None and summary_table is not None and comparison is not None
        and ref_sha_ok and prev_ckpt_ok and prev_mean_reproduction.get('ok') is True
        and quote_consistency.get('ok') is True and raw_consistency.get('ok') is True
        and queue_leases_released and queue_info['leases_clear_of_owner']
    )
    receipt_flags = [bool(entry.get('result', {}).get('contract', {}).get('receipt_order_strict') is True) for entry in runs]
    new_checkpoints = []
    for entry in runs:
        c = (entry.get('checkpoints') or {}).get('large_macro') or {}
        new_checkpoints.append({
            'seed': entry.get('seed'), 'task_id': entry['task_id'], 'resource': entry['resource'],
            'file': c.get('file'), 'bytes': c.get('bytes'), 'sha256': c.get('sha256'),
            'json_sha256': c.get('json_sha256'), 'detail_sha256': c.get('detail_sha256'), 'match': c.get('match'),
        })
    prev_checkpoints = [
        {
            'seed': s, 'quoted': True, 'file': prev_info['per_seed'][s]['previous_checkpoint_file'],
            'sha256': prev_info['per_seed'][s]['checkpoint']['sha256'], 'bytes': prev_info['per_seed'][s]['checkpoint']['bytes'],
            'source_artifact_sha256': PREV_MULTISEQ2_AGG_SHA,
        } for s in ('433', '434')
    ]
    gate_new = assessments[0] if len(assessments) >= 1 else None
    gate_four = assessments[1] if len(assessments) >= 2 else None
    agg = {
        'schema': AGG_SCHEMA,
        'wave': WAVE,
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
            'splits': {'per_sequence': EXPECTED_SPLITS, 'note': 'train/calib merged over 02/04/09/10; MOT17-05-FRCNN completely held out (no train/calib); holdout/test includes 02/04/09/10/05; identical to previous multiseq waves'},
            'normalization': {'variant': 'fixed1920', 'policy': 'fixed 1920x1080 constants for every sequence; area=(w*h)/(1920*1080); aspect=w/h'},
            'variants': {v: {'architecture': EXPECTED_ARCH[v], 'threshold_rule': THRESHOLD_RULE} for v in VARIANTS},
            'training': {'loss': 'weighted_bce pos_weight=train_neg/train_pos', 'optimizer': 'AdamW(lr=0.01, weight_decay=1e-4)', 'epochs': 80, 'batch_size': 512, 'new_seeds': NEW_SEEDS, 'previous_seeds_quoted': PREV_SEEDS, 'large': 'MLP 7->64->32->1 (GELU), 2625 params', 'config': 'only large_macro retrained in this wave; small_macro not retrained'},
            'calibration_protocol': {'temperature': 'NLL grid [0.5,3.0] on merged calib', 'head_threshold': 'macro F1 over 4 calib sequences; grid [0.05,1.0,0.01]; ties -> higher macro precision, then higher macro recall, then lower threshold', 'raw_threshold': 'same macro-F1 rule on raw detector confidence', 'pooled_f1_control': 'recorded and evaluated as secondary control only', 'holdout_used_for_selection': False},
            'reference_sha_checks': reference_sha_checks,
            'previous_checkpoint_file_checks': prev_ckpt_checks,
            'previous_seed_mean_reproduction': prev_mean_reproduction,
            'embedded_quote_consistency': quote_consistency,
            'raw_baseline_consistency': raw_consistency,
        },
        'runs': runs,
        'seed_mean': seed_mean,
        'previous_quoted': prev_info,
        'four_seed': four,
        'summary_table': summary_table,
        'comparison': comparison,
        'seed_stability': seed_stability,
        'mot17_10_replication': ten_analysis,
        'domain_shift_05': domain_shift_05,
        'checkpoint_assessments': assessments,
        'gate': {
            'rule': 'same admission rule as previous capacity wave: advisory_candidate only if all checks pass; otherwise diagnostic_only. Advisory-only/effect-free.',
            'seeds_435_436_status': gate_new.get('status') if gate_new else None,
            'four_seed_433_436_status': gate_four.get('status') if gate_four else None,
            'assessment_seeds_435_436': gate_new,
            'assessment_four_seed_433_436': gate_four,
        },
        'checkpoints': {'new': new_checkpoints, 'previous_quoted': prev_checkpoints},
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
            'This is a seed-replication wave for large_macro only (MLP 7->64->32->1, fixed1920): seeds 435/436 vary initialization/shuffling on the identical single fixed temporal split; small_macro was not retrained and previous small_macro findings are unchanged.',
            'Macro-F1 threshold rule and NLL temperature protocol are identical to the previous capacity wave and selected only on the four calib sequences (02/04/09/10 own calib frames); pooled-F1 thresholds are secondary controls only. Holdout frames never participate in selection.',
            'MOT17-05-FRCNN (640x480, 837 frames) is completely unseen: no train or calib rows and no threshold/temperature selection rows; it is the resolution-domain-shift test under fixed1920.',
            'Single fixed temporal split per sequence; new seeds 435/436 vary initialization/shuffling only; combined four-seed statistics mix two quoted seeds (433/434) from the previous artifact and two new seeds; no repeated-split uncertainty estimates.',
            'Proposal matching is single-frame IoU>=0.5 confidence-greedy one-to-one; duplicate/unmatched detections are FP; results do not establish tracking or association performance.',
            'Thresholds are transferred from 02/04/09/10 calib to all holdout sequences including unseen 05 without target-domain reselection; discrete 0.01 threshold grid.',
            'Calibration head and raw detector threshold are advisory-only and effect-free; no execution path is invoked.',
            'Seeds 433/434 previous large_macro numbers and checkpoint SHAs are quoted from artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102/aggregate.json (SHA-256 60cffef43ec7300ce9b72d733a797b4cb21e257e13f31463207663c804b4bc77, verified) and were not recomputed in this wave.',
            'MOT17-09-FRCNN contains very few negative proposals, so AUROC estimates are high variance.',
            'Raw frames, GT annotations and detector proposal files remain private; only temporary remote uploads occurred and were deleted, and only hashes/counts/metrics are recorded. No GitHub publishing is performed by this runner.',
            'Results apply to MOT17 FRCNN proposal classification in this protocol and do not establish generalization to other detectors, datasets, tracking metrics, or deployment authorization.',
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
            'pooled_f1_threshold_control': e.get('pooled_f1_threshold_control'),
        } for e in runs],
        'summary_table': summary_table,
        'seed_stability': seed_stability,
        'mot17_10_replication': ten_analysis,
        'domain_shift_05': domain_shift_05,
        'gate': agg['gate'],
        'four_seed_thresholds': (four or {}).get('thresholds'),
        'queue': {'digest': qst['digest'], 'revision': qst['plan']['revision'], 'lease_count': len(qst['leases']), 'our_leases': len(our_leases), 'leases_clear_of_owner': queue_info['leases_clear_of_owner'], 'our_tasks': queue_info['our_tasks']},
        'reference_sha_checks': reference_sha_checks,
        'previous_checkpoint_file_checks': prev_ckpt_checks,
        'previous_seed_mean_reproduction': prev_mean_reproduction,
        'embedded_quote_consistency': quote_consistency,
        'raw_baseline_consistency': raw_consistency,
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)


if __name__ == '__main__':
    main()
