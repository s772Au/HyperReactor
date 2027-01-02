from __future__ import annotations

import argparse
import ast
import concurrent.futures
import hashlib
import json
import os
import pathlib
import re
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
SEEN_SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
TARGET_SEQUENCE = 'MOT17-05-FRCNN'
TRAIN_SEQUENCES = SEEN_SEQUENCES + [TARGET_SEQUENCE]
CALIB_SEQUENCES = SEEN_SEQUENCES + [TARGET_SEQUENCE]
VARIANTS = ['adapt150', 'adapt350']
NEW_SEEDS = [437, 438]
OLD_SEEDS = [433, 434, 435, 436]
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
SEEN_SPLITS = {
    'MOT17-02-FRCNN': {'train': [1, 300], 'calib': [301, 400], 'holdout': [401, 600]},
    'MOT17-04-FRCNN': {'train': [1, 700], 'calib': [701, 900], 'holdout': [901, 1050]},
    'MOT17-09-FRCNN': {'train': [1, 350], 'calib': [351, 450], 'holdout': [451, 525]},
    'MOT17-10-FRCNN': {'train': [1, 400], 'calib': [401, 500], 'holdout': [501, 654]},
}
TARGET_CALIB = [351, 500]
TARGET_HOLDOUT = [501, 837]
TARGET_SEGMENTS = {
    'front_half': [501, 669],
    'back_half': [670, 837],
}
OWNER = 'codex-mot17-adapt-20270102'
GROUP = 'model-training'
SCRIPT = ROOT / 'mot17_proposal_calibration_multiseq_adapt.py'
BASE = '/tmp/hr-mot17-adapt-20270102'
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'seed': 437},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'seed': 438},
}
ARTIFACT_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102'
ARTIFACT_ROOT = ROOT / ARTIFACT_REL
WAVE = 'MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102'
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-adapt/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-adapt.aggregate/1'
THRESHOLD_RULE = 'macro_f1_calib_5seq'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
REQUIRED_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall']
REQUIRED_GROUPS = ['seen_seq_holdouts', 'target_05_holdout', 'all']
ALL_GROUPS = list(REQUIRED_GROUPS)
PREV_MULTISEQ3_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-WAVE-20270102/aggregate.json'
PREV_MULTISEQ3_AGG = ROOT / PREV_MULTISEQ3_REL
PREV_MULTISEQ3_SHA = 'e1bd9cd0b2aabdf94ec3ac1ebd3cad5fb9a290d7a18c3c73a48e3173a7e77279'
EXPECTED_OLD_05 = {
    'head_f1_mean': 0.9764602842782246,
    'head_auroc_mean': 0.8471261751242802,
    'head_precision_mean': 0.9755174134643001,
    'head_recall_mean': 0.9774634542501354,
    'head_threshold_mean': 0.2125,
    'head_threshold_range': 0.07,
    'head_f1_range': 0.0065996611084540024,
    'head_auroc_range': 0.019311765657190616,
    'raw_f1': 0.9620393460792463,
    'raw_auroc': 0.9437337838122895,
    'raw_precision': 0.985244040862656,
    'raw_recall': 0.9399025446670276,
    'raw_threshold': 0.62,
    'head_thresholds_per_seed': {'433': 0.20, '434': 0.22, '435': 0.18, '436': 0.25},
    'temperatures_per_seed': {'433': 1.95, '434': 1.95, '435': 2.425, '436': 2.20},
    'head_f1_per_seed': {'433': 0.9784095480756336, '434': 0.9782167501014748, '435': 0.9774049519686105, '436': 0.9718098869671796},
    'head_auroc_per_seed': {'433': 0.8348181325983167, '434': 0.8541298982555073, '435': 0.8496719847559047, '436': 0.849884684887392},
    'old_gate_status': 'diagnostic_only',
}
QUEUE_LOCK = threading.Lock()
SANITIZE_PAIRS = sorted([
    (str(PRIVATE), '<private-data>'),
    (str(ROOT), '<workspace>'),
    (str(ROOT.parent), '<transferkit-local>'),
    (str(pathlib.Path.home()), '<home>'),
], key=lambda item: len(item[0]), reverse=True)
LOCAL_PATH_RE = re.compile(r'(?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s"\x27]*')


def sanitize_text(value):
    text = str(value)
    for src, dst in SANITIZE_PAIRS:
        text = text.replace(src, dst)
        text = text.replace(src.replace('\\', '/'), dst)
    return LOCAL_PATH_RE.sub('<local-path>', text)


def sanitize_obj(obj):
    if isinstance(obj, dict):
        return {str(k): sanitize_obj(v) for k, v in obj.items()}
    if isinstance(obj, (list, tuple)):
        return [sanitize_obj(v) for v in obj]
    if isinstance(obj, str):
        return sanitize_text(obj)
    return obj


def find_local_abs_paths(obj, where='$'):
    hits = []
    if isinstance(obj, dict):
        for k, v in obj.items():
            hits.extend(find_local_abs_paths(v, where + '.' + str(k)))
    elif isinstance(obj, (list, tuple)):
        for i, v in enumerate(obj):
            hits.extend(find_local_abs_paths(v, where + '[' + str(i) + ']'))
    elif isinstance(obj, str):
        text = obj
        for src, _dst in SANITIZE_PAIRS:
            if src and src in text:
                hits.append(where)
                break
        else:
            if LOCAL_PATH_RE.search(text):
                hits.append(where)
    return hits


def log(message):
    print(f'[{time.strftime("%Y-%m-%dT%H:%M:%S")}] {sanitize_text(message)}', flush=True)


