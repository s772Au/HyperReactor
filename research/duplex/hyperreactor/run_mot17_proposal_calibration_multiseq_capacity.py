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
OWNER = 'codex-mot17-multiseq2-20270102'
GROUP = 'model-training'
SCRIPT = ROOT / 'mot17_proposal_calibration_multiseq_capacity.py'
BASE = '/tmp/hr-mot17-multiseq2-20270102'
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'seed': 433},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'seed': 434},
}
ARTIFACT_ROOT = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102'
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-capacity/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-capacity.aggregate/1'
VARIANTS = ['small_macro', 'large_macro']
REQUIRED_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall']
REQUIRED_GROUPS = ['seen_seq_holdouts', 'unseen_05', 'all']
ALL_GROUPS = ['seen_seq_holdouts', 'unseen_05', 'all', 'prior_transfer_scope_04_05_09_10', 'prior_same_resolution_04_09_10']
THRESHOLD_RULE = 'macro_f1_calib_4seq'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
EXPECTED_ARCH = {
    'small_macro': {'description': 'MLP 7->16->8->1', 'hidden_sizes': [16, 8], 'layers': ['Linear(7,16)', 'GELU', 'Linear(16,8)', 'GELU', 'Linear(8,1)'], 'parameter_count': 273},
    'large_macro': {'description': 'MLP 7->64->32->1', 'hidden_sizes': [64, 32], 'layers': ['Linear(7,64)', 'GELU', 'Linear(64,32)', 'GELU', 'Linear(32,1)'], 'parameter_count': 2625},
}
PREV_MULTISEQ_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ-WAVE-20270102/aggregate.json'
PREV_MULTISEQ_AGG_SHA = 'e049d1eeef5eb4cf0d9c3b970bd94c55d7d930f4461898e9755ab703d8d7c41c'
TRANSFER_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-TRANSFER-WAVE-20270102/aggregate.json'
TRANSFER_AGG_SHA = '70069c56a280a7d35ed02c77e0dd5af66d6d4265e41152a69dd92198ffe1bb4a'
CALIB_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-WAVE-20270102/aggregate.json'
CALIB_AGG_SHA = '443bfd9f0072354fa1d69d2d8862a6b558d88b8fedfff7e59845bca671fce60b'
QUEUE_LOCK = threading.Lock()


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
    ckpt_paths = {v: local / f'mot17-proposal-multiseq2-seed{seed}-{v}.pt' for v in VARIANTS}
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
        errors.append(f"variants mismatch: payload={payload.get('variants')!r}")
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
    prev_ref = refs.get('previous_multiseq_fixed1920', {})
    if prev_ref.get('quoted') is not True:
        errors.append('previous_multiseq_fixed1920.quoted is not True')
    if prev_ref.get('threshold_rule') != 'pooled_f1':
        errors.append('previous_multiseq_fixed1920.threshold_rule is not pooled_f1')
    if prev_ref.get('source_artifact', {}).get('sha256') != PREV_MULTISEQ_AGG_SHA:
        errors.append('previous_multiseq_fixed1920 source sha mismatch')
    if len(prev_ref.get('per_sequence_seed_mean', {})) != 5:
        errors.append('previous_multiseq_fixed1920 per-sequence seed mean missing sequences')
    transfer_ref = refs.get('existing_02_only_transfer', {})
    if transfer_ref.get('quoted') is not True:
        errors.append('existing_02_only_transfer.quoted is not True')
    if not isinstance(transfer_ref.get('per_sequence_seed_mean'), dict):
        errors.append('existing_02_only_transfer.per_sequence_seed_mean missing')
    if not isinstance(payload.get('architecture', {}).get('small_macro'), dict) or not isinstance(payload.get('architecture', {}).get('large_macro'), dict):
        errors.append('top-level architecture missing')
    ckpt_verify = {}
    raw_thresholds = []
    for v in VARIANTS:
        detail = payload.get('variants_detail', {}).get(v, {})
        ck = detail.get('checkpoint', {})
        arch = detail.get('architecture', {})
        expected_arch = EXPECTED_ARCH[v]
        for key, expected in expected_arch.items():
            if arch.get(key) != expected:
                errors.append(f'{v}: architecture {key} mismatch: {arch.get(key)!r}')
        if payload.get('architecture', {}).get(v) != arch:
            errors.append(f'{v}: top-level architecture differs from variant detail')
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
        if ck.get('feature_names') != FEATURE_NAMES:
            errors.append(f'{v}: checkpoint feature_names mismatch')
        if ck.get('architecture') != arch:
            errors.append(f'{v}: checkpoint architecture differs from detail')
        if ck.get('normalization', {}).get('variant') != 'fixed1920' or detail.get('normalization', {}).get('variant') != 'fixed1920':
            errors.append(f'{v}: checkpoint normalization is not fixed1920')
        if ck.get('threshold_rule') != THRESHOLD_RULE:
            errors.append(f'{v}: checkpoint threshold_rule mismatch')
        temp = payload.get('temperature', {}).get(v)
        thr = payload.get('threshold', {}).get(v)
        raw_thr = payload.get('raw_threshold', {}).get(v)
        raw_thresholds.append(raw_thr)
        sel = detail.get('calibration_selection', {})
        if sel.get('holdout_used_for_selection') is not False:
            errors.append(f'{v}: holdout_used_for_selection is not False')
        if sel.get('threshold_rule') != THRESHOLD_RULE:
            errors.append(f'{v}: calibration threshold_rule mismatch')
        if sel.get('temperature', {}).get('selected') != temp:
            errors.append(f'{v}: temperature alias mismatch')
        head_sel = sel.get('head_threshold', {})
        raw_sel = sel.get('raw_detector_threshold', {})
        if head_sel.get('rule') != THRESHOLD_RULE:
            errors.append(f'{v}: head threshold rule mismatch')
        if head_sel.get('selected') != thr:
            errors.append(f'{v}: threshold alias mismatch')
        if raw_sel.get('rule') != THRESHOLD_RULE:
            errors.append(f'{v}: raw threshold rule mismatch')
        if raw_sel.get('selected') != raw_thr:
            errors.append(f'{v}: raw_threshold alias mismatch')
        for key in ('macro_calib', 'pooled_calib_at_selected_threshold'):
            if not isinstance(head_sel.get(key), dict):
                errors.append(f'{v}: head_threshold.{key} missing')
        for key in ('macro_calib', 'pooled_calib_at_selected_threshold'):
            if not isinstance(raw_sel.get(key), dict):
                errors.append(f'{v}: raw_detector_threshold.{key} missing')
        pooled_ctrl = sel.get('pooled_f1_threshold_control', {})
        pooled_head_sel = pooled_ctrl.get('head_threshold', {})
        pooled_raw_sel = pooled_ctrl.get('raw_detector_threshold', {})
        pooled_head = pooled_head_sel.get('selected')
        pooled_raw = pooled_raw_sel.get('selected')
        if not isinstance(pooled_head, (int, float)) or not (0.05 <= float(pooled_head) <= 1.0):
            errors.append(f'{v}: pooled head threshold invalid {pooled_head!r}')
        if not isinstance(pooled_raw, (int, float)) or not (0.05 <= float(pooled_raw) <= 1.0):
            errors.append(f'{v}: pooled raw threshold invalid {pooled_raw!r}')
        if detail.get('pooled_f1_threshold_control') != {'head_threshold': pooled_head, 'raw_detector_threshold': pooled_raw}:
            errors.append(f'{v}: variant pooled_f1_threshold_control mismatch')
        if payload.get('pooled_f1_threshold_control', {}).get(v) != detail.get('pooled_f1_threshold_control'):
            errors.append(f'{v}: top-level pooled_f1_threshold_control mismatch')
        if detail.get('temperature') != temp or detail.get('threshold') != thr or detail.get('raw_threshold') != raw_thr:
            errors.append(f'{v}: variant temperature/threshold mismatch')
        if ck.get('temperature') != temp or ck.get('threshold') != thr or ck.get('raw_threshold') != raw_thr:
            errors.append(f'{v}: checkpoint temperature/threshold metadata mismatch')
        if ck.get('pooled_f1_head_threshold') != pooled_head or ck.get('pooled_f1_raw_threshold') != pooled_raw:
            errors.append(f'{v}: checkpoint pooled threshold metadata mismatch')
        if not (temp and 0.5 <= float(temp) <= 3.0):
            errors.append(f'{v}: temperature out of grid {temp!r}')
        if not (thr and 0.05 <= float(thr) <= 1.0):
            errors.append(f'{v}: threshold out of grid {thr!r}')
        if not (raw_thr and 0.05 <= float(raw_thr) <= 1.0):
            errors.append(f'{v}: raw threshold out of grid {raw_thr!r}')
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
            if 'raw_auroc_threshold_independent' not in ent:
                errors.append(f'{v}/{seq}: missing raw_auroc_threshold_independent')
            elif ent.get('raw_detector_baseline', {}).get('auroc') != ent.get('raw_auroc_threshold_independent'):
                errors.append(f'{v}/{seq}: raw AUROC vs threshold-independent mismatch')
            if ent.get('head', {}).get('threshold') != thr:
                errors.append(f'{v}/{seq}: head metric threshold differs from selected threshold')
            if ent.get('raw_detector_baseline', {}).get('threshold') != raw_thr:
                errors.append(f'{v}/{seq}: raw metric threshold differs from selected raw threshold')
            for ctrl_key, expected_thr in (('head_pooled_threshold_control', pooled_head), ('raw_pooled_threshold_control', pooled_raw)):
                ctrl = ent.get(ctrl_key, {})
                miss = [k for k in REQUIRED_METRICS if k not in ctrl]
                if miss:
                    errors.append(f'{v}/{seq}/{ctrl_key} missing metrics: ' + ','.join(miss))
                if ctrl.get('threshold') != expected_thr:
                    errors.append(f'{v}/{seq}/{ctrl_key} threshold mismatch')
        agg = metrics.get('aggregation', {})
        for grp in REQUIRED_GROUPS:
            gent = agg.get(grp, {})
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    if not isinstance(gent.get(aggname, {}).get(branch), dict):
                        errors.append(f'{v}/{grp}/{aggname}/{branch} missing')
            ctrl_g = gent.get('pooled_threshold_control', {})
            if ctrl_g.get('thresholds', {}).get('head_threshold') != pooled_head:
                errors.append(f'{v}/{grp}: control head threshold mismatch')
            if ctrl_g.get('thresholds', {}).get('raw_detector_threshold') != pooled_raw:
                errors.append(f'{v}/{grp}: control raw threshold mismatch')
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    if not isinstance(ctrl_g.get(aggname, {}).get(branch), dict):
                        errors.append(f'{v}/{grp}/pooled_threshold_control/{aggname}/{branch} missing')
        controls = metrics.get('pooled_threshold_control', {})
        if controls.get('thresholds', {}).get('head_threshold') != pooled_head or controls.get('thresholds', {}).get('raw_detector_threshold') != pooled_raw:
            errors.append(f'{v}: metrics.pooled_threshold_control thresholds mismatch')
        for grp in REQUIRED_GROUPS:
            if not isinstance(controls.get('aggregation', {}).get(grp), dict):
                errors.append(f'{v}: metrics.pooled_threshold_control aggregation missing {grp}')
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
    if len(set(raw_thresholds)) > 1:
        errors.append(f'raw_threshold differs across capacity variants: {raw_thresholds!r}')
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
            st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for multiseq capacity/threshold wave seeds 433/434')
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
        upload_plan = [('scripts/mot17_proposal_calibration_multiseq_capacity.py', SCRIPT)]
        put(sftp, SCRIPT, remote + '/scripts/mot17_proposal_calibration_multiseq_capacity.py')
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
            f'python3 -u scripts/mot17_proposal_calibration_multiseq_capacity.py '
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
        remote_out_names = ['result.json', 'result_small_macro.pt', 'result_large_macro.pt']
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
            downloads.append((f'result_{v}.pt', f'mot17-proposal-multiseq2-seed{seed}-{v}.pt'))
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


def extract_previous_fixed1920(prev_agg):
    per_seed = {}
    for r in prev_agg.get('runs', []):
        pay = r.get('result', {})
        v = pay.get('variants_detail', {}).get('fixed1920', {})
        if not v:
            continue
        pseq = {}
        for seq in SEQUENCES:
            h = v['metrics']['per_sequence'][seq]['head']
            raw = v['metrics']['per_sequence'][seq]['raw_detector_baseline']
            pseq[seq] = {
                'head': metric_subset(h),
                'raw_detector_baseline': metric_subset(raw),
                'head_threshold': h.get('threshold'),
                'raw_threshold': raw.get('threshold'),
            }
        per_seed[str(r.get('seed'))] = {
            'temperature': v.get('temperature'),
            'head_threshold': v.get('threshold'),
            'raw_threshold': v.get('raw_threshold'),
            'per_sequence': pseq,
        }
    sm = prev_agg.get('seed_mean', {}).get('fixed1920', {})
    per_seq = {}
    for seq in SEQUENCES:
        ent = sm.get('per_sequence', {}).get(seq, {})
        per_seq[seq] = {
            'head': metric_subset(ent.get('head', {})),
            'raw_detector_baseline': metric_subset(ent.get('raw_detector_baseline', {})),
            'head_auroc_threshold_independent': ent.get('head_auroc_threshold_independent'),
        }
    groups = {}
    for grp, gent in sm.get('aggregation', {}).items():
        groups[grp] = {
            'sequences': gent.get('sequences'), 'sequence_count': gent.get('sequence_count'),
            'pooled': {'head': metric_subset(gent['pooled']['head']), 'raw_detector_baseline': metric_subset(gent['pooled']['raw_detector_baseline'])},
            'macro': {'head': metric_subset(gent['macro']['head']), 'raw_detector_baseline': metric_subset(gent['macro']['raw_detector_baseline'])},
        }
    return {
        'schema': prev_agg.get('schema'), 'wave': prev_agg.get('wave'),
        'seeds': sorted(per_seed.keys()), 'per_seed': per_seed,
        'per_sequence_seed_mean': per_seq, 'aggregation_seed_mean': groups,
    }