def sha256_file(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def expected_variant_splits(variant):
    cfg = {}
    for seq in SEEN_SEQUENCES:
        cfg[seq] = {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')}
    cfg[TARGET_SEQUENCE] = {'train': [1, 150] if variant == 'adapt150' else [1, 350], 'calib': list(TARGET_CALIB), 'holdout': list(TARGET_HOLDOUT)}
    return cfg


def expected_arch(variant):
    return {
        'variant': variant, 'label': variant, 'description': 'MLP 7->64->32->1',
        'input_dim': 7, 'hidden_sizes': [64, 32], 'output_dim': 1, 'activation': 'GELU',
        'layers': ['Linear(7,64)', 'GELU', 'Linear(64,32)', 'GELU', 'Linear(32,1)'],
        'parameter_count': 2625,
    }


def task_obj(tid, m):
    return {
        'id': tid,
        'purpose': 'MOT17 multi-sequence detector-proposal calibration target-domain few-frame adaptation (seeds 437/438; adapt150/adapt350 MLP 7->64->32->1; 5-seq macro-F1 threshold; fixed1920)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration-adapt/{tid}',
            'owner_label': GROUP,
            'notes': 'target-domain adapt budgets 05 train [1,150]/[1,350]; common 05 calib [351,500] and holdout [501,837]; 5-seq macro-F1; advisory-only effect-free',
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


def _close(a, b, tol=1e-12):
    return abs(float(a) - float(b)) <= tol


def check_old_quote_object(q, where, errors):
    def err(msg):
        errors.append(where + ": " + msg)
    if not isinstance(q, dict):
        err('missing quote object')
        return
    if q.get('quoted') is not True:
        err('quoted flag is not True')
    src = q.get('source_artifact', {})
    if src.get('sha256') != PREV_MULTISEQ3_SHA:
        err('source_artifact sha256 mismatch')
    if src.get('path') != PREV_MULTISEQ3_REL:
        err('source_artifact path mismatch')
    if q.get('seeds') != OLD_SEEDS:
        err('seeds mismatch')
    head = q.get('head', {})
    raw = q.get('raw_detector_baseline', {})
    for key, qkey in (('f1_mean', 'head_f1_mean'), ('auroc_mean', 'head_auroc_mean'), ('precision_mean', 'head_precision_mean'), ('recall_mean', 'head_recall_mean'), ('threshold_mean', 'head_threshold_mean'), ('threshold_range', 'head_threshold_range'), ('f1_range', 'head_f1_range'), ('auroc_range', 'head_auroc_range')):
        if key not in head or not _close(head[key], EXPECTED_OLD_05[qkey]):
            err(f'old 05 head {key} mismatch')
    for key, qkey in (('f1', 'raw_f1'), ('auroc', 'raw_auroc'), ('precision', 'raw_precision'), ('recall', 'raw_recall'), ('threshold', 'raw_threshold')):
        if key not in raw or not _close(raw[key], EXPECTED_OLD_05[qkey]):
            err(f'old 05 raw {key} mismatch')
    ps = head.get('per_seed', {})
    if set(ps.keys()) != set(str(s) for s in OLD_SEEDS):
        err('old 05 head per_seed keys mismatch')
    else:
        for s in OLD_SEEDS:
            sk = str(s)
            if not _close(ps[sk].get('f1'), EXPECTED_OLD_05['head_f1_per_seed'][sk]):
                err(f'old 05 head per_seed {sk} f1 mismatch')
            if not _close(ps[sk].get('auroc'), EXPECTED_OLD_05['head_auroc_per_seed'][sk]):
                err(f'old 05 head per_seed {sk} auroc mismatch')
            if not _close(ps[sk].get('threshold'), EXPECTED_OLD_05['head_thresholds_per_seed'][sk]):
                err(f'old 05 head per_seed {sk} threshold mismatch')
            if not _close(ps[sk].get('temperature'), EXPECTED_OLD_05['temperatures_per_seed'][sk]):
                err(f'old 05 head per_seed {sk} temperature mismatch')
    if q.get('old_gate_status_four_seed') != EXPECTED_OLD_05['old_gate_status']:
        err('old_gate_status_four_seed mismatch')
    caveat = str(q.get('frame_scope_caveat', ''))
    if '[1,837]' not in caveat or '[501,837]' not in caveat:
        err('frame_scope_caveat missing [1,837]/[501,837]')


def verify_local_result(local, seed):
    errors = []
    result_path = local / 'result.json'
    ckpt_paths = {v: local / ('result_' + v + '.pt') for v in VARIANTS}
    if not result_path.exists():
        errors.append('missing result.json')
    for v, p in ckpt_paths.items():
        if not p.exists():
            errors.append('missing result_' + v + '.pt')
    if errors:
        return {'ok': False, 'errors': errors}
    try:
        payload = json.loads(result_path.read_text(encoding='utf-8'))
    except Exception as exc:
        return {'ok': False, 'errors': ['invalid result.json: ' + sanitize_text(repr(exc))]}
    def err(msg):
        errors.append(msg)
    if payload.get('schema') != SCHEMA:
        err(f"schema mismatch: {payload.get('schema')!r}")
    if payload.get('wave') != WAVE:
        err(f"wave mismatch: {payload.get('wave')!r}")
    if payload.get('seed') != seed:
        err(f"seed mismatch: {payload.get('seed')!r} expected={seed}")
    if payload.get('seeds') != [seed]:
        err(f"seeds mismatch: {payload.get('seeds')!r}")
    if payload.get('variants') != VARIANTS:
        err(f"variants mismatch: {payload.get('variants')!r}")
    if payload.get('normalization') != 'fixed1920':
        err('normalization is not fixed1920')
    if payload.get('normalization_description', {}).get('variant') != 'fixed1920':
        err('normalization_description.variant is not fixed1920')
    if payload.get('threshold_rule', {}).get('name') != THRESHOLD_RULE:
        err('threshold_rule name mismatch')
    if payload.get('threshold_rule', {}).get('holdout_used_for_selection') is not False:
        err('threshold_rule holdout_used_for_selection not False')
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
        err('contract flags mismatch')
    for key in ('source', 'protocol', 'threshold_rule', 'splits', 'proposal_matching', 'architecture', 'training', 'calibration_selection', 'raw_threshold', 'raw_baseline', 'per_sequence_metrics', 'aggregation', 'comparison_references', 'gate', 'contract', 'limits', 'provenance', 'timing', 'device', 'variants_detail', 'checkpoints', 'checkpoint_bytes', 'checkpoint_sha256', 'target_05_segment_robustness'):
        if key not in payload:
            err('missing top-level ' + key)
    hits = find_local_abs_paths(payload)
    if hits:
        err('payload contains local absolute path patterns: ' + ','.join(hits[:5]))

    protocol = payload.get('protocol', {})
    if protocol.get('target_common_calib') != TARGET_CALIB:
        err('protocol target_common_calib mismatch')
    if protocol.get('target_common_holdout') != TARGET_HOLDOUT:
        err('protocol target_common_holdout mismatch')
    if protocol.get('target_holdout_frame_count') != 337:
        err('protocol target_holdout_frame_count mismatch')
    if protocol.get('seen_splits_unchanged') != {seq: {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')} for seq in SEEN_SEQUENCES}:
        err('protocol seen_splits_unchanged mismatch')
    if protocol.get('holdout_used_for_temperature_threshold_model_selection') is not False:
        err('protocol holdout_used_for_temperature_threshold_model_selection not False')
    for v in VARIANTS:
        tb = protocol.get('target_budgets', {}).get(v, {})
        if tb.get('train') != ([1, 150] if v == 'adapt150' else [1, 350]):
            err(f'protocol target_budgets {v} train mismatch')
        if tb.get('train_frame_count') != (150 if v == 'adapt150' else 350):
            err(f'protocol target_budgets {v} train frame count mismatch')
        expected_unused = [[151, 350]] if v == 'adapt150' else []
        if tb.get('train_unused_frames') != expected_unused:
            err(f'protocol target_budgets {v} unused frames mismatch')
        if tb.get('calib') != TARGET_CALIB or tb.get('holdout') != TARGET_HOLDOUT:
            err(f'protocol target_budgets {v} shared ranges mismatch')
    design = str(protocol.get('design_control', ''))
    if 'only 05 train budget differs' not in design:
        err('protocol design_control missing control statement')

    splits = payload.get('splits', {})
    if splits.get('seen_splits_unchanged') != {seq: {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')} for seq in SEEN_SEQUENCES}:
        err('splits seen_splits_unchanged mismatch')
    if splits.get('target_common_calib') != TARGET_CALIB or splits.get('target_common_holdout') != TARGET_HOLDOUT:
        err('splits target common ranges mismatch')
    if splits.get('holdout_used_for_training') is not False or splits.get('holdout_used_for_selection') is not False:
        err('splits holdout flags not False')
    for v in VARIANTS:
        exp = expected_variant_splits(v)
        pv = splits.get('per_variant', {}).get(v, {})
        pseq = pv.get('per_sequence', {})
        for seq in SEQUENCES:
            ent = pseq.get(seq, {})
            for key in ('train', 'calib', 'holdout'):
                if ent.get(key) != exp[seq][key]:
                    err(f'split {v}/{seq}/{key} mismatch: {ent.get(key)!r} != {exp[seq][key]!r}')
        if pv.get('train', {}).get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get('frames') != exp[TARGET_SEQUENCE]['train']:
            err(f'splits {v} target train metadata mismatch')
        if pv.get('calib', {}).get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get('frames') != TARGET_CALIB:
            err(f'splits {v} target calib metadata mismatch')
        if pv.get('train', {}).get('merged', {}).get('rows', 0) <= 0 or pv.get('calib', {}).get('merged', {}).get('rows', 0) <= 0:
            err(f'splits {v} merged rows nonpositive')
        if pv.get('train', {}).get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get('frames') != ([1, 150] if v == 'adapt150' else [1, 350]):
            err(f'splits {v} target train range mismatch')
        hv = splits.get('holdout_test', {}).get('per_variant', {}).get(v, {})
        if hv.get('target_05_evaluated_frames') != TARGET_HOLDOUT:
            err(f'splits {v} holdout target frames mismatch')
        if hv.get('target_05_evaluated_frame_count') != 337:
            err(f'splits {v} holdout target frame count mismatch')
    if splits.get('per_variant', {}).get('adapt150', {}).get('train', {}).get('merged', {}).get('rows') == splits.get('per_variant', {}).get('adapt350', {}).get('train', {}).get('merged', {}).get('rows'):
        err('adapt150 and adapt350 training row counts should differ by target budget')

    prov = payload.get('provenance', {})
    if prov.get('raw_files_published') is not False:
        err('provenance raw_files_published not False')
    if not isinstance(prov.get('private_data_policy'), str) or 'recorded' not in prov.get('private_data_policy', '').lower():
        err('provenance private_data_policy missing')
    seq_prov = prov.get('sequences', {})
    for seq in SEQUENCES:
        pe = seq_prov.get(seq, {})
        for key in ('gt_sha256', 'det_sha256', 'seqinfo_sha256'):
            val = pe.get(key)
            if not (isinstance(val, str) and len(val) == 64 and all(ch in '0123456789abcdef' for ch in val)):
                err(f'provenance {seq}/{key} missing or invalid')
    ref_prov = prov.get('reference_artifact_sha256', {})
    if ref_prov.get('previous_multiseq3_aggregate') != PREV_MULTISEQ3_SHA:
        err('provenance previous_multiseq3_aggregate sha mismatch')
    if ref_prov.get('previous_multiseq3_aggregate_path') != PREV_MULTISEQ3_REL:
        err('provenance previous_multiseq3_aggregate_path mismatch')
    refs = payload.get('comparison_references', {})
    if refs.get('quoted') is not True:
        err('comparison_references.quoted is not True')
    check_old_quote_object(refs.get('old_four_seed_completely_heldout_05_all837'), 'comparison_references.old_05', errors)
    caveat = str(refs.get('frame_scope_caveat', ''))
    if 'not' not in caveat.lower() or '837' not in caveat:
        err('comparison_references frame_scope_caveat missing')

    arch_top = payload.get('architecture', {})
    if set(arch_top.keys()) != set(VARIANTS):
        err('architecture variants mismatch')
    training = payload.get('training', {})
    if training.get('feature_names') != FEATURE_NAMES:
        err('training feature_names mismatch')
    if training.get('loss') != 'weighted_bce':
        err('training loss mismatch')
    if training.get('epochs') != 80 or training.get('batch_size') != 512:
        err('training epochs/batch_size mismatch')
    if not _close(training.get('lr', 0), 0.01) or not _close(training.get('weight_decay', 0), 0.0001):
        err('training lr/weight_decay mismatch')
    if training.get('variants_identical_except') != ['target_05_train_frame_budget']:
        err('training variants_identical_except mismatch')
    if training.get('no_dropout_or_other_architecture_changes') is not True:
        err('training no_dropout flag mismatch')
    if training.get('holdout_used_for_selection') is not False:
        err('training holdout_used_for_selection not False')
    if payload.get('device') not in ('cuda:0', 'cuda:1'):
        err(f"unexpected device {payload.get('device')!r}")

    ckpt_verify = {}
    temp_top = payload.get('temperature', {})
    thr_top = payload.get('threshold', {})
    raw_top = payload.get('raw_threshold', {})
    if set(temp_top.keys()) != set(VARIANTS) or set(thr_top.keys()) != set(VARIANTS) or set(raw_top.keys()) != set(VARIANTS):
        err('top-level temperature/threshold/raw_threshold keys mismatch')
    raw_thr_values = []
    raw_metric_snapshots = {}
    for v in VARIANTS:
        detail = payload.get('variants_detail', {}).get(v)
        if not isinstance(detail, dict):
            err(f'variants_detail.{v} missing')
            continue
        ea = expected_arch(v)
        if arch_top.get(v) != ea:
            err(f'{v}: top-level architecture mismatch')
        if detail.get('architecture') != ea:
            err(f'{v}: detail architecture mismatch')
        for key in ('temperature', 'threshold', 'raw_threshold'):
            if detail.get(key) != payload.get(key, {}).get(v):
                err(f'{v}: top-level {key} alias differs from variant detail')
        if temp_top.get(v) != detail.get('temperature') or thr_top.get(v) != detail.get('threshold') or raw_top.get(v) != detail.get('raw_threshold'):
            err(f'{v}: top-level temp/threshold/raw aliases mismatch')
        raw_thr = detail.get('raw_threshold')
        if isinstance(raw_thr, (int, float)):
            raw_thr_values.append(float(raw_thr))
        temp = detail.get('temperature')
        thr = detail.get('threshold')
        if not isinstance(temp, (int, float)) or not (0.5 - 1e-9 <= float(temp) <= 3.0 + 1e-9):
            err(f'{v}: temperature out of grid')
        if not isinstance(thr, (int, float)) or not (0.05 - 1e-9 <= float(thr) <= 1.0 + 1e-9):
            err(f'{v}: head threshold out of grid')
        if isinstance(thr, (int, float)) and abs(round((float(thr) - 0.05) / 0.01) * 0.01 + 0.05 - float(thr)) > 1e-6:
            err(f'{v}: head threshold not on 0.01 grid')
        if not isinstance(raw_thr, (int, float)) or not (0.05 - 1e-9 <= float(raw_thr) <= 1.0 + 1e-9):
            err(f'{v}: raw threshold out of grid')
        if isinstance(raw_thr, (int, float)) and abs(round((float(raw_thr) - 0.05) / 0.01) * 0.01 + 0.05 - float(raw_thr)) > 1e-6:
            err(f'{v}: raw threshold not on 0.01 grid')
        tr = detail.get('training', {})
        exp_range = [1, 150] if v == 'adapt150' else [1, 350]
        exp_unused = [[151, 350]] if v == 'adapt150' else []
        if tr.get('seed') != seed or tr.get('epochs') != 80 or tr.get('batch_size') != 512:
            err(f'{v}: training seed/epochs/batch mismatch')
        if tr.get('loss') != 'weighted_bce' or tr.get('optimizer') != 'AdamW(lr=0.01, weight_decay=0.0001)':
            err(f'{v}: training loss/optimizer mismatch')
        if tr.get('feature_names') != FEATURE_NAMES:
            err(f'{v}: training feature_names mismatch')
        if tr.get('train_sequences') != TRAIN_SEQUENCES or tr.get('calib_sequences') != CALIB_SEQUENCES:
            err(f'{v}: training sequence lists mismatch')
        if tr.get('target_train_frames') != exp_range or tr.get('target_train_frame_count') != (150 if v == 'adapt150' else 350):
            err(f'{v}: training target train budget mismatch')
        if tr.get('target_train_unused_frames') != exp_unused:
            err(f'{v}: training target unused frames mismatch')
        if tr.get('target_calib_frames') != TARGET_CALIB or tr.get('target_holdout_frames') != TARGET_HOLDOUT:
            err(f'{v}: training target shared ranges mismatch')
        if tr.get('threshold_selection_rule') != THRESHOLD_RULE:
            err(f'{v}: training threshold_selection_rule mismatch')
        if tr.get('holdout_used_for_selection') is not False:
            err(f'{v}: training holdout_used_for_selection not False')
        if tr.get('identical_across_variants_except') != ['target_05_train_frame_budget']:
            err(f'{v}: training variants_identical_except mismatch')
        pos = int(tr.get('train_positive_proposals', 0))
        neg = int(tr.get('train_negative_proposals', 0))
        if pos <= 0 or neg <= 0:
            err(f'{v}: training counts nonpositive')
        if pos > 0 and neg > 0:
            expected_pw = float(neg / pos)
            if not _close(tr.get('positive_weight', 0), expected_pw, 1e-9):
                err(f'{v}: positive_weight != neg/pos from training labels')
            if training.get('train_positive_proposals', {}).get(v) != pos or training.get('train_negative_proposals', {}).get(v) != neg:
                err(f'{v}: top-level training counts differ from variant detail')
            if not _close(training.get('positive_weight', {}).get(v, 0), expected_pw, 1e-9):
                err(f'{v}: top-level positive_weight mismatch')
        if training.get('per_variant', {}).get(v) != tr:
            err(f'{v}: training.per_variant differs from detail')

        sel = detail.get('calibration_selection', {})
        if payload.get('calibration_selection', {}).get(v) != sel:
            err(f'{v}: top-level calibration_selection differs from detail')
        if sel.get('holdout_used_for_selection') is not False:
            err(f'{v}: calibration_selection holdout_used_for_selection not False')
        if sel.get('threshold_rule') != THRESHOLD_RULE:
            err(f'{v}: calibration_selection threshold_rule mismatch')
        if sel.get('calib_sequences') != CALIB_SEQUENCES:
            err(f'{v}: calibration_selection calib_sequences mismatch')
        if sel.get('calib_split', {}).get(TARGET_SEQUENCE) != TARGET_CALIB:
            err(f'{v}: calibration_selection target 05 calib range mismatch')
        ts = sel.get('temperature', {})
        if ts.get('selected') != temp or 'NLL' not in str(ts.get('criterion', '')) or 'merged calib' not in str(ts.get('split', '')):
            err(f'{v}: temperature selection metadata mismatch')
        hs = sel.get('head_threshold', {})
        rs = sel.get('raw_detector_threshold', {})
        if hs.get('rule') != THRESHOLD_RULE or rs.get('rule') != THRESHOLD_RULE:
            err(f'{v}: head/raw threshold rule mismatch')
        if hs.get('selected') != thr or rs.get('selected') != raw_thr:
            err(f'{v}: head/raw selected threshold alias mismatch')
        if '5 per-sequence' not in str(hs.get('criterion', '')):
            err(f'{v}: head threshold criterion does not state 5 per-sequence macro F1')
        if '5 per-sequence' not in str(rs.get('criterion', '')):
            err(f'{v}: raw threshold criterion does not state 5 per-sequence macro F1')
        for branch, obj in (('head', hs), ('raw', rs)):
            macro = obj.get('macro_calib', {})
            if set(macro.get('per_sequence', {}).keys()) != set(CALIB_SEQUENCES):
                err(f'{v}: {branch} macro_calib per_sequence not 5-sequence calib')
            if not isinstance(obj.get('pooled_calib_at_selected_threshold'), dict):
                err(f'{v}: {branch} pooled_calib_at_selected_threshold missing')
        pooled_ctrl = sel.get('pooled_f1_threshold_control', {})
        pooled_head = pooled_ctrl.get('head_threshold', {}).get('selected')
        pooled_raw = pooled_ctrl.get('raw_detector_threshold', {}).get('selected')
        for label, val in (('head', pooled_head), ('raw', pooled_raw)):
            if not isinstance(val, (int, float)) or isinstance(val, bool) or not (0.05 <= float(val) <= 1.0):
                err(f'{v}: pooled {label} threshold invalid')
        if detail.get('pooled_f1_threshold_control') != {'head_threshold': pooled_head, 'raw_detector_threshold': pooled_raw}:
            err(f'{v}: variant pooled threshold control mismatch')
        if payload.get('pooled_f1_threshold_control', {}).get(v) != detail.get('pooled_f1_threshold_control'):
            err(f'{v}: top-level pooled threshold control mismatch')
        if detail.get('variants_detail_alias_test') is not None:
            pass

        ck = detail.get('checkpoint', {})
        fp = ckpt_paths[v]
        local_bytes = fp.stat().st_size
        local_sha = sha256_file(fp)
        json_sha = payload.get('checkpoint_sha256', {}).get(v)
        det_sha = ck.get('sha256')
        det_bytes = ck.get('bytes')
        json_bytes = payload.get('checkpoint_bytes', {}).get(v)
        match = bool(local_sha) and local_sha == json_sha == det_sha
        if not match:
            err(f'{v}: checkpoint sha mismatch local={local_sha} json={json_sha} detail={det_sha}')
        if local_bytes != det_bytes or local_bytes != json_bytes:
            err(f'{v}: checkpoint bytes mismatch local={local_bytes} detail={det_bytes} json={json_bytes}')
        if ck.get('file') != 'result_' + v + '.pt':
            err(f"{v}: unexpected checkpoint file field {ck.get('file')!r}")
        if ck.get('seed') != seed:
            err(f'{v}: checkpoint seed mismatch')
        if ck.get('feature_names') != FEATURE_NAMES:
            err(f'{v}: checkpoint feature_names mismatch')
        if ck.get('architecture') != ea:
            err(f'{v}: checkpoint architecture mismatch')
        if ck.get('normalization', {}).get('variant') != 'fixed1920' or detail.get('normalization', {}).get('variant') != 'fixed1920':
            err(f'{v}: checkpoint normalization is not fixed1920')
        if ck.get('threshold_rule') != THRESHOLD_RULE:
            err(f'{v}: checkpoint threshold_rule mismatch')
        for key, expected_val in (('temperature', temp), ('threshold', thr), ('raw_threshold', raw_thr), ('pooled_f1_head_threshold', pooled_head), ('pooled_f1_raw_threshold', pooled_raw)):
            if ck.get(key) != expected_val:
                err(f'{v}: checkpoint {key} metadata mismatch')
        ckpt_verify[v] = {'file': ck.get('file'), 'local_sha256': local_sha, 'json_sha256': json_sha, 'detail_sha256': det_sha, 'match': match, 'bytes_local': local_bytes, 'bytes_detail': det_bytes, 'bytes_json': json_bytes}

        metrics = detail.get('metrics', {})
        per_seq = metrics.get('per_sequence', {})
        if set(per_seq.keys()) != set(SEQUENCES):
            err(f'{v}: per_sequence keys mismatch')
        for seq in SEQUENCES:
            ent = per_seq.get(seq, {})
            exp_frames = TARGET_HOLDOUT if seq == TARGET_SEQUENCE else SEEN_SPLITS[seq]['holdout']
            if ent.get('evaluated_frames') != exp_frames:
                err(f'{v}/{seq}: evaluated_frames mismatch {ent.get("evaluated_frames")!r} != {exp_frames!r}')
            if ent.get('evaluated_frame_count') != (exp_frames[1] - exp_frames[0] + 1):
                err(f'{v}/{seq}: evaluated_frame_count mismatch')
            if seq == TARGET_SEQUENCE and ent.get('resolution_differs_from_fixed1920') is not True:
                err(f'{v}/{seq}: resolution_differs_from_fixed1920 should be True')
            if seq == TARGET_SEQUENCE and ent.get('target_domain_sequence') is not True:
                err(f'{v}/{seq}: target_domain_sequence should be True')
            for branch in ('head', 'raw_detector_baseline'):
                bm = ent.get(branch, {})
                miss = [k for k in REQUIRED_METRICS if k not in bm]
                if miss:
                    err(f'{v}/{seq}/{branch} missing metrics: ' + ','.join(miss))
                if 'auroc' in bm and ('head' if branch == 'head' else 'raw') + '_auroc_threshold_independent' in ent:
                    pass
            if 'head_auroc_threshold_independent' not in ent or ent.get('head', {}).get('auroc') != ent.get('head_auroc_threshold_independent'):
                err(f'{v}/{seq}: head AUROC vs threshold-independent mismatch')
            if 'raw_auroc_threshold_independent' not in ent or ent.get('raw_detector_baseline', {}).get('auroc') != ent.get('raw_auroc_threshold_independent'):
                err(f'{v}/{seq}: raw AUROC vs threshold-independent mismatch')
            if ent.get('head', {}).get('threshold') != thr:
                err(f'{v}/{seq}: head metric threshold differs from selected threshold')
            if ent.get('raw_detector_baseline', {}).get('threshold') != raw_thr:
                err(f'{v}/{seq}: raw metric threshold differs from selected raw threshold')
            for ctrl_key, expected_thr in (('head_pooled_threshold_control', pooled_head), ('raw_pooled_threshold_control', pooled_raw)):
                ctrl = ent.get(ctrl_key, {})
                miss = [k for k in REQUIRED_METRICS if k not in ctrl]
                if miss:
                    err(f'{v}/{seq}/{ctrl_key} missing metrics: ' + ','.join(miss))
                if ctrl.get('threshold') != expected_thr:
                    err(f'{v}/{seq}/{ctrl_key} threshold mismatch')
            raw_metric_snapshots.setdefault(v, {})[seq] = {k: ent.get('raw_detector_baseline', {}).get(k) for k in REQUIRED_METRICS}
        tgt = per_seq.get(TARGET_SEQUENCE, {})
        segs = tgt.get('holdout_segment_robustness_descriptive', {}).get('segments', {})
        for seg_name in TARGET_SEGMENTS:
            s = segs.get(seg_name, {})
            if s.get('frames') != TARGET_SEGMENTS[seg_name]:
                err(f'{v}: target segment {seg_name} frames mismatch')
            for branch in ('head', 'raw_detector_baseline'):
                miss = [k for k in REQUIRED_METRICS if k not in s.get(branch, {})]
                if miss:
                    err(f'{v}: target segment {seg_name}/{branch} missing metrics')
            if s.get('thresholds_reused_no_reselection') != {'temperature': temp, 'head_threshold': thr, 'raw_threshold': raw_thr}:
                err(f'{v}: target segment {seg_name} thresholds_reused mismatch')
        top_seg = payload.get('target_05_segment_robustness', {}).get(v, {})
        if not isinstance(top_seg.get('segments'), dict):
            err(f'{v}: top-level target_05_segment_robustness segments missing')

        agg = metrics.get('aggregation', {})
        if set(agg.keys()) != set(REQUIRED_GROUPS):
            err(f'{v}: aggregation groups mismatch')
        for grp in REQUIRED_GROUPS:
            gent = agg.get(grp, {})
            if gent.get('sequences') != (SEEN_SEQUENCES if grp == 'seen_seq_holdouts' else ([TARGET_SEQUENCE] if grp == 'target_05_holdout' else SEQUENCES)):
                err(f'{v}/{grp}: aggregation sequences mismatch')
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    if not isinstance(gent.get(aggname, {}).get(branch), dict):
                        err(f'{v}/{grp}/{aggname}/{branch} missing')
            ctrl_g = gent.get('pooled_threshold_control', {})
            if ctrl_g.get('thresholds', {}).get('head_threshold') != pooled_head or ctrl_g.get('thresholds', {}).get('raw_detector_threshold') != pooled_raw:
                err(f'{v}/{grp}: control thresholds mismatch')
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    if not isinstance(ctrl_g.get(aggname, {}).get(branch), dict):
                        err(f'{v}/{grp}/pooled_threshold_control/{aggname}/{branch} missing')
        controls = metrics.get('pooled_threshold_control', {})
        if controls.get('thresholds', {}).get('head_threshold') != pooled_head or controls.get('thresholds', {}).get('raw_detector_threshold') != pooled_raw:
            err(f'{v}: metrics.pooled_threshold_control thresholds mismatch')
        for grp in REQUIRED_GROUPS:
            if not isinstance(controls.get('aggregation', {}).get(grp), dict):
                err(f'{v}: metrics.pooled_threshold_control aggregation missing {grp}')
        alias_pm = payload.get('per_sequence_metrics', {}).get(v, {})
        if set(alias_pm.keys()) != set(SEQUENCES):
            err(f'{v}: per_sequence_metrics alias sequence mismatch')
        for seq in SEQUENCES:
            for branch in ('head', 'raw_detector_baseline'):
                if alias_pm.get(seq, {}).get(branch) != per_seq.get(seq, {}).get(branch):
                    err(f'{v}/{seq}/{branch}: per_sequence_metrics alias differs from detail')
        if payload.get('aggregation', {}).get(v) != agg:
            err(f'{v}: top-level aggregation differs from variant detail')
        raw_base = payload.get('raw_baseline', {}).get('raw_threshold_by_variant', {})
        if raw_base.get(v) != raw_thr:
            err(f'{v}: raw_baseline raw_threshold_by_variant mismatch')
        seg_alias = payload.get('target_05_segment_robustness', {}).get(v, {}).get('segments')
        if seg_alias != segs:
            err(f'{v}: top-level target_05_segment_robustness segments differ from per-sequence')
        gate_v = payload.get('gate', {}).get('per_variant', {}).get(v)
        if not isinstance(gate_v, dict):
            err(f'{v}: gate per_variant missing')
        else:
            h05 = tgt.get('head', {})
            r05 = tgt.get('raw_detector_baseline', {})
            exp_checks = {
                'a_target_05_holdout_f1_ge_raw': bool(float(h05.get('f1', 0)) >= float(r05.get('f1', 1)) - 1e-12),
                'b_target_05_holdout_auroc_ge_raw': bool(float(h05.get('auroc', 0)) >= float(r05.get('auroc', 1)) - 1e-12),
            }
            if gate_v.get('seed_level_checks') != exp_checks:
                err(f'{v}: gate seed-level checks mismatch')
            if gate_v.get('seed') != seed:
                err(f'{v}: gate seed mismatch')

    if raw_thr_values and not all(_close(x, raw_thr_values[0]) for x in raw_thr_values):
        err('raw threshold differs across variants')
    if len(raw_metric_snapshots) == 2:
        for seq in SEQUENCES:
            for k in REQUIRED_METRICS:
                if raw_metric_snapshots['adapt150'].get(seq, {}).get(k) is None or raw_metric_snapshots['adapt350'].get(seq, {}).get(k) is None:
                    continue
                if abs(float(raw_metric_snapshots['adapt150'][seq][k]) - float(raw_metric_snapshots['adapt350'][seq][k])) > 1e-12:
                    err(f'raw baseline metric differs across variants: {seq}/{k}')
    if not isinstance(payload.get('limits'), list) or len(payload.get('limits', [])) < 8:
        err('limits list too short or missing')
    else:
        limits_blob = ' '.join(str(x).lower() for x in payload['limits'])
        for kw in ('tracking', 'holdout', 'advisory', 'single'):
            if kw not in limits_blob:
                err(f'limits missing caveat keyword: {kw}')
    if not isinstance(payload.get('gate', {}).get('two_seed_checks_pending_aggregate'), list) or len(payload.get('gate', {}).get('two_seed_checks_pending_aggregate', [])) != 3:
        err('gate two_seed_checks_pending_aggregate missing/incorrect')
    return {
        'ok': not errors,
        'errors': errors,
        'checkpoint_sha256': ckpt_verify,
        'temperature': payload.get('temperature'),
        'threshold': payload.get('threshold'),
        'raw_threshold': payload.get('raw_threshold'),
        'pooled_f1_threshold_control': payload.get('pooled_f1_threshold_control'),
        'device': payload.get('device'),
    }


def run_node(tid, m):
    with QUEUE_LOCK:
        st = QueueStore(QUEUE)
        tasks = {x['id']: x for x in st.status()['plan']['tasks']}
        if tid not in tasks:
            st.enqueue(task_obj(tid, m), OWNER)
            log(f'{tid}: enqueued')
        elif tasks[tid]['state'] in TERMINAL_STATES:
            st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for adapt wave seeds 437/438')
            log(f'{tid}: requeued terminal task (was {tasks[tid]["state"]})')
        else:
            log(f"{tid}: existing task state={tasks[tid]['state']} (not requeued)")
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
        setup_out = client.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/out')[1].read()
        if client.exec_command(f'test -d {remote}/scripts && test -d {remote}/data && test -d {remote}/out && echo OK')[1].read().decode('utf-8', 'replace').strip() != 'OK':
            raise RuntimeError('remote directory setup failed')
        sftp = client.open_sftp()
        upload_plan = [('scripts/mot17_proposal_calibration_multiseq_adapt.py', SCRIPT)]
        put(sftp, SCRIPT, remote + '/scripts/mot17_proposal_calibration_multiseq_adapt.py')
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
            f'python3 -u scripts/mot17_proposal_calibration_multiseq_adapt.py '
            f'--data-root data --out out --device cuda:0 --seed {seed} --epochs 80 --batch-size 512'
        )
        rr['command'] = cmd
        _, out_stream, err_stream = client.exec_command(cmd)
        stdout = out_stream.read().decode('utf-8', 'replace')
        stderr = err_stream.read().decode('utf-8', 'replace')
        code = out_stream.channel.recv_exit_status()
        rr['returncode'] = code
        rr['stdout_tail'] = sanitize_text(stdout[-6000:])
        rr['stderr_tail'] = sanitize_text(stderr[-8000:])
        remote_out_names = ['result.json'] + [f'result_{v}.pt' for v in VARIANTS]
        remote_out_shas = {}
        for name in remote_out_names:
            try:
                rsha = remote_sha256(client, [remote + '/out/' + name])
                remote_out_shas[name] = rsha.get(remote + '/out/' + name)
            except Exception as exc:
                rr.setdefault('remote_hash_errors', []).append(f'{name}: {sanitize_text(repr(exc))}')
        rr['remote_artifact_sha256'] = remote_out_shas
        sftp = client.open_sftp()
        downloads = [('result.json', 'result.json')] + [(f'result_{v}.pt', f'result_{v}.pt') for v in VARIANTS]
        for remote_name, local_name in downloads:
            try:
                sftp.get(remote + '/out/' + remote_name, str(local / local_name))
            except IOError:
                rr.setdefault('missing', []).append(remote_name)
        try:
            rr['remote_out_listing'] = sanitize_text(client.exec_command(f'ls -la {remote}/out')[1].read().decode('utf-8', 'replace')[-1600:])
        except Exception:
            pass
        sftp.close()
        sftp = None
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
            xcheck[local_name] = {
                'remote_sha256': rs, 'local_sha256': ls, 'match': bool(rs) and rs == ls,
                'relative_path': f'{ARTIFACT_REL}/{tid}/{local_name}',
            }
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
            detail = f"returncode=0; verification_ok=true; checkpoints={json.dumps({v: verification['checkpoint_sha256'][v]['local_sha256'] for v in VARIANTS if v in verification.get('checkpoint_sha256', {})}, sort_keys=True)}"
        else:
            outcome = 'failed'
            detail = sanitize_text(f"returncode={code}; verification_errors={'; '.join(verification.get('errors', []))[:400]}")
    except Exception as exc:
        rr['exception'] = sanitize_text(repr(exc))
        outcome = 'failed'
        detail = sanitize_text(repr(exc))[:400]
        log(f'{tid}: runner exception {rr["exception"]}')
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
                try:
                    client.exec_command(f'rmdir {BASE} 2>/dev/null || true')[1].read()
                except Exception:
                    pass
                absent = client.exec_command(f'test ! -e {remote} && echo REMOTE_ABSENT')[1].read().decode('utf-8', 'replace').strip()
                rr['remote_absent_after_cleanup'] = absent == 'REMOTE_ABSENT'
                base_absent = client.exec_command(f'test ! -e {BASE} && echo BASE_ABSENT')[1].read().decode('utf-8', 'replace').strip()
                rr['base_absent_after_task_cleanup'] = base_absent == 'BASE_ABSENT'
            except Exception as exc:
                rr['remote_cleanup_error'] = sanitize_text(repr(exc))
                rr['remote_absent_after_cleanup'] = False
            try:
                client.close()
            except Exception:
                pass
        try:
            with QUEUE_LOCK:
                release = st.release(tid, OWNER, claim['fence_token'], outcome, detail)
            rr['released'] = {'outcome': outcome, 'detail': sanitize_text(detail), 'digest': release.get('digest') if isinstance(release, dict) else None}
            log(f'{tid}: released outcome={outcome}')
        except Exception as exc:
            rr['release_error'] = sanitize_text(repr(exc))
            log(f'{tid}: release failed: {rr["release_error"]}')
        rr_safe = sanitize_obj(rr)
        (local / 'runner_result.json').write_text(json.dumps(rr_safe, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')
        rr = rr_safe
    return rr


def safe_run(tid, m):
    try:
        return run_node(tid, m)
    except Exception as exc:
        log(f'{tid}: runner exception {sanitize_text(repr(exc))}')
        return {'task_id': tid, 'resource': m['resource'], 'seed': m['seed'], 'returncode': -1, 'error': sanitize_text(repr(exc))}


def mean_dicts(dicts):
    dicts = [d for d in dicts if isinstance(d, dict)]
    if not dicts:
        return None
    keys = [k for k in dicts[0].keys() if all(isinstance(d.get(k), (int, float)) and not isinstance(d.get(k), bool) for d in dicts)]
    return {k: float(sum(float(d[k]) for d in dicts) / len(dicts)) for k in keys}


def _mean(values):
    vals = [float(v) for v in values if isinstance(v, (int, float)) and not isinstance(v, bool)]
    if not vals:
        return None
    return float(sum(vals) / len(vals))


def _range(values):
    vals = [float(v) for v in values if isinstance(v, (int, float)) and not isinstance(v, bool)]
    if not vals:
        return None
    return float(max(vals) - min(vals))


def metric_subset(m):
    return {k: float(m[k]) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc') if k in m}


def delta(a, b):
    return {k: float(a[k]) - float(b[k]) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc') if k in a and k in b}


def delta_numeric(a, b):
    return {k: float(a[k]) - float(b[k]) for k in a if k in b and isinstance(a[k], (int, float)) and not isinstance(a[k], bool) and isinstance(b[k], (int, float)) and not isinstance(b[k], bool)}


def extract_previous_aggregate(prev_agg, prev_sha):
    errors = []
    info = {
        'quoted': True,
        'source_artifact': {
            'path': PREV_MULTISEQ3_REL,
            'sha256': prev_sha,
            'expected_sha256': PREV_MULTISEQ3_SHA,
            'match': prev_sha == PREV_MULTISEQ3_SHA,
            'schema': prev_agg.get('schema'),
            'wave': prev_agg.get('wave'),
        },
        'threshold_rule': 'macro_f1_calib_4seq',
        'scope': 'old four-seed completely held-out MOT17-05 all frames [1,837] (05 unseen; no 05 train/calib); quoted, not recomputed',
        'seeds': OLD_SEEDS,
    }
    if prev_sha != PREV_MULTISEQ3_SHA:
        errors.append('previous aggregate sha mismatch')
    if prev_agg.get('wave') != 'MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-WAVE-20270102':
        errors.append('previous aggregate wave mismatch')
    four = prev_agg.get('four_seed')
    if not isinstance(four, dict):
        errors.append('previous aggregate four_seed missing')
        return {'ok': False, 'errors': errors, 'info': info}
    if four.get('seeds') != OLD_SEEDS:
        errors.append('previous four_seed seeds mismatch')
    per_seq = four.get('per_sequence', {})
    for seq in SEQUENCES:
        if seq not in per_seq:
            errors.append(f'previous four_seed per_sequence missing {seq}')
    old05 = per_seq.get(TARGET_SEQUENCE, {})
    head = old05.get('head', {})
    raw = old05.get('raw_detector_baseline', {})
    mean_h = head.get('mean', {})
    range_h = head.get('range', {})
    per_seed_h = head.get('per_seed', {})
    mean_raw = raw.get('mean', {})
    for key, qkey in (('f1', 'head_f1_mean'), ('auroc', 'head_auroc_mean'), ('precision', 'head_precision_mean'), ('recall', 'head_recall_mean'), ('threshold', 'head_threshold_mean')):
        if key not in mean_h or not _close(mean_h[key], EXPECTED_OLD_05[qkey]):
            errors.append(f'old aggregate 05 head mean {key} mismatch')
    for key, qkey in (('f1', 'head_f1_range'), ('auroc', 'head_auroc_range'), ('threshold', 'head_threshold_range')):
        if key not in range_h or not _close(range_h[key], EXPECTED_OLD_05[qkey]):
            errors.append(f'old aggregate 05 head range {key} mismatch')
    for key, qkey in (('f1', 'raw_f1'), ('auroc', 'raw_auroc'), ('precision', 'raw_precision'), ('recall', 'raw_recall'), ('threshold', 'raw_threshold')):
        if key not in mean_raw or not _close(mean_raw[key], EXPECTED_OLD_05[qkey]):
            errors.append(f'old aggregate 05 raw mean {key} mismatch')
    for s in OLD_SEEDS:
        sk = str(s)
        ps = per_seed_h.get(sk, {})
        if not _close(ps.get('f1', -1), EXPECTED_OLD_05['head_f1_per_seed'][sk]):
            errors.append(f'old aggregate 05 per_seed {sk} f1 mismatch')
        if not _close(ps.get('auroc', -1), EXPECTED_OLD_05['head_auroc_per_seed'][sk]):
            errors.append(f'old aggregate 05 per_seed {sk} auroc mismatch')
        if not _close(ps.get('threshold', -1), EXPECTED_OLD_05['head_thresholds_per_seed'][sk]):
            errors.append(f'old aggregate 05 per_seed {sk} threshold mismatch')
    thresholds = four.get('thresholds', {})
    if set(thresholds.get('threshold', {}).get('per_seed', {}).keys()) != set(EXPECTED_OLD_05['head_thresholds_per_seed'].keys()):
        errors.append('old aggregate four_seed threshold keys mismatch')
    else:
        for s in OLD_SEEDS:
            sk = str(s)
            if not _close(thresholds['threshold']['per_seed'][sk], EXPECTED_OLD_05['head_thresholds_per_seed'][sk]):
                errors.append(f'old aggregate threshold {sk} mismatch')
            if not _close(thresholds.get('temperature', {}).get('per_seed', {}).get(sk, -1), EXPECTED_OLD_05['temperatures_per_seed'][sk]):
                errors.append(f'old aggregate temperature {sk} mismatch')
    old_gate_status = prev_agg.get('gate', {}).get('four_seed_433_436_status')
    if old_gate_status != EXPECTED_OLD_05['old_gate_status']:
        errors.append(f'old aggregate four-seed gate status unexpected: {old_gate_status!r}')
    info.update({
        'head_05_seed_mean': mean_h,
        'head_05_range': range_h,
        'head_05_per_seed': per_seed_h,
        'raw_05_mean': mean_raw,
        'raw_05_per_seed': raw.get('per_seed', {}),
        'thresholds_four_seed': thresholds,
        'old_gate_status_four_seed': old_gate_status,
        'old_gate_status_seeds_435_436': prev_agg.get('gate', {}).get('seeds_435_436_status'),
        'seen_seed_mean': {
            seq: {
                'head': per_seq.get(seq, {}).get('head', {}).get('mean'),
                'head_range': per_seq.get(seq, {}).get('head', {}).get('range'),
                'head_per_seed': per_seq.get(seq, {}).get('head', {}).get('per_seed'),
                'raw_detector_baseline': per_seq.get(seq, {}).get('raw_detector_baseline', {}).get('mean'),
                'raw_range': per_seq.get(seq, {}).get('raw_detector_baseline', {}).get('range'),
            } for seq in SEEN_SEQUENCES
        },
        'old_four_seed_raw_scope_note': 'Quoted old raw baseline uses old 4-seq macro threshold 0.62 and all-837 05 scope; new raw baseline uses new 5-seq macro threshold and [501,837] 05 scope.',
    })
    return {'ok': not errors, 'errors': errors, 'info': info}


def verify_embedded_quotes(payloads, old_info):
    errors = []
    for p in payloads:
        refs = p.get('comparison_references', {})
        q = refs.get('old_four_seed_completely_heldout_05_all837')
        check_old_quote_object(q, f"seed {p.get('seed')} embedded old quote", errors)
        ref_sha = p.get('provenance', {}).get('reference_artifact_sha256', {}).get('previous_multiseq3_aggregate')
        if ref_sha != PREV_MULTISEQ3_SHA:
            errors.append(f"seed {p.get('seed')} provenance reference sha mismatch")
    return {
        'ok': not errors,
        'errors': errors,
        'note': 'All embedded quoted old four-seed 05 all-837 baselines match the SHA-verified previous aggregate and expected constants.',
    }


def verify_raw_consistency(payloads):
    errors = []
    if len(payloads) != 2:
        return {'ok': False, 'errors': ['expected 2 payloads']}
    base_raw_thr = payloads[0].get('raw_threshold', {}).get('adapt150')
    base_seq = {seq: payloads[0].get('per_sequence_metrics', {}).get('adapt150', {}).get(seq, {}).get('raw_detector_baseline', {}) for seq in SEQUENCES}
    for p in payloads:
        seed = p.get('seed')
        for v in VARIANTS:
            rt = p.get('raw_threshold', {}).get(v)
            if rt is None or not _close(rt, base_raw_thr):
                errors.append(f'seed {seed} variant {v} raw threshold differs')
            for seq in SEQUENCES:
                rm = p.get('per_sequence_metrics', {}).get(v, {}).get(seq, {}).get('raw_detector_baseline', {})
                for key in REQUIRED_METRICS:
                    if key not in rm or abs(float(rm[key]) - float(base_seq[seq][key])) > 1e-12:
                        errors.append(f'seed {seed} variant {v} {seq} raw {key} differs from reference')
    return {
        'ok': not errors,
        'errors': errors[:80],
        'raw_threshold_reference': base_raw_thr,
        'note': 'Raw baseline threshold and holdout metrics verified identical across both variants and both seeds (raw threshold depends only on shared 5-sequence calib raw confidence).',
    }


def aggregate_two_seed(payloads):
    out = {}
    if len(payloads) != 2:
        return out
    by_seed = {int(p['seed']): p for p in payloads}
    for v in VARIANTS:
        if not all(v in p.get('variants_detail', {}) for p in payloads):
            continue
        per_seq = {}
        for seq in SEQUENCES:
            heads = {str(s): by_seed[s]['per_sequence_metrics'][v][seq]['head'] for s in NEW_SEEDS}
            raws = {str(s): by_seed[s]['per_sequence_metrics'][v][seq]['raw_detector_baseline'] for s in NEW_SEEDS}
            ent = {
                'head': mean_dicts(heads.values()),
                'head_per_seed': heads,
                'head_auroc_threshold_independent': _mean([by_seed[s]['per_sequence_metrics'][v][seq]['head_auroc_threshold_independent'] for s in NEW_SEEDS]),
                'raw_detector_baseline': mean_dicts(raws.values()),
                'raw_detector_baseline_per_seed': raws,
                'raw_auroc_threshold_independent': _mean([by_seed[s]['per_sequence_metrics'][v][seq]['raw_auroc_threshold_independent'] for s in NEW_SEEDS]),
            }
            ent['delta_head_minus_raw'] = delta_numeric(ent['head'], ent['raw_detector_baseline'])
            if seq == TARGET_SEQUENCE:
                seg_out = {}
                for seg_name in TARGET_SEGMENTS:
                    seg_ps = {str(s): by_seed[s]['per_sequence_metrics'][v][seq]['holdout_segment_robustness_descriptive']['segments'][seg_name] for s in NEW_SEEDS}
                    seg_heads = {s: d['head'] for s, d in seg_ps.items()}
                    seg_raws = {s: d['raw_detector_baseline'] for s, d in seg_ps.items()}
                    seg_out[seg_name] = {
                        'frames': TARGET_SEGMENTS[seg_name],
                        'frame_count': TARGET_SEGMENTS[seg_name][1] - TARGET_SEGMENTS[seg_name][0] + 1,
                        'head_per_seed': seg_heads,
                        'raw_detector_baseline_per_seed': seg_raws,
                        'head_seed_mean': mean_dicts(seg_heads.values()),
                        'raw_detector_baseline_seed_mean': mean_dicts(seg_raws.values()),
                        'head_auroc_seed_mean': _mean([seg_heads[s]['auroc'] for s in seg_heads]),
                        'raw_auroc_seed_mean': _mean([seg_raws[s]['auroc'] for s in seg_raws]),
                    }
                    seg_out[seg_name]['delta_head_minus_raw_seed_mean'] = delta_numeric(seg_out[seg_name]['head_seed_mean'], seg_out[seg_name]['raw_detector_baseline_seed_mean'])
                ent['holdout_segment_robustness_descriptive_seed_mean'] = {
                    'note': 'Descriptive front/back halves with same per-seed thresholds/temperature; no reselection; not part of gate.',
                    'segments': seg_out,
                }
            per_seq[seq] = ent
        groups = {}
        for grp in ALL_GROUPS:
            g0 = by_seed[NEW_SEEDS[0]]['aggregation'][v][grp]
            g_out = {
                'sequences': g0.get('sequences'), 'sequence_count': g0.get('sequence_count'),
                'pooled': {}, 'macro': {}, 'head_auroc_threshold_independent': {},
                'pooled_threshold_control': {'pooled': {}, 'macro': {}, 'thresholds': {}},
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
            for aggname in ('pooled', 'macro'):
                for branch in ('head', 'raw_detector_baseline', 'delta_head_minus_raw'):
                    g_out['pooled_threshold_control'][aggname][branch] = mean_dicts([c[aggname][branch] for c in ctrl])
            for key in ('head_threshold', 'raw_detector_threshold'):
                vals = [c['thresholds'][key] for c in ctrl]
                g_out['pooled_threshold_control']['thresholds'][key] = _mean(vals)
            groups[grp] = g_out
        thresholds = {}
        for key in ('temperature', 'threshold', 'raw_threshold'):
            vals = {str(s): float(by_seed[s][key][v]) for s in NEW_SEEDS}
            thresholds[key] = {'per_seed': vals, 'mean': _mean(vals.values()), 'range': _range(vals.values()), 'min': min(vals.values()), 'max': max(vals.values())}
        out[v] = {'seeds': list(NEW_SEEDS), 'per_sequence': per_seq, 'aggregation': groups, 'thresholds': thresholds}
    return out


def build_evidence_verification(payloads, runs):
    payload_by_tid = {r['task_id']: r.get('result') for r in runs}
    per_run = []
    for e in runs:
        tid = e['task_id']
        rr = e.get('runner_result') or {}
        payload = payload_by_tid.get(tid)
        ckpts = {}
        for v in VARIANTS:
            fp = ARTIFACT_ROOT / tid / ('result_' + v + '.pt')
            local_sha = sha256_file(fp) if fp.exists() else None
            local_bytes = fp.stat().st_size if fp.exists() else None
            if isinstance(payload, dict):
                json_sha = payload.get('checkpoint_sha256', {}).get(v)
                detail = payload.get('variants_detail', {}).get(v, {}).get('checkpoint', {})
                detail_sha = detail.get('sha256')
                detail_bytes = detail.get('bytes')
                json_bytes = payload.get('checkpoint_bytes', {}).get(v)
            else:
                json_sha = detail_sha = detail_bytes = json_bytes = None
            remote_sha = (rr.get('remote_artifact_sha256') or {}).get('result_' + v + '.pt')
            local_artifact_sha = (rr.get('local_artifact_sha256') or {}).get('result_' + v + '.pt')
            dl = (rr.get('download_sha_check') or {}).get('result_' + v + '.pt', {})
            match = bool(local_sha) and local_sha == json_sha == detail_sha == remote_sha == local_artifact_sha == dl.get('local_sha256') and dl.get('match') is True and dl.get('remote_sha256') == remote_sha
            ckpts[v] = {
                'relative_path': f'{ARTIFACT_REL}/{tid}/result_{v}.pt',
                'file': 'result_' + v + '.pt',
                'bytes_local': local_bytes, 'bytes_json': json_bytes, 'bytes_detail': detail_bytes,
                'local_sha256': local_sha, 'json_sha256': json_sha, 'detail_sha256': detail_sha, 'remote_sha256': remote_sha,
                'match': match,
                'bytes_match': bool(local_bytes is not None and local_bytes == json_bytes == detail_bytes),
            }
        rj_fp = ARTIFACT_ROOT / tid / 'result.json'
        rj_local_sha = sha256_file(rj_fp) if rj_fp.exists() else None
        rj_remote_sha = (rr.get('remote_artifact_sha256') or {}).get('result.json')
        rj_dl = (rr.get('download_sha_check') or {}).get('result.json', {})
        rj_local_artifact_sha = (rr.get('local_artifact_sha256') or {}).get('result.json')
        rj_match = bool(rj_local_sha) and rj_local_sha == rj_remote_sha == rj_local_artifact_sha == rj_dl.get('local_sha256') and rj_dl.get('match') is True
        uploaded_sha_match = bool((rr.get('upload_plan') or {}).get('sha_match') is True and (rr.get('upload_plan') or {}).get('local_sha256') == (rr.get('upload_plan') or {}).get('remote_sha256'))
        cleanup_ok = bool(rr.get('remote_cleanup') == 'REMOTE_CLEANED' and rr.get('remote_absent_after_cleanup') is True)
        verification_ok = bool(rr.get('verification', {}).get('ok') is True) and all(c['match'] and c['bytes_match'] for c in ckpts.values()) and all((x or {}).get('match') is True for x in (rr.get('download_sha_check') or {}).values())
        release_ok = bool((rr.get('released') or {}).get('outcome') == 'done')
        per_run.append({
            'task_id': tid, 'resource': e.get('resource'), 'seed': e.get('seed'), 'owner': OWNER,
            'returncode': e.get('returncode'),
            'returncode_zero': e.get('returncode') == 0,
            'result_json': {'relative_path': f'{ARTIFACT_REL}/{tid}/result.json', 'local_sha256': rj_local_sha, 'remote_sha256': rj_remote_sha, 'match': rj_match},
            'checkpoints': ckpts,
            'upload_plan': {'files': (rr.get('upload_plan') or {}).get('files'), 'sha_match': uploaded_sha_match,
                            'local_sha256': (rr.get('upload_plan') or {}).get('local_sha256'), 'remote_sha256': (rr.get('upload_plan') or {}).get('remote_sha256')},
            'remote_cleanup': rr.get('remote_cleanup'), 'remote_absent_after_cleanup': rr.get('remote_absent_after_cleanup'),
            'base_absent_after_task_cleanup': rr.get('base_absent_after_task_cleanup'),
            'released': rr.get('released'),
            'release_ok': release_ok,
            'verification_ok': verification_ok,
            'verification_errors': (rr.get('verification') or {}).get('errors', []),
            'runner_exception': rr.get('exception'),
            'cleanup_ok': cleanup_ok,
        })
    all_returncodes_zero = all(x['returncode_zero'] for x in per_run)
    all_remote_local_sha_match = all((x['result_json']['match'] and all(c['match'] for c in x['checkpoints'].values())) for x in per_run)
    all_upload_sha_match = all(x['upload_plan']['sha_match'] for x in per_run)
    all_checkpoints_bytes_match = all(all(c['bytes_match'] for c in x['checkpoints'].values()) for x in per_run)
    all_cleanup_ok = all(x['cleanup_ok'] for x in per_run)
    all_release_ok = all(x['release_ok'] for x in per_run)
    all_ok = bool(len(per_run) == len(TASKS) and all_returncodes_zero and all_remote_local_sha_match and all_upload_sha_match and all_checkpoints_bytes_match and all_cleanup_ok and all_release_ok and all(x['verification_ok'] for x in per_run))
    return {
        'all_runs_returncode_zero': all_returncodes_zero,
        'all_remote_local_sha_match': all_remote_local_sha_match,
        'all_upload_sha_match': all_upload_sha_match,
        'all_checkpoint_bytes_local_json_detail_match': all_checkpoints_bytes_match,
        'all_remote_tmp_task_cleanup_verified': all_cleanup_ok,
        'all_queue_releases_ok': all_release_ok,
        'all_ok': all_ok,
        'per_run': per_run,
    }


def build_gate(payloads, seed_mean, evidence):
    by_seed = {int(p['seed']): p for p in payloads}
    ev_by_tid = {x['task_id']: x for x in evidence.get('per_run', [])}
    integrity = bool(len(payloads) == 2 and len(seed_mean) == 2 and all(ev_by_tid.get(tid, {}).get('verification_ok') and ev_by_tid.get(tid, {}).get('returncode_zero') and ev_by_tid.get(tid, {}).get('cleanup_ok') and ev_by_tid.get(tid, {}).get('release_ok') for tid in TASKS))
    assessments = {}
    for v in VARIANTS:
        per_seed_checks = {}
        per_seed_evidence = {}
        for s in NEW_SEEDS:
            p = by_seed.get(s)
            if not p:
                per_seed_checks[str(s)] = {'a_target_05_holdout_f1_ge_raw': False, 'b_target_05_holdout_auroc_ge_raw': False}
                continue
            h = p['per_sequence_metrics'][v][TARGET_SEQUENCE]['head']
            r = p['per_sequence_metrics'][v][TARGET_SEQUENCE]['raw_detector_baseline']
            checks_s = {
                'a_target_05_holdout_f1_ge_raw': bool(float(h['f1']) >= float(r['f1']) - 1e-12),
                'b_target_05_holdout_auroc_ge_raw': bool(float(h['auroc']) >= float(r['auroc']) - 1e-12),
            }
            per_seed_checks[str(s)] = checks_s
            per_seed_evidence[str(s)] = {
                'target_05_head_f1': float(h['f1']), 'target_05_raw_f1': float(r['f1']),
                'target_05_head_auroc': float(h['auroc']), 'target_05_raw_auroc': float(r['auroc']),
                'head_threshold': float(p['threshold'][v]), 'raw_threshold': float(p['raw_threshold'][v]), 'temperature': float(p['temperature'][v]),
            }
        if len(seed_mean) == 2 and v in seed_mean:
            sm = seed_mean[v]
            seen_f1 = {seq: float(sm['per_sequence'][seq]['head']['f1']) for seq in SEEN_SEQUENCES}
            seen_auroc = {seq: float(sm['per_sequence'][seq]['head']['auroc']) for seq in SEEN_SEQUENCES}
            raw_f1 = {seq: float(sm['per_sequence'][seq]['raw_detector_baseline']['f1']) for seq in SEEN_SEQUENCES}
            raw_auroc = {seq: float(sm['per_sequence'][seq]['raw_detector_baseline']['auroc']) for seq in SEEN_SEQUENCES}
            thr_vals = {str(s): float(sm['thresholds']['threshold']['per_seed'][str(s)]) for s in NEW_SEEDS}
            thr_range = float(sm['thresholds']['threshold']['range'])
            raw_thr_vals = {str(s): float(sm['thresholds']['raw_threshold']['per_seed'][str(s)]) for s in NEW_SEEDS}
            temp_vals = {str(s): float(sm['thresholds']['temperature']['per_seed'][str(s)]) for s in NEW_SEEDS}
        else:
            seen_f1 = seen_auroc = raw_f1 = raw_auroc = thr_vals = raw_thr_vals = temp_vals = {}
            thr_range = None
        checks = {
            'a_target_05_holdout_f1_ge_raw_both_seeds': all(per_seed_checks[str(s)]['a_target_05_holdout_f1_ge_raw'] for s in NEW_SEEDS),
            'b_target_05_holdout_auroc_ge_raw_both_seeds': all(per_seed_checks[str(s)]['b_target_05_holdout_auroc_ge_raw'] for s in NEW_SEEDS),
            'c_seen_holdout_seed_mean_f1_ge_raw_all_seqs': bool(seen_f1 and all(seen_f1[seq] >= raw_f1[seq] - 1e-12 for seq in SEEN_SEQUENCES)),
            'd_seen_holdout_seed_mean_auroc_gt_raw_all_seqs': bool(seen_auroc and all(seen_auroc[seq] > raw_auroc[seq] for seq in SEEN_SEQUENCES)),
            'e_head_threshold_two_seed_range_le_0_05': bool(thr_range is not None and thr_range <= 0.05 + 1e-12),
        }
        failed = [k for k, ok in checks.items() if not ok]
        status = 'advisory_candidate' if (integrity and all(checks.values())) else 'diagnostic_only'
        label = 'advisory-candidate' if status == 'advisory_candidate' else 'diagnostic'
        if not integrity:
            failed.append('integrity_precondition_verified_artifacts_and_zero_returncodes')
        assessments[v] = {
            'variant': v,
            'seeds': list(NEW_SEEDS),
            'status': status,
            'admission_label': label,
            'integrity_precondition_verified_artifacts_and_zero_returncodes': integrity,
            'checks': checks,
            'checks_scope': {
                'a_target_05_holdout_f1_ge_raw_both_seeds': 'per seed (437,438), target 05 holdout [501,837], each seed head F1 >= raw F1 (tolerance 1e-12)',
                'b_target_05_holdout_auroc_ge_raw_both_seeds': 'per seed (437,438), target 05 holdout [501,837], each seed head AUROC >= raw AUROC (tolerance 1e-12)',
                'c_seen_holdout_seed_mean_f1_ge_raw_all_seqs': 'unweighted two-seed mean head F1 >= raw F1 for each seen sequence 02/04/09/10 (tolerance 1e-12)',
                'd_seen_holdout_seed_mean_auroc_gt_raw_all_seqs': 'unweighted two-seed mean head AUROC > raw AUROC (strict) for each seen sequence 02/04/09/10',
                'e_head_threshold_two_seed_range_le_0_05': 'max-min of head thresholds across seeds 437/438 <= 0.05 (tolerance 1e-12)',
            },
            'per_seed_checks': per_seed_checks,
            'per_seed_evidence': per_seed_evidence,
            'evidence': {
                'target_05_head_f1_per_seed': {str(s): per_seed_evidence[str(s)]['target_05_head_f1'] for s in NEW_SEEDS if str(s) in per_seed_evidence},
                'target_05_raw_f1_per_seed': {str(s): per_seed_evidence[str(s)]['target_05_raw_f1'] for s in NEW_SEEDS if str(s) in per_seed_evidence},
                'target_05_head_auroc_per_seed': {str(s): per_seed_evidence[str(s)]['target_05_head_auroc'] for s in NEW_SEEDS if str(s) in per_seed_evidence},
                'target_05_raw_auroc_per_seed': {str(s): per_seed_evidence[str(s)]['target_05_raw_auroc'] for s in NEW_SEEDS if str(s) in per_seed_evidence},
                'seen_holdout_head_f1_seed_mean': seen_f1,
                'seen_holdout_raw_f1': raw_f1,
                'seen_holdout_delta_f1_seed_mean_minus_raw': {seq: float(seen_f1[seq] - raw_f1[seq]) for seq in SEEN_SEQUENCES if seq in seen_f1 and seq in raw_f1},
                'seen_holdout_head_auroc_seed_mean': seen_auroc,
                'seen_holdout_raw_auroc': raw_auroc,
                'seen_holdout_delta_auroc_seed_mean_minus_raw': {seq: float(seen_auroc[seq] - raw_auroc[seq]) for seq in SEEN_SEQUENCES if seq in seen_auroc and seq in raw_auroc},
                'head_threshold_per_seed': thr_vals,
                'head_threshold_range': thr_range,
                'head_threshold_range_limit': 0.05,
                'raw_threshold_per_seed': raw_thr_vals,
                'temperature_per_seed': temp_vals,
                'checkpoints': {str(s): {v: {
                    'relative_path': f'{ARTIFACT_REL}/{tid}/result_{v}.pt',
                    'bytes': ev_by_tid.get(tid, {}).get('checkpoints', {}).get(v, {}).get('bytes_local'),
                    'sha256': ev_by_tid.get(tid, {}).get('checkpoints', {}).get(v, {}).get('local_sha256'),
                }} for s, tid in zip(NEW_SEEDS, TASKS.keys())},
            },
            'failed_checks': failed,
            'rule': 'Transparent post-hoc descriptive admission gate: advisory_candidate only if integrity precondition and all checks (a)-(e) pass; otherwise diagnostic_only. No rule changes and no seed cherry-picking. Even advisory-candidate remains advisory-only/effect-free, single fixed split, two seeds, target-adapted evidence; not a release or execution authorization.',
        }
    return {
        'rule': 'Transparent post-hoc descriptive gate, defined before running: for each variant, (a) each seed 05 holdout F1 >= raw F1; (b) each seed 05 holdout AUROC >= raw AUROC; (c) seen-sequence holdout seed-mean F1 >= raw for each seen sequence; (d) seen-sequence holdout seed-mean AUROC > raw for each seen sequence; (e) head threshold two-seed range <= 0.05. Only variants passing all checks are labelled advisory-candidate, otherwise diagnostic. Rules were not adjusted and seeds were not cherry-picked.',
        'scope': 'seeds_437_438',
        'raw_baseline_note': 'Raw baseline uses the new 5-sequence macro-F1 threshold selected on merged calib (including 05 calib [351,500]); target 05 raw metrics are [501,837] only.',
        'per_variant': assessments,
        'summary': {v: {'status': assessments[v]['status'], 'admission_label': assessments[v]['admission_label'], 'failed_checks': assessments[v]['failed_checks'], 'integrity_precondition': assessments[v]['integrity_precondition_verified_artifacts_and_zero_returncodes']} for v in assessments},
    }


def build_analysis(seed_mean, payloads, old_info, runs, evidence):
    if isinstance(old_info, dict) and isinstance(old_info.get('info'), dict):
        old_info = old_info['info']
    by_seed = {int(p['seed']): p for p in payloads}
    if len(payloads) != 2 or len(seed_mean) != 2:
        return None
    evidence_by_task = {x['task_id']: x for x in evidence.get('per_run', [])}
    target = {}
    for v in VARIANTS:
        sm = seed_mean[v]
        tsm = sm['per_sequence'][TARGET_SEQUENCE]
        per_seed = {}
        for s in NEW_SEEDS:
            p = by_seed[s]
            h = p['per_sequence_metrics'][v][TARGET_SEQUENCE]['head']
            r = p['per_sequence_metrics'][v][TARGET_SEQUENCE]['raw_detector_baseline']
            segs = p['per_sequence_metrics'][v][TARGET_SEQUENCE]['holdout_segment_robustness_descriptive']['segments']
            per_seed[str(s)] = {
                'evaluated_frames': [501, 837], 'frame_count': 337,
                'head': {'f1': float(h['f1']), 'auroc': float(h['auroc']), 'precision': float(h['precision']), 'recall': float(h['recall']), 'threshold': float(h['threshold']), 'temperature': float(p['temperature'][v]), 'threshold_rule': THRESHOLD_RULE},
                'raw_detector_baseline': {'f1': float(r['f1']), 'auroc': float(r['auroc']), 'precision': float(r['precision']), 'recall': float(r['recall']), 'threshold': float(r['threshold'])},
                'delta_head_minus_raw': {'f1': float(h['f1'] - r['f1']), 'auroc': float(h['auroc'] - r['auroc']), 'precision': float(h['precision'] - r['precision']), 'recall': float(h['recall'] - r['recall'])},
                'gate_seed_checks': {'a_f1_ge_raw': bool(float(h['f1']) >= float(r['f1']) - 1e-12), 'b_auroc_ge_raw': bool(float(h['auroc']) >= float(r['auroc']) - 1e-12)},
                'front_back_segments_descriptive': {seg_name: {'frames': TARGET_SEGMENTS[seg_name], 'head': {'f1': float(segs[seg_name]['head']['f1']), 'auroc': float(segs[seg_name]['head']['auroc'])}, 'raw_detector_baseline': {'f1': float(segs[seg_name]['raw_detector_baseline']['f1']), 'auroc': float(segs[seg_name]['raw_detector_baseline']['auroc'])}, 'delta_head_minus_raw': {'f1': float(segs[seg_name]['head']['f1'] - segs[seg_name]['raw_detector_baseline']['f1']), 'auroc': float(segs[seg_name]['head']['auroc'] - segs[seg_name]['raw_detector_baseline']['auroc'])}} for seg_name in TARGET_SEGMENTS},
            }
        seg_mean = {}
        for seg_name in TARGET_SEGMENTS:
            seg_mean[seg_name] = tsm['holdout_segment_robustness_descriptive_seed_mean']['segments'][seg_name]
        target[v] = {
            'sequence': TARGET_SEQUENCE, 'scope': 'MOT17-05 holdout [501,837] (337 frames)',
            'evaluated_frames': [501, 837], 'frame_count': 337, 'proposal_count': int(tsm['head']['proposal_count']) if 'proposal_count' in tsm['head'] else None, 'gt_count': int(tsm['head']['gt_count']) if 'gt_count' in tsm['head'] else None,
            'head_per_seed': {str(s): per_seed[str(s)]['head'] for s in NEW_SEEDS},
            'raw_detector_baseline_per_seed': {str(s): per_seed[str(s)]['raw_detector_baseline'] for s in NEW_SEEDS},
            'head_seed_mean': {'f1': float(tsm['head']['f1']), 'auroc': float(tsm['head']['auroc']), 'precision': float(tsm['head']['precision']), 'recall': float(tsm['head']['recall']), 'threshold_mean': float(sm['thresholds']['threshold']['mean']), 'threshold_range': float(sm['thresholds']['threshold']['range']), 'temperature_mean': float(sm['thresholds']['temperature']['mean']), 'temperature_range': float(sm['thresholds']['temperature']['range'])},
            'raw_detector_baseline_seed_mean': {'f1': float(tsm['raw_detector_baseline']['f1']), 'auroc': float(tsm['raw_detector_baseline']['auroc']), 'precision': float(tsm['raw_detector_baseline']['precision']), 'recall': float(tsm['raw_detector_baseline']['recall']), 'threshold': float(sm['thresholds']['raw_threshold']['mean'])},
            'delta_head_seed_mean_minus_raw': {'f1': float(tsm['head']['f1'] - tsm['raw_detector_baseline']['f1']), 'auroc': float(tsm['head']['auroc'] - tsm['raw_detector_baseline']['auroc']), 'precision': float(tsm['head']['precision'] - tsm['raw_detector_baseline']['precision']), 'recall': float(tsm['head']['recall'] - tsm['raw_detector_baseline']['recall'])},
            'thresholds': {'head_threshold_per_seed': sm['thresholds']['threshold']['per_seed'], 'head_threshold_mean': sm['thresholds']['threshold']['mean'], 'head_threshold_range': sm['thresholds']['threshold']['range'], 'temperature_per_seed': sm['thresholds']['temperature']['per_seed'], 'temperature_mean': sm['thresholds']['temperature']['mean'], 'temperature_range': sm['thresholds']['temperature']['range'], 'raw_threshold_per_seed': sm['thresholds']['raw_threshold']['per_seed'], 'raw_threshold_mean': sm['thresholds']['raw_threshold']['mean']},
            'per_seed_detail': per_seed,
            'front_back_segments_descriptive': {'note': 'Simple front/back half descriptive robustness; thresholds/temperature reused per seed; no reselection; not used in gate.', 'split_definition': 'front_half=[501,669] (169 frames), back_half=[670,837] (168 frames)', 'segments_seed_mean': seg_mean},
        }
    raw_thr = by_seed[NEW_SEEDS[0]]['raw_threshold']['adapt150']
    raw_new = {
        'note': 'New raw detector baseline: threshold selected by the same new 5-sequence macro-F1 rule on merged calib (02/04/09/10 + 05 calib [351,500]); identical across variants and seeds; target 05 metrics are [501,837] only and must not be compared directly to quoted old all-837 raw numbers.',
        'threshold_rule': THRESHOLD_RULE,
        'raw_threshold': float(raw_thr),
        'calib_sequences': list(CALIB_SEQUENCES),
        'target_05_calib_frames': list(TARGET_CALIB),
        'target_05_holdout_frames': list(TARGET_HOLDOUT),
        'per_sequence': {seq: {k: by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['adapt150'][seq]['raw_detector_baseline'][k] for k in REQUIRED_METRICS if k in by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['adapt150'][seq]['raw_detector_baseline']} for seq in SEQUENCES},
        'aggregation': {grp: {'pooled': by_seed[NEW_SEEDS[0]]['aggregation']['adapt150'][grp]['pooled']['raw_detector_baseline'], 'macro': by_seed[NEW_SEEDS[0]]['aggregation']['adapt150'][grp]['macro']['raw_detector_baseline']} for grp in REQUIRED_GROUPS},
        'target_05_front_back_segments_descriptive': {seg_name: {'frames': TARGET_SEGMENTS[seg_name], 'f1': float(by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['adapt150'][TARGET_SEQUENCE]['holdout_segment_robustness_descriptive']['segments'][seg_name]['raw_detector_baseline']['f1']), 'auroc': float(by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['adapt150'][TARGET_SEQUENCE]['holdout_segment_robustness_descriptive']['segments'][seg_name]['raw_detector_baseline']['auroc'])} for seg_name in TARGET_SEGMENTS},
        'frame_scope_caveat': 'New raw 05 metrics are [501,837] with 05 calib included in threshold selection; quoted old raw 05 metrics are [1,837] with 05 completely held out and old threshold 0.62; not directly comparable.',
    }
    budget = {
        'note': 'Descriptive comparison of adapt150 vs adapt350 on identical common 05 holdout [501,837], identical seen splits and common seen/05 calib; only 05 train budget differs (150 vs 350 frames). Single fixed split, 2 seeds; not a statistical test.',
        'target_05_head_seed_mean': {v: {'f1': target[v]['head_seed_mean']['f1'], 'auroc': target[v]['head_seed_mean']['auroc'], 'threshold_mean': target[v]['head_seed_mean']['threshold_mean'], 'threshold_range': target[v]['head_seed_mean']['threshold_range'], 'temperature_mean': target[v]['head_seed_mean']['temperature_mean'], 'temperature_range': target[v]['head_seed_mean']['temperature_range']} for v in VARIANTS},
        'target_05_head_per_seed': {v: {str(s): {'f1': target[v]['head_per_seed'][str(s)]['f1'], 'auroc': target[v]['head_per_seed'][str(s)]['auroc'], 'threshold': target[v]['head_per_seed'][str(s)]['threshold'], 'temperature': target[v]['head_per_seed'][str(s)]['temperature']} for s in NEW_SEEDS} for v in VARIANTS},
        'target_05_delta_adapt350_minus_adapt150': {'head_f1_seed_mean': float(target['adapt350']['head_seed_mean']['f1'] - target['adapt150']['head_seed_mean']['f1']), 'head_auroc_seed_mean': float(target['adapt350']['head_seed_mean']['auroc'] - target['adapt150']['head_seed_mean']['auroc']), 'head_threshold_mean': float(target['adapt350']['head_seed_mean']['threshold_mean'] - target['adapt150']['head_seed_mean']['threshold_mean']), 'temperature_mean': float(target['adapt350']['head_seed_mean']['temperature_mean'] - target['adapt150']['head_seed_mean']['temperature_mean']), 'per_seed_f1': {str(s): float(target['adapt350']['head_per_seed'][str(s)]['f1'] - target['adapt150']['head_per_seed'][str(s)]['f1']) for s in NEW_SEEDS}, 'per_seed_auroc': {str(s): float(target['adapt350']['head_per_seed'][str(s)]['auroc'] - target['adapt150']['head_per_seed'][str(s)]['auroc']) for s in NEW_SEEDS}},
        'seen_holdout_head_seed_mean_by_variant': {v: {seq: {'f1': float(seed_mean[v]['per_sequence'][seq]['head']['f1']), 'auroc': float(seed_mean[v]['per_sequence'][seq]['head']['auroc'])} for seq in SEEN_SEQUENCES} for v in VARIANTS},
        'seen_holdout_delta_adapt350_minus_adapt150_seed_mean': {seq: {'f1': float(seed_mean['adapt350']['per_sequence'][seq]['head']['f1'] - seed_mean['adapt150']['per_sequence'][seq]['head']['f1']), 'auroc': float(seed_mean['adapt350']['per_sequence'][seq]['head']['auroc'] - seed_mean['adapt150']['per_sequence'][seq]['head']['auroc'])} for seq in SEEN_SEQUENCES},
        'raw_detector_baseline_identical_across_budgets': True,
    }
    seen_changes = {}
    for seq in SEEN_SEQUENCES:
        seen_changes[seq] = {}
        old_seq = old_info.get('seen_seed_mean', {}).get(seq, {})
        old_head = old_seq.get('head') or {}
        old_raw = old_seq.get('raw_detector_baseline') or {}
        for v in VARIANTS:
            heads = {str(s): by_seed[s]['per_sequence_metrics'][v][seq]['head'] for s in NEW_SEEDS}
            raws = {str(s): by_seed[s]['per_sequence_metrics'][v][seq]['raw_detector_baseline'] for s in NEW_SEEDS}
            sm_head = seed_mean[v]['per_sequence'][seq]['head']
            sm_raw = seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']
            seen_changes[seq][v] = {
                'holdout_frames': SEEN_SPLITS[seq]['holdout'],
                'head_per_seed': {k: {'f1': float(x['f1']), 'auroc': float(x['auroc']), 'precision': float(x['precision']), 'recall': float(x['recall'])} for k, x in heads.items()},
                'head_seed_mean': {'f1': float(sm_head['f1']), 'auroc': float(sm_head['auroc']), 'precision': float(sm_head['precision']), 'recall': float(sm_head['recall'])},
                'raw_detector_baseline': {'f1': float(sm_raw['f1']), 'auroc': float(sm_raw['auroc']), 'precision': float(sm_raw['precision']), 'recall': float(sm_raw['recall']), 'threshold': float(sm_raw['threshold'])},
                'delta_head_seed_mean_minus_raw': {'f1': float(sm_head['f1'] - sm_raw['f1']), 'auroc': float(sm_head['auroc'] - sm_raw['auroc'])},
                'quoted_old_four_seed_head_seed_mean': {'f1': float(old_head.get('f1', 0.0)), 'auroc': float(old_head.get('auroc', 0.0))},
                'quoted_old_four_seed_raw': {'f1': float(old_raw.get('f1', 0.0)), 'auroc': float(old_raw.get('auroc', 0.0)), 'threshold': float(old_raw.get('threshold', 0.62))},
                'delta_new_head_seed_mean_minus_quoted_old_head': {'f1': float(sm_head['f1'] - old_head.get('f1', 0.0)), 'auroc': float(sm_head['auroc'] - old_head.get('auroc', 0.0))} if old_head else None,
                'delta_new_raw_minus_quoted_old_raw': {'f1': float(sm_raw['f1'] - old_raw.get('f1', 0.0)), 'auroc': float(sm_raw['auroc'] - old_raw.get('auroc', 0.0))} if old_raw else None,
            }
    old_vs_new = {
        'directly_comparable': False,
        'frame_scope_caveat': 'Old four-seed completely held-out MOT17-05 metrics cover all frames [1,837] with 05 completely unseen and 4-sequence macro-F1 calibration without any 05 frames. New variants cover only holdout [501,837] (337 frames) with 05 calib [351,500] included in threshold/temperature selection and 05 train frames (150 or 350) used for training. Different frame scope AND protocol; old values are quoted with SHA verification and were not recomputed. No direct numeric delta/improvement claim is valid.',
        'old_quoted_four_seed_completely_heldout_05_all837': {
            'seeds': OLD_SEEDS, 'threshold_rule': 'macro_f1_calib_4seq',
            'head_seed_mean_f1': EXPECTED_OLD_05['head_f1_mean'], 'head_seed_mean_auroc': EXPECTED_OLD_05['head_auroc_mean'],
            'head_f1_range': EXPECTED_OLD_05['head_f1_range'], 'head_auroc_range': EXPECTED_OLD_05['head_auroc_range'],
            'head_threshold_mean': EXPECTED_OLD_05['head_threshold_mean'], 'head_threshold_range': EXPECTED_OLD_05['head_threshold_range'],
            'raw_f1': EXPECTED_OLD_05['raw_f1'], 'raw_auroc': EXPECTED_OLD_05['raw_auroc'], 'raw_threshold': EXPECTED_OLD_05['raw_threshold'],
            'old_gate_status_four_seed': EXPECTED_OLD_05['old_gate_status'],
        },
        'new_adapt150_holdout_501_837': {'head_seed_mean_f1': target['adapt150']['head_seed_mean']['f1'], 'head_seed_mean_auroc': target['adapt150']['head_seed_mean']['auroc'], 'threshold_mean': target['adapt150']['head_seed_mean']['threshold_mean'], 'temperature_mean': target['adapt150']['head_seed_mean']['temperature_mean']},
        'new_adapt350_holdout_501_837': {'head_seed_mean_f1': target['adapt350']['head_seed_mean']['f1'], 'head_seed_mean_auroc': target['adapt350']['head_seed_mean']['auroc'], 'threshold_mean': target['adapt350']['head_seed_mean']['threshold_mean'], 'temperature_mean': target['adapt350']['head_seed_mean']['temperature_mean']},
        'new_raw_holdout_501_837': {'raw_threshold': raw_new['raw_threshold'], 'f1': raw_new['per_sequence'][TARGET_SEQUENCE]['f1'], 'auroc': raw_new['per_sequence'][TARGET_SEQUENCE]['auroc'], 'precision': raw_new['per_sequence'][TARGET_SEQUENCE]['precision'], 'recall': raw_new['per_sequence'][TARGET_SEQUENCE]['recall']},
        'new_raw_all837': None,
        'new_head_all837': None,
        'why_numbers_differ': [
            'Frame scope: old 05 used all 837 frames [1,837]; new 05 uses only [501,837] (337 frames), so frame mix and numbers differ even for identical scores/thresholds.',
            'Target adaptation: old 05 was completely held out (no 05 train/calib); new variants train on 05 [1,150] or [1,350] and calibrate on 05 [351,500], so model and selection protocol differ.',
            'Threshold/temperature selection: old used 4 seen calib sequences (macro-F1 range .07, temperatures 1.95/1.95/2.425/2.20, head thresholds .20/.22/.18/.25); new uses 5-sequence merged calib including 05 [351,500].',
            'Raw baseline: old raw threshold 0.62 was selected on 4 seen calib and evaluated all-837; new raw threshold was selected on 5-sequence calib and evaluated on [501,837]; new raw baseline is separately listed.',
        ],
        'reading_rule': 'Compare budgets adapt150 vs adapt350 on new common [501,837] holdout; compare new raw baseline on [501,837]; treat quoted old all-837 numbers as historical context only.',
    }
    return {
        'target_05_analysis': target,
        'budget_comparison': budget,
        'seen_holdout_changes': seen_changes,
        'raw_new_baseline': raw_new,
        'quoted_old_vs_new_05': old_vs_new,
    }


def remote_final_tmp_check(resource):
    client = None
    try:
        client = connect(resource)
        client.get_transport().set_keepalive(30)
        cmd = f'rmdir {BASE} 2>/dev/null || true; if [ ! -e {BASE} ]; then echo BASE_ABSENT; else echo BASE_REMAINS; fi'
        out = client.exec_command(cmd)[1].read().decode('utf-8', 'replace').strip()
        return {
            'resource': resource, 'base_remote': BASE,
            'output': sanitize_text(out), 'base_absent': 'BASE_ABSENT' in out,
        }
    except Exception as exc:
        return {'resource': resource, 'base_remote': BASE, 'base_absent': False, 'error': sanitize_text(repr(exc))}
    finally:
        if client is not None:
            try:
                client.close()
            except Exception:
                pass


def validate_preconditions(include_private=True):
    checks = {}
    detail = {}
    try:
        ast.parse(SCRIPT.read_text(encoding='utf-8'), filename=SCRIPT.name)
        checks['training_script_syntax_ok'] = True
    except Exception as exc:
        checks['training_script_syntax_ok'] = False
        detail['training_script_syntax_error'] = sanitize_text(repr(exc))
    if not PREV_MULTISEQ3_AGG.exists():
        checks['reference_aggregate_exists'] = False
        detail['reference_aggregate_exists'] = False
        old_info = {'ok': False, 'errors': ['previous aggregate missing'], 'info': None}
    else:
        prev_sha = sha256_file(PREV_MULTISEQ3_AGG)
        checks['reference_aggregate_exists'] = True
        checks['reference_aggregate_sha_matches_expected'] = prev_sha == PREV_MULTISEQ3_SHA
        detail['reference_aggregate_sha256'] = prev_sha
        detail['reference_aggregate_expected_sha256'] = PREV_MULTISEQ3_SHA
        try:
            prev_agg = json.loads(PREV_MULTISEQ3_AGG.read_text(encoding='utf-8'))
            old_info = extract_previous_aggregate(prev_agg, prev_sha)
            checks['reference_old_four_seed_05_quote_valid'] = bool(old_info.get('ok'))
            checks['reference_old_four_seed_05_quote_matches_expected'] = bool(old_info.get('ok'))
            if not old_info.get('ok'):
                detail['reference_errors'] = old_info.get('errors', [])
        except Exception as exc:
            old_info = {'ok': False, 'errors': [sanitize_text(repr(exc))], 'info': None}
            checks['reference_old_four_seed_05_quote_valid'] = False
            checks['reference_old_four_seed_05_quote_matches_expected'] = False
            detail['reference_parse_error'] = sanitize_text(repr(exc))
    if include_private:
        private_files = {}
        for seq in SEQUENCES:
            for name in ('gt.txt', 'det.txt', 'seqinfo.ini'):
                p = SOURCE_FILES[seq][name]
                exists = p.exists() and p.stat().st_size > 0
                private_files[f'{seq}/{name}'] = {'exists': bool(exists), 'bytes': int(p.stat().st_size) if p.exists() else None, 'sha256': sha256_file(p) if p.exists() else None}
        checks['private_data_files_present'] = all(x['exists'] for x in private_files.values())
        detail['private_inputs'] = private_files
    for r in ('gpuhub-a', 'gpuhub-b'):
        cfg = CFG.get(r, {})
        checks['provider_config_' + r + '_present'] = bool(cfg.get('host') and cfg.get('port') and cfg.get('user') and cfg.get('identity_file'))
    qst = QueueStore(QUEUE).status()
    checks['queue_leases_empty_before'] = len(qst['leases']) == 0
    resources = {r['id']: {'state': r.get('state'), 'capacity': r.get('capacity')} for r in qst['plan']['resources'] if r['id'] in ('gpuhub-a', 'gpuhub-b')}
    checks['queue_gpuhub_a_ready'] = resources.get('gpuhub-a', {}).get('state') == 'ready'
    checks['queue_gpuhub_b_ready'] = resources.get('gpuhub-b', {}).get('state') == 'ready'
    tasks_now = {t['id']: t for t in qst['plan']['tasks']}
    task_states = {tid: (tasks_now[tid]['state'] if tid in tasks_now else 'absent') for tid in TASKS}
    checks['task_ids_available'] = all(st in TERMINAL_STATES or st == 'absent' for st in task_states.values())
    queue_state = {
        'digest': qst.get('digest'), 'revision': qst['plan'].get('revision'), 'leases': qst.get('leases'),
        'lease_count': len(qst.get('leases', [])), 'resources': resources, 'task_states': task_states,
        'audit': qst.get('audit'),
    }
    return checks, detail, old_info, queue_state


def dry_run():
    log(f'dry-run start wave={WAVE} owner={OWNER} tasks={list(TASKS)}')
    checks, detail, old_info, queue_state = validate_preconditions(include_private=True)
    dry = {'mode': 'dry_run', 'wave': WAVE, 'owner': OWNER, 'group': GROUP, 'tasks': TASKS, 'artifact_root': ARTIFACT_REL, 'checks': checks, 'detail': detail, 'reference_check': old_info, 'queue': queue_state, 'dry_run_ok': bool(checks and all(checks.values()))}
    print(json.dumps(sanitize_obj(dry), ensure_ascii=False, indent=2), flush=True)
    if not dry['dry_run_ok']:
        raise SystemExit('dry-run validation failed: ' + ','.join(k for k, v in checks.items() if not v))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--dry-run', action='store_true')
    args = ap.parse_args()
    if args.dry_run:
        dry_run()
        return
    started = time.perf_counter()
    started_unix = time.time()
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    log(f'starting wave owner={OWNER} tasks={list(TASKS)} seeds={ {tid: m["seed"] for tid, m in TASKS.items()} } base={BASE} artifact_root={ARTIFACT_REL}')
    checks_pre, detail_pre, old_info, initial_queue = validate_preconditions(include_private=True)
    if not checks_pre or not all(checks_pre.values()) or not old_info.get('ok'):
        log('precondition failure: ' + json.dumps({'checks': checks_pre, 'reference_errors': old_info.get('errors')}, ensure_ascii=False))
        raise SystemExit('preconditions failed; refusing to claim queue tasks')
    if not checks_pre.get('queue_leases_empty_before', False):
        raise SystemExit('queue leases are not empty before start; refusing to claim')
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
                    fp = local / ('result_' + v + '.pt')
                    local_sha = sha256_file(fp) if fp.exists() else None
                    json_sha = payload.get('checkpoint_sha256', {}).get(v)
                    det_sha = payload.get('variants_detail', {}).get(v, {}).get('checkpoint', {}).get('sha256')
                    remote_sha = (x.get('remote_artifact_sha256') or {}).get('result_' + v + '.pt')
                    ckpts[v] = {
                        'relative_path': f'{ARTIFACT_REL}/{tid}/result_{v}.pt',
                        'file': 'result_' + v + '.pt', 'exists': fp.exists(),
                        'bytes': int(fp.stat().st_size) if fp.exists() else None,
                        'sha256': local_sha, 'json_sha256': json_sha, 'detail_sha256': det_sha, 'remote_sha256': remote_sha,
                        'match': bool(local_sha) and local_sha == json_sha == det_sha == remote_sha,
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
                    'target_05_segment_robustness': payload.get('target_05_segment_robustness'),
                    'gate_seed': payload.get('gate'),
                    'determinism': payload.get('determinism'),
                    'timing': payload.get('timing'),
                    'device': payload.get('device'),
                    'device_info': payload.get('device_info'),
                    'result_relative_path': f'{ARTIFACT_REL}/{tid}/result.json',
                    'result': payload,
                })
            except Exception as exc:
                entry['error'] = sanitize_text(repr(exc))
        else:
            entry['error'] = 'result.json missing'
        runs.append(entry)
    evidence = build_evidence_verification(payloads, runs)
    run_evidence_ok = {x['task_id']: x['verification_ok'] and x['returncode_zero'] and x['cleanup_ok'] and x['release_ok'] for x in evidence['per_run']}
    embedded_quote = verify_embedded_quotes(payloads, old_info) if len(payloads) == 2 else {'ok': False, 'errors': ['expected 2 payloads']}
    raw_consistency = verify_raw_consistency(payloads) if len(payloads) == 2 else {'ok': False, 'errors': ['expected 2 payloads']}
    seed_mean = aggregate_two_seed(payloads)
    gate = build_gate(payloads, seed_mean, evidence)
    analysis = build_analysis(seed_mean, payloads, old_info, runs, evidence)
    remote_final = [remote_final_tmp_check(r) for r in dict.fromkeys(m['resource'] for m in TASKS.values())]
    remote_final_ok = bool(remote_final and all(x.get('base_absent') is True for x in remote_final))
    qst_final = QueueStore(QUEUE).status()
    our_tasks_now = [t for t in qst_final['plan']['tasks'] if t['id'] in TASKS]
    our_leases = [lease for lease in qst_final['leases'] if lease.get('owner') == OWNER]
    queue_info = {
        'digest': qst_final.get('digest'),
        'revision': qst_final['plan'].get('revision'),
        'leases': qst_final.get('leases'),
        'lease_count': len(qst_final.get('leases', [])),
        'leases_empty': len(qst_final.get('leases', [])) == 0,
        'our_leases': our_leases,
        'leases_clear_of_owner': len(our_leases) == 0,
        'our_tasks': [{'id': t['id'], 'state': t.get('state'), 'owner': t.get('owner'), 'assignee': t.get('assignee')} for t in our_tasks_now],
        'our_tasks_all_terminal': all(t.get('state') in TERMINAL_STATES for t in our_tasks_now) and len(our_tasks_now) == len(TASKS),
        'owner': OWNER,
        'initial': initial_queue,
        'audit': qst_final.get('audit'),
    }
    wave_run_ok = bool(
        len(payloads) == len(TASKS) and len(seed_mean) == len(VARIANTS) and analysis is not None
        and all(entry.get('returncode') == 0 and len(entry.get('checkpoints', {})) == len(VARIANTS) and all(c.get('exists') and c.get('match') for c in entry.get('checkpoints', {}).values()) for entry in runs)
        and evidence.get('all_ok') is True
        and old_info.get('ok') is True and embedded_quote.get('ok') is True and raw_consistency.get('ok') is True
        and remote_final_ok and queue_info['leases_empty'] and queue_info['leases_clear_of_owner'] and queue_info['our_tasks_all_terminal']
    )
    checklist = [
        {'item': 'previous_multiseq3_aggregate_sha256_verified', 'ok': bool(old_info.get('ok') and old_info.get('info', {}).get('source_artifact', {}).get('match')), 'detail': old_info.get('info', {}).get('source_artifact', {}) if old_info.get('info') else None},
        {'item': 'training_script_syntax_ok_and_uploaded_sha_match', 'ok': bool(checks_pre.get('training_script_syntax_ok') and all(x['upload_plan']['sha_match'] for x in evidence['per_run'])), 'detail': 'upload_plan sha_match per run' if evidence['per_run'] else None},
        {'item': 'both_runs_returncode_zero', 'ok': bool(evidence.get('all_runs_returncode_zero')), 'detail': {x['task_id']: x['returncode'] for x in evidence.get('per_run', [])}},
        {'item': 'both_seeds_x_both_variants_artifacts_remote_local_sha_match', 'ok': bool(evidence.get('all_remote_local_sha_match')), 'detail': 'result.json and both checkpoints per run'},
        {'item': 'both_seeds_x_both_variants_checkpoint_local_json_detail_bytes_match', 'ok': bool(evidence.get('all_checkpoint_bytes_local_json_detail_match')), 'detail': 'recorded bytes and sha256 agree'},
        {'item': 'seen_splits_unchanged_and_target_common_calib_holdout_fixed', 'ok': bool(len(payloads) == 2 and all(p.get('protocol', {}).get('seen_splits_unchanged') == {seq: {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')} for seq in SEEN_SEQUENCES} and p.get('protocol', {}).get('target_common_calib') == TARGET_CALIB and p.get('protocol', {}).get('target_common_holdout') == TARGET_HOLDOUT for p in payloads)), 'detail': '02/04/09/10 fixed; 05 calib [351,500], holdout [501,837] shared'},
        {'item': 'target_train_budget_only_difference_adapt150_1_150_adapt350_1_350', 'ok': bool(len(payloads) == 2 and all(p.get('splits', {}).get('per_variant', {}).get('adapt150', {}).get('train', {}).get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get('frames') == [1, 150] and p.get('splits', {}).get('per_variant', {}).get('adapt350', {}).get('train', {}).get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get('frames') == [1, 350] for p in payloads)), 'detail': 'adapt150 unused 05 frames [151,350]; adapt350 uses [1,350]'},
        {'item': 'holdout_never_used_for_temperature_threshold_or_model_selection', 'ok': bool(len(payloads) == 2 and all(p.get('protocol', {}).get('holdout_used_for_temperature_threshold_model_selection') is False and all(p.get('calibration_selection', {}).get(v, {}).get('holdout_used_for_selection') is False for v in VARIANTS) for p in payloads)), 'detail': 'flags false in all payloads'},
        {'item': 'five_sequence_macro_f1_head_and_raw_thresholds_and_nll_temperature', 'ok': bool(len(payloads) == 2 and all(p.get('threshold_rule', {}).get('name') == THRESHOLD_RULE and all(p.get('calibration_selection', {}).get(v, {}).get('calib_sequences') == CALIB_SEQUENCES for v in VARIANTS) and all(set(p.get('calibration_selection', {}).get(v, {}).get('head_threshold', {}).get('macro_calib', {}).get('per_sequence', {}).keys()) == set(CALIB_SEQUENCES) for v in VARIANTS) for p in payloads)), 'detail': 'merged calib includes 4 seen + 05 [351,500]'},
        {'item': 'new_raw_baseline_five_sequence_threshold_identical_across_variants_seeds', 'ok': bool(raw_consistency.get('ok') is True), 'detail': raw_consistency},
        {'item': 'gate_checks_a_to_e_evaluated_for_both_variants_and_both_seeds', 'ok': bool(len(gate.get('per_variant', {})) == len(VARIANTS) and all(len(gate['per_variant'][v]['checks']) == 5 and len(gate['per_variant'][v]['per_seed_checks']) == 2 for v in VARIANTS)), 'detail': {'adapt150': gate['summary'].get('adapt150'), 'adapt350': gate['summary'].get('adapt350')}},
        {'item': 'quoted_old_four_seed_05_all837_present_with_frame_scope_caveat_and_sha', 'ok': bool(embedded_quote.get('ok') is True), 'detail': 'sha256 ' + PREV_MULTISEQ3_SHA},
        {'item': 'quoted_old_baseline_values_match_sha_verified_previous_aggregate', 'ok': bool(old_info.get('ok') is True), 'detail': 'old four-seed mean F1/AUROC/raw/thresholds checked'},
        {'item': 'target_05_front_back_half_robustness_descriptive_present_not_used_in_gate', 'ok': bool(len(payloads) == 2 and all(all(p.get('per_sequence_metrics', {}).get(v, {}).get(TARGET_SEQUENCE, {}).get('holdout_segment_robustness_descriptive', {}).get('segments', {}).get(seg, {}).get('frames') == TARGET_SEGMENTS[seg] for v in VARIANTS for seg in TARGET_SEGMENTS) for p in payloads)), 'detail': 'front [501,669], back [670,837]; thresholds reused; not gate'},
        {'item': 'queue_leases_empty_and_owner_tasks_terminal_after_run', 'ok': bool(queue_info['leases_empty'] and queue_info['leases_clear_of_owner'] and queue_info['our_tasks_all_terminal']), 'detail': {'lease_count': queue_info['lease_count'], 'our_tasks': queue_info['our_tasks']}},
        {'item': 'remote_tmp_uploaded_files_and_base_cleaned', 'ok': bool(evidence.get('all_remote_tmp_task_cleanup_verified') and remote_final_ok), 'detail': {'per_task_cleanup_ok': evidence.get('all_remote_tmp_task_cleanup_verified'), 'final_base_check': remote_final}},
        {'item': 'private_raw_data_not_copied_into_repo_only_hashes_counts_relative_paths', 'ok': bool(all(p.get('provenance', {}).get('raw_files_published') is False for p in payloads) and len(payloads) == 2), 'detail': 'only hashes/counts/metrics and relative paths in artifacts'},
        {'item': 'no_local_absolute_paths_in_results_or_runner_results', 'ok': bool(len(payloads) == 2 and all(not find_local_abs_paths(p) for p in payloads) and all(not find_local_abs_paths(e.get('runner_result', {})) for e in runs)), 'detail': 'scan of payloads and runner results'},
        {'item': 'advisory_only_effect_free_contract_and_no_github_publishing', 'ok': bool(all(p.get('contract', {}).get('advisory_only') is True and p.get('contract', {}).get('effect_free') is True and p.get('contract', {}).get('execution_authorized') is False for p in payloads) and len(payloads) == 2), 'detail': 'runner only writes local artifacts; no GitHub action'},
    ]
    wave_ok = bool(wave_run_ok and all(x['ok'] for x in checklist))
    new_checkpoints = []
    for e in runs:
        for v in VARIANTS:
            c = (e.get('checkpoints') or {}).get(v) or {}
            new_checkpoints.append({
                'seed': e.get('seed'), 'task_id': e.get('task_id'), 'resource': e.get('resource'), 'variant': v,
                'relative_path': c.get('relative_path'), 'file': c.get('file'), 'bytes': c.get('bytes'),
                'sha256': c.get('sha256'), 'json_sha256': c.get('json_sha256'), 'detail_sha256': c.get('detail_sha256'), 'remote_sha256': c.get('remote_sha256'), 'match': c.get('match'),
            })
    agg = {
        'schema': AGG_SCHEMA,
        'wave': WAVE,
        'owner': OWNER,
        'group': GROUP,
        'status': 'done' if wave_ok else 'failed',
        'wave_ok': wave_ok,
        'artifact_root': ARTIFACT_REL,
        'config': {
            'task_ids': list(TASKS.keys()),
            'resources': {tid: m['resource'] for tid, m in TASKS.items()},
            'seeds': {tid: m['seed'] for tid, m in TASKS.items()},
            'base_remote': BASE,
            'sequences_uploaded': list(SEQUENCES),
            'splits': {'per_variant': {v: expected_variant_splits(v) for v in VARIANTS}, 'seen_splits_unchanged': {seq: SEEN_SPLITS[seq] for seq in SEEN_SEQUENCES}, 'target_common_calib': TARGET_CALIB, 'target_common_holdout': TARGET_HOLDOUT, 'target_holdout_frame_count': 337, 'note': 'Only 05 train budget differs: adapt150 [1,150] (leaves 151-350 unused), adapt350 [1,350]; seen splits and 05 calib/holdout shared.'},
            'normalization': {'variant': 'fixed1920', 'policy': 'fixed 1920x1080 constants for every sequence; area=(w*h)/(1920*1080); aspect=w/h'},
            'variants': {v: {'architecture': expected_arch(v), 'threshold_rule': THRESHOLD_RULE, 'target_train': [1, 150] if v == 'adapt150' else [1, 350]} for v in VARIANTS},
            'training': {'loss': 'weighted_bce pos_weight=train_neg/train_pos computed per variant from variant training labels only', 'optimizer': 'AdamW(lr=0.01, weight_decay=1e-4)', 'epochs': 80, 'batch_size': 512, 'new_seeds': NEW_SEEDS, 'large': 'MLP 7->64->32->1 (GELU), 2625 params', 'variants_identical_except': ['target_05_train_frame_budget'], 'per_variant_seed_reset': True},
            'calibration_protocol': {'temperature': 'NLL grid [0.5,3.0] on merged 5-sequence calib (4 seen + 05 [351,500]); ties -> closer to 1.0', 'head_threshold': 'macro F1 = unweighted mean of 5 per-sequence calib F1 values; grid [0.05,1.0,0.01]; ties -> higher macro precision, then higher macro recall, then lower threshold', 'raw_threshold': 'same 5-sequence macro-F1 rule on raw detector confidence', 'pooled_f1_control': 'recorded and evaluated as secondary control only', 'holdout_used_for_selection': False},
            'precondition_checks': checks_pre,
            'reference_check': old_info,
        },
        'initial_queue': initial_queue,
        'runs': runs,
        'seed_mean': seed_mean,
        'quoted_old_baseline': {'info': old_info.get('info'), 'ok': old_info.get('ok'), 'errors': old_info.get('errors', []), 'sha_verification': {'path': PREV_MULTISEQ3_REL, 'sha256': sha256_file(PREV_MULTISEQ3_AGG) if PREV_MULTISEQ3_AGG.exists() else None, 'expected_sha256': PREV_MULTISEQ3_SHA, 'match': bool(PREV_MULTISEQ3_AGG.exists() and sha256_file(PREV_MULTISEQ3_AGG) == PREV_MULTISEQ3_SHA)}, 'frame_scope_caveat': 'Old four-seed completely held-out 05 values are all-837 [1,837]; new values are [501,837] with 05 train/calib included. Not directly comparable; old quoted, not recomputed.'},
        'embedded_quote_consistency': embedded_quote,
        'raw_baseline_consistency': raw_consistency,
        'target_05_analysis': analysis.get('target_05_analysis') if analysis else None,
        'budget_comparison': analysis.get('budget_comparison') if analysis else None,
        'seen_holdout_changes': analysis.get('seen_holdout_changes') if analysis else None,
        'raw_new_baseline': analysis.get('raw_new_baseline') if analysis else None,
        'quoted_old_vs_new_05': analysis.get('quoted_old_vs_new_05') if analysis else None,
        'gate': gate,
        'evidence_verification': evidence,
        'remote_tmp_final_cleanup': remote_final,
        'checkpoints': new_checkpoints,
        'queue': queue_info,
        'checklist': checklist,
        'contract': {
            'execution_authorized': False,
            'effect_invoked': False,
            'effect_free': True,
            'receipt_order_strict': bool(all(p.get('contract', {}).get('receipt_order_strict') is True for p in payloads) and len(payloads) == len(TASKS)),
            'advisory_only': True,
            'statuses': ['suggestion', 'defer', 'abstain'],
        },
        'limitations': [
            'Target-domain adaptation wave: 05 train budget and 05 calib [351,500] are used; only 05 holdout [501,837] is untouched by training/selection. 05 is no longer completely unseen.',
            'Old four-seed completely held-out 05 values are quoted from artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-WAVE-20270102/aggregate.json (SHA-256 e1bd9cd0b2aabdf94ec3ac1ebd3cad5fb9a290d7a18c3c73a48e3173a7e77279, verified) and were not recomputed. Old 05 scope is all-837 [1,837]; new 05 scope is [501,837] only, with different training/calibration protocol; values are not directly comparable.',
            'New raw detector baseline uses the new 5-sequence macro-F1 threshold selected on merged calib including 05 calib [351,500]; it is separately listed and evaluated on [501,837] for 05; it is a per-proposal confidence baseline, not a tracking baseline; must not be confused with old all-837 raw numbers.',
            'Single fixed temporal split, two seeds (437/438), one run per variant/seed; seed mean/range is descriptive only; no bootstrap, repeated-split uncertainty, or statistical significance test; single-run timing/latency is not a benchmark.',
            'Proposal matching is single-frame IoU>=0.5 confidence-greedy one-to-one GT assignment (class==1 and mark==1); duplicate/unmatched detections are FP; no tracking, association, temporal smoothing, or identity metrics; MOT17-09 has very few negative proposals so AUROC is high variance.',
            '05 resolution 640x480 under fixed1920 constants shifts geometry features; no native-resolution branch is trained; results apply only to MOT17 FRCNN proposal classification in this protocol.',
            'Front/back half robustness for 05 holdout is descriptive only (front [501,669], back [670,837], same thresholds/temperature reused, no reselection); halves are not independent test sets and do not enter the gate.',
            'Threshold/temperature grids are discrete and macro-F1 weights the 5 calib sequences equally; tie-breaks follow original rule. The gate is post-hoc descriptive; even advisory-candidate is advisory-only/effect-free and not a release, deployment, or execution authorization.',
            'Raw frames, GT annotations, and det.txt were uploaded only to remote GPUHub /tmp directories for this wave and deleted afterward; only hashes, counts, metrics, and relative artifact paths are recorded; no GitHub publishing is performed.',
            'Checkpoint sizes are reported actual (bytes) for each variant/seed; expected near prior 14,873B but actual may differ slightly because variant/schema/threshold-rule strings differ; no checkpoint format change beyond metadata strings.',
        ],
        'timing': {'wall_seconds_total': float(time.perf_counter() - started), 'started_unix': float(started_unix), 'finished_unix': float(time.time())},
    }
    hits = find_local_abs_paths(agg)
    agg['local_absolute_path_scan'] = {'ok': not hits, 'hit_count': len(hits), 'hits': hits[:20]}
    if hits:
        agg['wave_ok'] = False
        agg['status'] = 'failed'
    agg_path = ARTIFACT_ROOT / 'aggregate.json'
    agg_path.write_text(json.dumps(sanitize_obj(agg), ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')
    summary = {
        'mode': 'run',
        'wave': WAVE,
        'status': agg['status'],
        'wave_ok': agg['wave_ok'],
        'aggregate_relative_path': f'{ARTIFACT_REL}/aggregate.json',
        'runs': [{'task_id': e['task_id'], 'seed': e.get('run_seed', e['seed']), 'resource': e['resource'], 'returncode': e.get('returncode'), 'checkpoints': e.get('checkpoints'), 'temperature': e.get('temperature'), 'threshold': e.get('threshold'), 'raw_threshold': e.get('raw_threshold')} for e in runs],
        'gate': gate.get('summary'),
        'checkpoints': new_checkpoints,
        'evidence_verification': {k: v for k, v in evidence.items() if k != 'per_run'},
        'queue': {'digest': queue_info['digest'], 'revision': queue_info['revision'], 'lease_count': queue_info['lease_count'], 'leases_empty': queue_info['leases_empty'], 'our_leases': len(our_leases), 'leases_clear_of_owner': queue_info['leases_clear_of_owner'], 'our_tasks': queue_info['our_tasks']},
        'remote_tmp_final_cleanup': remote_final,
        'reference_check': {'ok': old_info.get('ok'), 'errors': old_info.get('errors', []), 'sha256': old_info.get('info', {}).get('source_artifact', {}).get('sha256') if old_info.get('info') else None},
        'checklist': checklist,
        'target_05_summary': analysis.get('target_05_analysis') if analysis else None,
        'budget_comparison': analysis.get('budget_comparison') if analysis else None,
        'raw_new_baseline': analysis.get('raw_new_baseline') if analysis else None,
        'quoted_old_vs_new_05': analysis.get('quoted_old_vs_new_05') if analysis else None,
        'local_absolute_path_scan': agg['local_absolute_path_scan'],
        'timing': agg['timing'],
    }
    print(json.dumps(sanitize_obj(summary), ensure_ascii=False, indent=2), flush=True)


if __name__ == '__main__':
    main()