def baseline_for_seq(seq, refs):
    transfer = refs.get('existing_02_only_transfer', {})
    same_seq = refs.get('existing_02_only_same_sequence_holdout', {})
    if seq == 'MOT17-02-FRCNN':
        return {
            'quoted': True, 'scope': 'existing_02_only_same_sequence_holdout',
            'source': same_seq.get('source_artifact'),
            'head': metric_subset(same_seq.get('head', {})),
            'raw_detector_baseline': metric_subset(same_seq.get('raw_detector_baseline', {})),
        }
    ent = transfer.get('per_sequence_seed_mean', {}).get(seq)
    if not ent:
        return None
    return {
        'quoted': True, 'scope': 'existing_02_only_transfer',
        'source': transfer.get('source_artifact'),
        'head': metric_subset(ent.get('head', {})),
        'raw_detector_baseline': metric_subset(ent.get('raw_detector_baseline', {})),
    }


def baseline_for_group(grp, refs):
    transfer = refs.get('existing_02_only_transfer', {})
    groups = transfer.get('aggregation_seed_mean', {})
    if grp == 'prior_transfer_scope_04_05_09_10' and groups.get('all_sequences'):
        b = groups['all_sequences']
        return {
            'scope': 'existing_02_only_transfer.all_sequences', 'quoted': True,
            'head': {'macro': metric_subset(b['head']['macro']), 'pooled': metric_subset(b['head']['pooled'])},
            'raw_detector_baseline': {'macro': metric_subset(b['raw_detector_baseline']['macro']), 'pooled': metric_subset(b['raw_detector_baseline']['pooled'])},
        }
    if grp == 'prior_same_resolution_04_09_10' and groups.get('same_resolution_1920x1080'):
        b = groups['same_resolution_1920x1080']
        return {
            'scope': 'existing_02_only_transfer.same_resolution_1920x1080', 'quoted': True,
            'head': {'macro': metric_subset(b['head']['macro']), 'pooled': metric_subset(b['head']['pooled'])},
            'raw_detector_baseline': {'macro': metric_subset(b['raw_detector_baseline']['macro']), 'pooled': metric_subset(b['raw_detector_baseline']['pooled'])},
        }
    if grp == 'unseen_05':
        ent = transfer.get('per_sequence_seed_mean', {}).get('MOT17-05-FRCNN')
        if ent:
            b = metric_subset(ent['head'])
            br = metric_subset(ent['raw_detector_baseline'])
            return {
                'scope': 'existing_02_only_transfer.MOT17-05-FRCNN', 'quoted': True,
                'head': {'macro': b, 'pooled': b},
                'raw_detector_baseline': {'macro': br, 'pooled': br},
            }
    return None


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


def build_comparison(seed_mean, refs, payloads, prev):
    if not seed_mean or len(seed_mean) != len(VARIANTS):
        return None, None
    per_seed_thresholds = {v: {} for v in VARIANTS}
    for p in payloads:
        for v in VARIANTS:
            det = p['variants_detail'][v]
            per_seed_thresholds[v][str(p['seed'])] = {
                'temperature': det['temperature'],
                'head_threshold': det['threshold'],
                'raw_threshold': det['raw_threshold'],
                'pooled_f1_head_threshold': det['pooled_f1_threshold_control']['head_threshold'],
                'pooled_f1_raw_threshold': det['pooled_f1_threshold_control']['raw_detector_threshold'],
            }

    dims = {}
    for p in payloads:
        for seq, ent in p.get('splits', {}).get('per_sequence', {}).items():
            dims[seq] = {
                'imWidth': ent.get('imWidth'), 'imHeight': ent.get('imHeight'),
                'seqLength': ent.get('seqLength'), 'holdout': ent.get('holdout'),
            }

    table_per_seq = {}
    for seq in SEQUENCES:
        small = metric_subset(seed_mean['small_macro']['per_sequence'][seq]['head'])
        large = metric_subset(seed_mean['large_macro']['per_sequence'][seq]['head'])
        raw = metric_subset(seed_mean['small_macro']['per_sequence'][seq]['raw_detector_baseline'])
        raw_large = metric_subset(seed_mean['large_macro']['per_sequence'][seq]['raw_detector_baseline'])
        prev_seq = prev['per_sequence_seed_mean'].get(seq, {})
        prev_head = metric_subset(prev_seq.get('head', {}))
        prev_raw = metric_subset(prev_seq.get('raw_detector_baseline', {}))
        base = baseline_for_seq(seq, refs)
        dim = dims.get(seq, {})
        row = {
            'imWidth': dim.get('imWidth'),
            'imHeight': dim.get('imHeight'),
            'seqLength': dim.get('seqLength'),
            'holdout_frames': dim.get('holdout'),
            'resolution_differs_from_fixed1920': bool(dim.get('imWidth') is not None and (dim.get('imWidth'), dim.get('imHeight')) != (1920, 1080)),
            'raw': raw,
            'raw_metrics_identical_across_capacities': raw == raw_large,
            'small_macro_seed_mean': small,
            'large_macro_seed_mean': large,
            'small_macro_per_seed': seed_mean['small_macro']['per_sequence'][seq]['head_per_seed'],
            'large_macro_per_seed': seed_mean['large_macro']['per_sequence'][seq]['head_per_seed'],
            'previous_multiseq_fixed1920_quoted': {
                'quoted': True, 'threshold_rule': 'pooled_f1', 'seeds': ['431', '432'],
                'seed_mean_head': prev_head, 'seed_mean_raw': prev_raw,
                'per_seed': {
                    seed: {
                        'head': prev['per_seed'][seed]['per_sequence'][seq]['head'],
                        'raw_detector_baseline': prev['per_seed'][seed]['per_sequence'][seq]['raw_detector_baseline'],
                        'head_threshold': prev['per_seed'][seed]['per_sequence'][seq]['head_threshold'],
                    } for seed in prev['per_seed']
                },
            },
            'existing_02_only_baseline': base,
            'delta_small_macro_minus_raw': delta(small, raw),
            'delta_large_macro_minus_raw': delta(large, raw),
            'delta_small_macro_minus_previous_multiseq_fixed1920': delta(small, prev_head),
            'delta_large_macro_minus_previous_multiseq_fixed1920': delta(large, prev_head),
            'delta_previous_multiseq_fixed1920_minus_raw': delta(prev_head, raw),
            'delta_small_macro_minus_large_macro': delta(small, large),
            'delta_small_macro_minus_existing_02only_head': delta(small, base['head']) if base else None,
            'delta_large_macro_minus_existing_02only_head': delta(large, base['head']) if base else None,
            'head_thresholds_per_seed': {v: {seed: per_seed_thresholds[v][seed]['head_threshold'] for seed in per_seed_thresholds[v]} for v in VARIANTS},
            'raw_thresholds_per_seed': {v: {seed: per_seed_thresholds[v][seed]['raw_threshold'] for seed in per_seed_thresholds[v]} for v in VARIANTS},
            'pooled_threshold_rule_control': {
                v: {
                    'head': metric_subset(seed_mean[v]['per_sequence'][seq]['head_pooled_threshold_control']),
                    'raw_detector_baseline': metric_subset(seed_mean[v]['per_sequence'][seq]['raw_pooled_threshold_control']),
                } for v in VARIANTS
            },
            'delta_head_f1_macro_minus_pooled_threshold_rule': {
                v: float(metric_subset(seed_mean[v]['per_sequence'][seq]['head'])['f1'] - metric_subset(seed_mean[v]['per_sequence'][seq]['head_pooled_threshold_control'])['f1'])
                for v in VARIANTS
            },
        }
        table_per_seq[seq] = row

    table_groups = {}
    for grp in ALL_GROUPS:
        if grp not in seed_mean['small_macro']['aggregation']:
            continue
        g_small = seed_mean['small_macro']['aggregation'][grp]
        g_large = seed_mean['large_macro']['aggregation'][grp]
        g_prev = prev['aggregation_seed_mean'].get(grp)
        base_g = baseline_for_group(grp, refs)
        grow = {'sequences': g_small.get('sequences'), 'sequence_count': g_small.get('sequence_count')}
        for aggname in ('pooled', 'macro'):
            s = metric_subset(g_small[aggname]['head'])
            l = metric_subset(g_large[aggname]['head'])
            r = metric_subset(g_small[aggname]['raw_detector_baseline'])
            ph = metric_subset(g_prev[aggname]['head']) if g_prev else None
            pr = metric_subset(g_prev[aggname]['raw_detector_baseline']) if g_prev else None
            grow[aggname] = {
                'raw': r,
                'small_macro_seed_mean': s,
                'large_macro_seed_mean': l,
                'previous_multiseq_fixed1920_quoted': {'head': ph, 'raw_detector_baseline': pr, 'threshold_rule': 'pooled_f1'} if g_prev else None,
                'existing_02_only_baseline': None,
                'delta_small_macro_minus_raw': delta(s, r),
                'delta_large_macro_minus_raw': delta(l, r),
                'delta_small_macro_minus_previous_multiseq_fixed1920': delta(s, ph) if ph else None,
                'delta_large_macro_minus_previous_multiseq_fixed1920': delta(l, ph) if ph else None,
                'delta_previous_multiseq_fixed1920_minus_raw': delta(ph, r) if ph else None,
                'delta_small_macro_minus_large_macro': delta(s, l),
                'pooled_threshold_rule_control': {
                    v: {
                        'head': metric_subset(seed_mean[v]['aggregation'][grp]['pooled_threshold_control'][aggname]['head']),
                        'raw_detector_baseline': metric_subset(seed_mean[v]['aggregation'][grp]['pooled_threshold_control'][aggname]['raw_detector_baseline']),
                    } for v in VARIANTS
                },
            }
            if base_g:
                bg = base_g['head'][aggname]
                bgr = base_g['raw_detector_baseline'][aggname]
                grow[aggname]['existing_02_only_baseline'] = {'scope': base_g['scope'], 'head': bg, 'raw_detector_baseline': bgr}
                grow[aggname]['delta_small_macro_minus_existing_02only_head'] = delta(s, bg)
                grow[aggname]['delta_large_macro_minus_existing_02only_head'] = delta(l, bg)
                grow[aggname]['delta_raw_minus_existing_02only_raw'] = delta(r, bgr)
            else:
                grow[aggname]['baseline_note'] = 'No directly comparable 02-only aggregate for this group; 02 baseline is same-sequence holdout only.'
        table_groups[grp] = grow

    def summarize_scope(seqs):
        out = {}
        for v in VARIANTS:
            counts = {
                'vs_new_raw_f1_better': 0, 'vs_new_raw_f1_worse': 0,
                'vs_new_raw_auroc_better': 0, 'vs_new_raw_auroc_worse': 0,
                'vs_previous_fixed1920_f1_better': 0, 'vs_previous_fixed1920_f1_worse': 0,
                'vs_existing_02only_head_f1_better': 0, 'vs_existing_02only_head_f1_worse': 0,
            }
            for seq in seqs:
                h = metric_subset(seed_mean[v]['per_sequence'][seq]['head'])
                raw = metric_subset(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline'])
                counts['vs_new_raw_f1_better'] += int(h['f1'] > raw['f1'])
                counts['vs_new_raw_f1_worse'] += int(h['f1'] < raw['f1'])
                counts['vs_new_raw_auroc_better'] += int(h['auroc'] > raw['auroc'])
                counts['vs_new_raw_auroc_worse'] += int(h['auroc'] < raw['auroc'])
                ph = metric_subset(prev['per_sequence_seed_mean'].get(seq, {}).get('head', {}))
                if ph:
                    counts['vs_previous_fixed1920_f1_better'] += int(h['f1'] > ph['f1'])
                    counts['vs_previous_fixed1920_f1_worse'] += int(h['f1'] < ph['f1'])
                base = baseline_for_seq(seq, refs)
                if base:
                    counts['vs_existing_02only_head_f1_better'] += int(h['f1'] > base['head']['f1'])
                    counts['vs_existing_02only_head_f1_worse'] += int(h['f1'] < base['head']['f1'])
            out[v] = counts
        return out

    summary_counts = {
        'seen_seq_holdouts_02_04_09_10': summarize_scope(SEEN_HOLDOUT),
        'transfer_sequences_04_05_09_10': summarize_scope(['MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']),
        'unseen_05': summarize_scope(UNSEEN),
    }

    threshold_rule_effect = {
        'note': 'Primary macro-F1 rule versus pooled-F1 control. Selection thresholds are per seed/variant; per-sequence and group metrics are seed means for this wave. Primary holdout metrics always use macro-F1 thresholds.',
        'selection_thresholds_per_seed': {
            str(p['seed']): {
                v: {
                    'temperature': p['variants_detail'][v]['temperature'],
                    'macro_head_threshold': p['variants_detail'][v]['threshold'],
                    'pooled_head_threshold': p['variants_detail'][v]['pooled_f1_threshold_control']['head_threshold'],
                    'delta_head_threshold_macro_minus_pooled': float(p['variants_detail'][v]['threshold'] - p['variants_detail'][v]['pooled_f1_threshold_control']['head_threshold']),
                    'macro_raw_threshold': p['variants_detail'][v]['raw_threshold'],
                    'pooled_raw_threshold': p['variants_detail'][v]['pooled_f1_threshold_control']['raw_detector_threshold'],
                    'delta_raw_threshold_macro_minus_pooled': float(p['variants_detail'][v]['raw_threshold'] - p['variants_detail'][v]['pooled_f1_threshold_control']['raw_detector_threshold']),
                    'calib_head_macro_f1_at_macro_threshold': p['variants_detail'][v]['calibration_selection']['head_threshold']['macro_calib']['macro_f1'],
                    'calib_head_pooled_f1_at_macro_threshold': p['variants_detail'][v]['calibration_selection']['head_threshold']['pooled_calib_at_selected_threshold']['f1'],
                    'calib_head_pooled_f1_at_pooled_threshold': p['variants_detail'][v]['calibration_selection']['pooled_f1_threshold_control']['head_threshold']['pooled_calib']['f1'],
                    'calib_head_macro_f1_at_pooled_threshold': p['variants_detail'][v]['calibration_selection']['pooled_f1_threshold_control']['head_threshold']['macro_calib_at_selected_threshold']['macro_f1'],
                } for v in VARIANTS
            } for p in payloads
        },
        'per_sequence_seed_mean': {
            v: {
                seq: {
                    'head_macro_rule': metric_subset(seed_mean[v]['per_sequence'][seq]['head']),
                    'head_pooled_rule_control': metric_subset(seed_mean[v]['per_sequence'][seq]['head_pooled_threshold_control']),
                    'delta_head_macro_minus_pooled': delta(metric_subset(seed_mean[v]['per_sequence'][seq]['head']), metric_subset(seed_mean[v]['per_sequence'][seq]['head_pooled_threshold_control'])),
                    'raw_macro_rule': metric_subset(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']),
                    'raw_pooled_rule_control': metric_subset(seed_mean[v]['per_sequence'][seq]['raw_pooled_threshold_control']),
                    'delta_raw_macro_minus_pooled': delta(metric_subset(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']), metric_subset(seed_mean[v]['per_sequence'][seq]['raw_pooled_threshold_control'])),
                } for seq in SEQUENCES
            } for v in VARIANTS
        },
        'group_head_f1': {
            v: {
                grp: {
                    'pooled_aggregation': {
                        'macro_rule': float(seed_mean[v]['aggregation'][grp]['pooled']['head']['f1']),
                        'pooled_rule_control': float(seed_mean[v]['aggregation'][grp]['pooled_threshold_control']['pooled']['head']['f1']),
                        'delta': float(seed_mean[v]['aggregation'][grp]['pooled']['head']['f1'] - seed_mean[v]['aggregation'][grp]['pooled_threshold_control']['pooled']['head']['f1']),
                    },
                    'macro_aggregation': {
                        'macro_rule': float(seed_mean[v]['aggregation'][grp]['macro']['head']['f1']),
                        'pooled_rule_control': float(seed_mean[v]['aggregation'][grp]['pooled_threshold_control']['macro']['head']['f1']),
                        'delta': float(seed_mean[v]['aggregation'][grp]['macro']['head']['f1'] - seed_mean[v]['aggregation'][grp]['pooled_threshold_control']['macro']['head']['f1']),
                    },
                } for grp in seed_mean[v]['aggregation']
            } for v in VARIANTS
        },
    }

    def current_seed_values(seq, v, field, branch='head', source='main'):
        vals = {}
        for p in payloads:
            if source == 'main':
                m = p['per_sequence_metrics'][v][seq][branch]
            else:
                m = p['variants_detail'][v]['metrics']['per_sequence'][seq]['head_pooled_threshold_control' if branch == 'head' else 'raw_pooled_threshold_control']
            vals[str(p['seed'])] = float(m[field])
        return vals

    seed_stability = {
        'note': 'Cross-seed spread of head metrics for seeds 433/434 (this wave) and quoted seeds 431/432 (previous fixed1920, pooled threshold rule). Range = max-min across the two seeds.',
        'head_f1': {
            v: {
                seq: {
                    **current_seed_values(seq, v, 'f1'),
                    'range': _range(current_seed_values(seq, v, 'f1').values()),
                    'mean': _mean(current_seed_values(seq, v, 'f1').values()),
                } for seq in SEQUENCES
            } for v in VARIANTS
        },
        'head_auroc': {
            v: {
                seq: {
                    **current_seed_values(seq, v, 'auroc'),
                    'range': _range(current_seed_values(seq, v, 'auroc').values()),
                    'mean': _mean(current_seed_values(seq, v, 'auroc').values()),
                } for seq in SEQUENCES
            } for v in VARIANTS
        },
        'head_f1_previous_multiseq_fixed1920_quoted': {
            seq: {
                **{seed: float(prev['per_seed'][seed]['per_sequence'][seq]['head']['f1']) for seed in prev['per_seed']},
                'range': _range([float(prev['per_seed'][seed]['per_sequence'][seq]['head']['f1']) for seed in prev['per_seed']]),
            } for seq in SEQUENCES
        },
        'head_thresholds': {
            v: {
                **{seed: per_seed_thresholds[v][seed]['head_threshold'] for seed in per_seed_thresholds[v]},
                'range': _range([per_seed_thresholds[v][seed]['head_threshold'] for seed in per_seed_thresholds[v]]),
            } for v in VARIANTS
        },
        'head_thresholds_previous_multiseq_fixed1920_quoted': {
            '431': 0.18, '432': 0.27, 'range': 0.09,
        },
        'raw_thresholds': {
            v: {
                **{seed: per_seed_thresholds[v][seed]['raw_threshold'] for seed in per_seed_thresholds[v]},
                'range': _range([per_seed_thresholds[v][seed]['raw_threshold'] for seed in per_seed_thresholds[v]]),
            } for v in VARIANTS
        },
    }
    for v in VARIANTS:
        seed_stability['head_f1'][v]['max_range_across_sequences'] = float(max(
            seed_stability['head_f1'][v][seq]['range'] for seq in SEQUENCES
        ))
        seed_stability['head_auroc'][v]['max_range_across_sequences'] = float(max(
            seed_stability['head_auroc'][v][seq]['range'] for seq in SEQUENCES
        ))

    ten_raw = seed_mean['small_macro']['per_sequence']['MOT17-10-FRCNN']['raw_detector_baseline']
    ten_analysis = {
        'sequence': 'MOT17-10-FRCNN',
        'holdout_frames': dims.get('MOT17-10-FRCNN', {}).get('holdout'),
        'raw_f1': float(ten_raw['f1']),
        'raw_auroc': float(ten_raw['auroc']),
        'small_macro': {
            'seed_mean_f1': float(seed_mean['small_macro']['per_sequence']['MOT17-10-FRCNN']['head']['f1']),
            'per_seed_f1': {str(p['seed']): float(p['per_sequence_metrics']['small_macro']['MOT17-10-FRCNN']['head']['f1']) for p in payloads},
            'per_seed_threshold': {str(p['seed']): float(p['threshold']['small_macro']) for p in payloads},
            'both_seeds_ge_raw_f1': all(float(p['per_sequence_metrics']['small_macro']['MOT17-10-FRCNN']['head']['f1']) >= float(ten_raw['f1']) - 1e-12 for p in payloads),
        },
        'large_macro': {
            'seed_mean_f1': float(seed_mean['large_macro']['per_sequence']['MOT17-10-FRCNN']['head']['f1']),
            'per_seed_f1': {str(p['seed']): float(p['per_sequence_metrics']['large_macro']['MOT17-10-FRCNN']['head']['f1']) for p in payloads},
            'per_seed_threshold': {str(p['seed']): float(p['threshold']['large_macro']) for p in payloads},
            'both_seeds_ge_raw_f1': all(float(p['per_sequence_metrics']['large_macro']['MOT17-10-FRCNN']['head']['f1']) >= float(ten_raw['f1']) - 1e-12 for p in payloads),
        },
        'previous_multiseq_fixed1920_quoted': {
            'seed_mean_f1': float(prev['per_sequence_seed_mean']['MOT17-10-FRCNN']['head']['f1']),
            'per_seed_f1': {seed: float(prev['per_seed'][seed]['per_sequence']['MOT17-10-FRCNN']['head']['f1']) for seed in prev['per_seed']},
            'per_seed_threshold': {seed: float(prev['per_seed'][seed]['per_sequence']['MOT17-10-FRCNN']['head_threshold']) for seed in prev['per_seed']},
            'both_seeds_ge_raw_f1': all(float(prev['per_seed'][seed]['per_sequence']['MOT17-10-FRCNN']['head']['f1']) >= float(ten_raw['f1']) - 1e-12 for seed in prev['per_seed']),
        },
    }

    seq05_raw = metric_subset(seed_mean['small_macro']['per_sequence']['MOT17-05-FRCNN']['raw_detector_baseline'])
    seq05_small = metric_subset(seed_mean['small_macro']['per_sequence']['MOT17-05-FRCNN']['head'])
    seq05_large = metric_subset(seed_mean['large_macro']['per_sequence']['MOT17-05-FRCNN']['head'])
    b05 = baseline_for_seq('MOT17-05-FRCNN', refs)
    b05_head = b05['head'] if b05 else {}
    domain_shift_05 = {
        'sequence': 'MOT17-05-FRCNN',
        'native_resolution': '640x480 (837 frames, fully unseen)',
        'raw': seq05_raw,
        'small_macro_seed_mean': seq05_small,
        'large_macro_seed_mean': seq05_large,
        'existing_02_only_transfer_head_quoted': b05_head,
        'delta_small_macro_minus_raw': delta(seq05_small, seq05_raw),
        'delta_large_macro_minus_raw': delta(seq05_large, seq05_raw),
        'delta_small_macro_minus_large_macro': delta(seq05_small, seq05_large),
        'small_auroc_ge_raw_auroc': bool(seq05_small['auroc'] >= seq05_raw['auroc']),
        'large_auroc_ge_raw_auroc': bool(seq05_large['auroc'] >= seq05_raw['auroc']),
        'small_f1_ge_raw_f1': bool(seq05_small['f1'] >= seq05_raw['f1']),
        'large_f1_ge_raw_f1': bool(seq05_large['f1'] >= seq05_raw['f1']),
    }

    comparison = {
        'quoted': True,
        'note': 'Previous multi-sequence fixed1920 values (seeds 431/432, pooled-F1 thresholds) and existing 02-only baselines are quoted from prior local artifacts (verified by SHA in reference_sha_checks) and were not recomputed in this wave. Deltas are new minus baseline or head minus raw where labelled.',
        'baseline_sources': {
            'previous_multiseq_fixed1920': {'source_artifact': prev.get('wave'), 'aggregate': 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ-WAVE-20270102/aggregate.json', 'sha256': PREV_MULTISEQ_AGG_SHA},
            'existing_02_only_transfer': refs.get('existing_02_only_transfer', {}).get('source_artifact'),
            'existing_02_only_same_sequence_holdout': refs.get('existing_02_only_same_sequence_holdout', {}).get('source_artifact'),
        },
        'protocol_caveat': 'This wave and previous multi-sequence fixed1920 evaluate identical holdout frame ranges (02 401-600, 04 901-1050, 09 451-525, 10 501-654, 05 1-837) and share GT/det preprocessing. The comparison differs by seeds (433/434 vs 431/432), model capacity variants (small/large vs single small), and threshold rule (macro F1 vs pooled F1). Existing 02-only transfer evaluated MOT17-04/05/09/10 over full sequences; for 04/09/10 its frame range is larger than this wave holdout tail, so 02-only comparisons carry that caveat. 02 and 05 frames coincide.',
        'frame_range_caveat': 'Previous multiseq fixed1920: same holdout frames (no frame-range difference). Existing 02-only transfer (PR #1214): 04/09/10 full sequences vs this wave holdout tails; 02 same-sequence holdout and 05 full sequence coincide.',
        'per_sequence': table_per_seq,
        'groups': table_groups,
        'summary_counts': summary_counts,
        'threshold_rule_effect': threshold_rule_effect,
        'seed_stability': seed_stability,
        'mot17_10_recovery': ten_analysis,
        'domain_shift_05': domain_shift_05,
    }
    table = {
        'seed_mean_note': 'Unweighted mean across seeds available (433/434). The raw detector baseline is identical across seeds and capacities because raw thresholds are selected by the same macro-F1 rule on shared calib data.',
        'per_sequence': table_per_seq,
        'groups': table_groups,
        'thresholds_per_seed': per_seed_thresholds,
        'columns_f1_auroc': ['raw_f1', 'raw_auroc', 'small_macro_seed_mean_f1', 'small_macro_seed_mean_auroc', 'large_macro_seed_mean_f1', 'large_macro_seed_mean_auroc', 'previous_multiseq_fixed1920_quoted_f1', 'previous_multiseq_fixed1920_quoted_auroc', 'existing_02_only_baseline_f1', 'existing_02_only_baseline_auroc'],
        'quoted_previous_multiseq': {'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ-WAVE-20270102/aggregate.json', 'sha256': PREV_MULTISEQ_AGG_SHA, 'threshold_rule': 'pooled_f1', 'seeds': ['431', '432']},
    }
    return table, comparison


def build_checkpoint_assessments(payloads, seed_mean, runs):
    assessments = []
    if not payloads or len(seed_mean) != len(VARIANTS):
        return assessments
    seeds = sorted(int(p['seed']) for p in payloads)
    run_by_seed = {e.get('seed'): e for e in runs}
    for v in VARIANTS:
        checks = {}
        verified = len(payloads) == 2 and all(
            run_by_seed.get(seed, {}).get('returncode') == 0
            and (run_by_seed.get(seed, {}).get('checkpoints', {}).get(v, {}).get('exists') is True)
            and (run_by_seed.get(seed, {}).get('checkpoints', {}).get(v, {}).get('match') is True)
            for seed in seeds
        )
        checks['verified_artifacts_and_zero_returncodes'] = bool(verified)
        raw_f1 = {seq: float(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']['f1']) for seq in SEQUENCES}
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
        advisory = all(checks.values())
        assessments.append({
            'variant': v,
            'checkpoints': {
                str(seed): {
                    'file': f'mot17-proposal-multiseq2-seed{seed}-{v}.pt',
                    'sha256': run_by_seed.get(seed, {}).get('checkpoints', {}).get(v, {}).get('sha256'),
                } for seed in seeds
            },
            'status': 'advisory_candidate' if advisory else 'diagnostic_only',
            'rule': 'advisory_candidate only if all listed checks pass; otherwise diagnostic_only. Even an advisory_candidate remains advisory-only/effect-free, single-split, two-seed, private-data research evidence and is not a release or execution authorization.',
            'checks': checks,
            'evidence': {
                'mot17_10_raw_f1': raw_f1['MOT17-10-FRCNN'],
                'mot17_10_head_f1_per_seed': ten_f1,
                'seen_holdout_head_f1_seed_mean': {seq: float(seed_mean[v]['per_sequence'][seq]['head']['f1']) for seq in SEEN_HOLDOUT},
                'seen_holdout_raw_f1_seed_mean': {seq: float(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']['f1']) for seq in SEEN_HOLDOUT},
                'seen_holdout_head_auroc_seed_mean': {seq: float(seed_mean[v]['per_sequence'][seq]['head']['auroc']) for seq in SEEN_HOLDOUT},
                'seen_holdout_raw_auroc_seed_mean': {seq: float(seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']['auroc']) for seq in SEEN_HOLDOUT},
                'unseen_05_head_f1_seed_mean': head05,
                'unseen_05_raw_f1_seed_mean': raw05,
                'head_threshold_per_seed': {str(p['seed']): float(p['threshold'][v]) for p in payloads},
                'head_threshold_range': float(max(thr_vals) - min(thr_vals)),
            },
            'failed_checks': [k for k, ok in checks.items() if not ok],
            'note': 'Advisory assessment is a transparent post-run summary gate, not a promotion decision. Single fixed split, 2 seeds, private data, no tracking; any use is advisory-only and effect-free.',
        })
    return assessments


def main():
    started = time.perf_counter()
    started_unix = time.time()
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    for path, label in [(SCRIPT, 'capacity script'), (PREV_MULTISEQ_AGG, 'previous multiseq aggregate'), (TRANSFER_AGG, 'transfer aggregate'), (CALIB_AGG, 'calibration aggregate')]:
        if not path.exists():
            raise FileNotFoundError(f'{label} not found: {path}')
    for seq in SEQUENCES:
        for name in ('gt.txt', 'det.txt', 'seqinfo.ini'):
            path = SOURCE_FILES[seq][name]
            if not path.exists():
                raise FileNotFoundError(f'{seq}/{name} not found: {path}')
    reference_sha_checks = {
        'previous_multiseq_aggregate': {'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ-WAVE-20270102/aggregate.json', 'sha256': sha256_file(PREV_MULTISEQ_AGG), 'expected_sha256': PREV_MULTISEQ_AGG_SHA, 'match': sha256_file(PREV_MULTISEQ_AGG) == PREV_MULTISEQ_AGG_SHA},
        'transfer_aggregate': {'path': str(TRANSFER_AGG), 'sha256': sha256_file(TRANSFER_AGG), 'expected_sha256': TRANSFER_AGG_SHA, 'match': sha256_file(TRANSFER_AGG) == TRANSFER_AGG_SHA},
        'calibration_aggregate': {'path': str(CALIB_AGG), 'sha256': sha256_file(CALIB_AGG), 'expected_sha256': CALIB_AGG_SHA, 'match': sha256_file(CALIB_AGG) == CALIB_AGG_SHA},
    }
    prev_agg = json.loads(PREV_MULTISEQ_AGG.read_text(encoding='utf-8'))
    prev = extract_previous_fixed1920(prev_agg)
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
                    fp = local / f'mot17-proposal-multiseq2-seed{seed}-{v}.pt'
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
    refs = payloads[0].get('comparison_references') if payloads else None
    table, comparison = build_comparison(seed_mean, refs, payloads, prev) if refs else (None, None)
    checkpoint_assessments = build_checkpoint_assessments(payloads, seed_mean, runs)
    expected_refs = {
        'previous_multiseq_aggregate': PREV_MULTISEQ_AGG_SHA,
        'transfer_aggregate': TRANSFER_AGG_SHA,
        'calibration_aggregate': CALIB_AGG_SHA,
    }
    ref_sha_ok = all(reference_sha_checks[k]['match'] for k in expected_refs)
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
    wave_ok = bool(run_ok and len(seed_mean) == len(VARIANTS) and table is not None and comparison is not None and ref_sha_ok and queue_leases_released and queue_info['leases_clear_of_owner'])
    receipt_flags = [bool(entry.get('result', {}).get('contract', {}).get('receipt_order_strict') is True) for entry in runs]
    agg = {
        'schema': AGG_SCHEMA,
        'wave': 'MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102',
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
            'splits': {'per_sequence': EXPECTED_SPLITS, 'note': 'train/calib merged over 02/04/09/10; MOT17-05-FRCNN completely held out (no train/calib); holdout/test includes 02/04/09/10/05; identical to previous multiseq wave'},
            'normalization': {'variant': 'fixed1920', 'policy': 'fixed 1920x1080 constants for every sequence; area=(w*h)/(1920*1080); aspect=w/h'},
            'variants': {v: {'architecture': EXPECTED_ARCH[v], 'threshold_rule': THRESHOLD_RULE} for v in VARIANTS},
            'training': {'loss': 'weighted_bce pos_weight=train_neg/train_pos', 'optimizer': 'AdamW(lr=0.01, weight_decay=1e-4)', 'epochs': 80, 'batch_size': 512, 'seeds': [433, 434], 'small': 'MLP 7->16->8->1 (GELU), 273 params', 'large': 'MLP 7->64->32->1 (GELU), 2625 params'},
            'calibration_protocol': {'temperature': 'NLL grid [0.5,3.0] on merged calib', 'head_threshold': 'macro F1 over 4 calib sequences; grid [0.05,1.0,0.01]; ties -> higher macro precision, then higher macro recall, then lower threshold', 'raw_threshold': 'same macro-F1 rule on raw detector confidence', 'pooled_f1_control': 'recorded and evaluated as secondary control only', 'holdout_used_for_selection': False},
            'reference_sha_checks': reference_sha_checks,
            'expected_reference_shas': expected_refs,
            'reference_sha_match': ref_sha_ok,
        },
        'runs': runs,
        'seed_mean': seed_mean,
        'summary_table': table,
        'comparison_previous_multiseq_raw_02only': comparison,
        'threshold_rule_comparison': (comparison or {}).get('threshold_rule_effect'),
        'seed_stability': (comparison or {}).get('seed_stability'),
        'mot17_10_recovery': (comparison or {}).get('mot17_10_recovery'),
        'checkpoint_assessments': checkpoint_assessments,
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
            'Macro-F1 threshold rule is predeclared for this wave and selected only on the four calib sequences (02/04/09/10 own calib frames); pooled-F1 thresholds are secondary controls only. Holdout frames never participate in selection.',
            'All temporal splits derive from public MOT17 annotations; raw frames, GT annotations and detector proposal files remain private and were uploaded only to temporary remote GPUHub directories, then deleted.',
            'MOT17-05-FRCNN (640x480, 837 frames) is completely unseen: no train or calib rows and no threshold/temperature selection rows; it is the resolution-domain-shift test under fixed1920.',
            'Single fixed temporal split per sequence; seeds 433/434 vary initialization/shuffling only; only two seeds and no repeated-split uncertainty estimates.',
            'Proposal matching is single-frame IoU>=0.5 confidence-greedy one-to-one; duplicate/unmatched detections are FP; results do not establish tracking or association performance.',
            'Thresholds are transferred from 02/04/09/10 calib to all holdout sequences including unseen 05 without target-domain reselection; discrete 0.01 threshold grid.',
            'Capacity variants differ in layer widths and consume RNG differently during initialization; both share seed reset, labels, optimizer and epochs, but shuffle streams are not asserted identical.',
            'Calibration head and raw detector threshold are advisory-only and effect-free; no execution path is invoked.',
            'Previous multiseq fixed1920 comparison values (seeds 431/432, pooled-F1 thresholds) and existing 02-only numbers (seeds 421/422) are quoted from prior local artifacts (SHA-verified), not recomputed. Previous multiseq holdout frames match this wave; existing 02-only transfer evaluated 04/09/10 full sequences, so those comparisons carry a frame-range caveat.',
            'MOT17-09-FRCNN contains very few negative proposals, so AUROC estimates are high variance.',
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
        'summary_table': table,
        'comparison_summary': {
            'summary_counts': (comparison or {}).get('summary_counts'),
            'threshold_rule_effect': (comparison or {}).get('threshold_rule_effect'),
            'seed_stability': (comparison or {}).get('seed_stability'),
            'mot17_10_recovery': (comparison or {}).get('mot17_10_recovery'),
            'domain_shift_05': (comparison or {}).get('domain_shift_05'),
        },
        'checkpoint_assessments': checkpoint_assessments,
        'queue': {'digest': qst['digest'], 'revision': qst['plan']['revision'], 'lease_count': len(qst['leases']), 'our_leases': len(our_leases), 'leases_clear_of_owner': queue_info['leases_clear_of_owner'], 'our_tasks': queue_info['our_tasks']},
        'reference_sha_checks': reference_sha_checks,
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)


if __name__ == '__main__':
    main()
