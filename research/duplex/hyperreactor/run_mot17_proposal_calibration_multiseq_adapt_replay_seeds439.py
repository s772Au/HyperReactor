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
VARIANTS = ['replay2', 'replay4']
NEW_SEEDS = [439, 440]
ADAPT_SEEDS = [437, 438]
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
TARGET_TRAIN = [1, 350]
TARGET_CALIB = [351, 500]
TARGET_HOLDOUT = [501, 837]
TARGET_SEGMENTS = {
    'front_half': [501, 669],
    'back_half': [670, 837],
}
OWNER = 'codex-mot17-adapt-replay-20270102'
GROUP = 'model-training'
SCRIPT = ROOT / 'mot17_proposal_calibration_multiseq_adapt_replay.py'
BASE = '/tmp/hr-mot17-adapt-replay-20270102'
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'seed': 439},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'seed': 440},
}
ARTIFACT_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-REPLAY-WAVE-20270102'
ARTIFACT_ROOT = ROOT / ARTIFACT_REL
WAVE = 'MOT17-PROPOSAL-CALIBRATION-ADAPT-REPLAY-WAVE-20270102'
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-adapt-replay/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-adapt-replay.aggregate/1'
THRESHOLD_RULE = 'macro_f1_calib_5seq'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
REQUIRED_METRICS = ['precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall']
REQUIRED_GROUPS = ['seen_seq_holdouts', 'target_05_holdout', 'all']
ALL_GROUPS = list(REQUIRED_GROUPS)
LOSS_NAME = 'weighted_bce_sample_weighted'
WEIGHTED_BCE_FORMULA = 'per_example_i = BCEWithLogits(logits_i, labels_i, pos_weight=pos_weight, reduction="none"); loss_batch = sum_{i in batch}(w_i * per_example_i) / sum_{i in batch}(w_i)'
POS_WEIGHT_DEFINITION = 'pos_weight = train_neg / train_pos computed globally from the merged unweighted training labels of all 5 sequences (4 seen train + 05 train [1,350]); same definition as adapt350; it enters only per-example BCEWithLogits'
SAMPLE_WEIGHT_ASSIGNMENT = 'w_i = seen_sequence_weight for every training proposal of MOT17-02/04/09/10; w_i = target_05_weight (=1.0) for every training proposal of MOT17-05 [1,350]'
SAMPLE_WEIGHT_NORMALIZATION = 'per-minibatch normalization by sum of sample weights (not by batch size); if all weights are scaled by the same constant the loss is unchanged; no other optimizer or regularization change'
SEEN_WEIGHTS = {'replay2': 2.0, 'replay4': 4.0}
TARGET_WEIGHT = 1.0
PREV_ADAPT_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/aggregate.json'
PREV_ADAPT_AGG = ROOT / PREV_ADAPT_REL
PREV_ADAPT_SHA = 'ce3aa64a3f985baa774cc4370b0025a1b997aec7167e5a90196cb815e21976b5'
QUOTED_ADAPT_BASELINE = {'quoted': True,
 'source_artifact': {'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/aggregate.json',
                     'sha256': 'ce3aa64a3f985baa774cc4370b0025a1b997aec7167e5a90196cb815e21976b5',
                     'schema': 'hyperreactor.mot17.proposal-calibration-multiseq-adapt.aggregate/1',
                     'wave': 'MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102'},
 'threshold_rule': 'macro_f1_calib_5seq',
 'scope': 'quoted from the SHA-verified adapt-wave aggregate; adapt350 and adapt150; MOT17-05 holdout [501,837] (337 frames); not '
          'recomputed in this wave',
 'seeds': [437, 438],
 'variants': {'adapt350': {'target_train': [1, 350],
                           'target_05_head_seed_mean': {'f1': 0.9770672496640933,
                                                        'auroc': 0.8918087121212122,
                                                        'precision': 0.9720150935620548,
                                                        'recall': 0.9823232323232323},
                           'target_05_head_per_seed': {'437': {'f1': 0.9785247432306257,
                                                               'auroc': 0.8946834415584416,
                                                               'precision': 0.9650092081031307,
                                                               'recall': 0.9924242424242424,
                                                               'threshold': 0.18,
                                                               'temperature': 1.9},
                                                       '438': {'f1': 0.975609756097561,
                                                               'auroc': 0.8889339826839827,
                                                               'precision': 0.9790209790209791,
                                                               'recall': 0.9722222222222222,
                                                               'threshold': 0.26,
                                                               'temperature': 1.85}},
                           'seen_head_seed_mean': {'MOT17-02-FRCNN': {'f1': 0.973624187330315, 'auroc': 0.9788672163591947},
                                                   'MOT17-04-FRCNN': {'f1': 0.9966211500730812, 'auroc': 0.9987762566024181},
                                                   'MOT17-09-FRCNN': {'f1': 0.9946465833811724, 'auroc': 0.9973404255319149},
                                                   'MOT17-10-FRCNN': {'f1': 0.8805607096296142, 'auroc': 0.8265779738517038}},
                           'seen_head_per_seed': {'MOT17-02-FRCNN': {'437': {'f1': 0.9732573432704954, 'auroc': 0.9791799910481727},
                                                                     '438': {'f1': 0.9739910313901345, 'auroc': 0.9785544416702169}},
                                                  'MOT17-04-FRCNN': {'437': {'f1': 0.9984962406015038, 'auroc': 0.9992930208256798},
                                                                     '438': {'f1': 0.9947460595446586, 'auroc': 0.9982594923791563}},
                                                  'MOT17-09-FRCNN': {'437': {'f1': 0.9978768577494692, 'auroc': 0.9989361702127659},
                                                                     '438': {'f1': 0.9914163090128755, 'auroc': 0.9957446808510638}},
                                                  'MOT17-10-FRCNN': {'437': {'f1': 0.8783174762143215, 'auroc': 0.8093908687759932},
                                                                     '438': {'f1': 0.8828039430449068, 'auroc': 0.8437650789274144}}},
                           'thresholds': {'head_per_seed': {'437': 0.18, '438': 0.26},
                                          'head_mean': 0.22,
                                          'head_range': 0.08000000000000002,
                                          'temperature_per_seed': {'437': 1.9, '438': 1.85},
                                          'temperature_mean': 1.875,
                                          'temperature_range': 0.04999999999999982,
                                          'raw_threshold_per_seed': {'437': 0.62, '438': 0.62},
                                          'raw_threshold_mean': 0.62},
                           'gate_status': 'diagnostic_only',
                           'gate_failed_checks': ['b_target_05_holdout_auroc_ge_raw_both_seeds',
                                                  'c_seen_holdout_seed_mean_f1_ge_raw_all_seqs',
                                                  'e_head_threshold_two_seed_range_le_0_05']},
              'adapt150': {'target_train': [1, 150],
                           'target_05_head_seed_mean': {'f1': 0.977572024827905,
                                                        'auroc': 0.7893443362193362,
                                                        'precision': 0.9649572381248849,
                                                        'recall': 0.990530303030303},
                           'target_05_head_per_seed': {'437': {'f1': 0.9766863537457258,
                                                               'auroc': 0.8104181697931698,
                                                               'precision': 0.9620330679730558,
                                                               'recall': 0.9917929292929293,
                                                               'threshold': 0.21,
                                                               'temperature': 2.325},
                                                       '438': {'f1': 0.9784576959100841,
                                                               'auroc': 0.7682705026455027,
                                                               'precision': 0.967881408276714,
                                                               'recall': 0.9892676767676768,
                                                               'threshold': 0.2,
                                                               'temperature': 1.9}},
                           'seen_head_seed_mean': {'MOT17-02-FRCNN': {'f1': 0.9722756064536854, 'auroc': 0.9795040903379584},
                                                   'MOT17-04-FRCNN': {'f1': 0.9895962367242439, 'auroc': 0.9986811491268889},
                                                   'MOT17-09-FRCNN': {'f1': 0.9919854508967765, 'auroc': 0.9867021276595744},
                                                   'MOT17-10-FRCNN': {'f1': 0.893941219633261, 'auroc': 0.9088846345860202}},
                           'seen_head_per_seed': {'MOT17-02-FRCNN': {'437': {'f1': 0.9724571676425937, 'auroc': 0.983090753193807},
                                                                     '438': {'f1': 0.972094045264777, 'auroc': 0.9759174274821099}},
                                                  'MOT17-04-FRCNN': {'437': {'f1': 0.9991235758106924, 'auroc': 0.9998963206060755},
                                                                     '438': {'f1': 0.9800688976377953, 'auroc': 0.9974659776477023}},
                                                  'MOT17-09-FRCNN': {'437': {'f1': 0.9882352941176469, 'auroc': 0.9787234042553191},
                                                                     '438': {'f1': 0.9957356076759062, 'auroc': 0.9946808510638298}},
                                                  'MOT17-10-FRCNN': {'437': {'f1': 0.8892931392931391, 'auroc': 0.9151005470713198},
                                                                     '438': {'f1': 0.898589299973383, 'auroc': 0.9026687221007205}}},
                           'thresholds': {'head_per_seed': {'437': 0.21, '438': 0.2},
                                          'head_mean': 0.20500000000000002,
                                          'head_range': 0.009999999999999981,
                                          'temperature_per_seed': {'437': 2.325, '438': 1.9},
                                          'temperature_mean': 2.1125,
                                          'temperature_range': 0.42500000000000027,
                                          'raw_threshold_per_seed': {'437': 0.62, '438': 0.62},
                                          'raw_threshold_mean': 0.62},
                           'gate_status': 'diagnostic_only',
                           'gate_failed_checks': ['b_target_05_holdout_auroc_ge_raw_both_seeds']}},
 'raw_new_baseline': {'raw_threshold': 0.62,
                      'target_05': {'precision': 0.9820954907161804,
                                    'recall': 0.9349747474747475,
                                    'f1': 0.9579560155239328,
                                    'accuracy': 0.9220623501199041,
                                    'auroc': 0.9399726430976431,
                                    'threshold': 0.62},
                      'per_sequence': {'MOT17-02-FRCNN': {'precision': 0.8769676884838442,
                                                          'recall': 0.9429844097995546,
                                                          'f1': 0.9087787078772269,
                                                          'accuracy': 0.8401053423626788,
                                                          'auroc': 0.6050534682938141,
                                                          'threshold': 0.62},
                                       'MOT17-04-FRCNN': {'precision': 0.9292619665173308,
                                                          'recall': 0.987719298245614,
                                                          'f1': 0.9575993196452437,
                                                          'accuracy': 0.9187805445659762,
                                                          'auroc': 0.4763810993281249,
                                                          'threshold': 0.62},
                                       'MOT17-09-FRCNN': {'precision': 1.0,
                                                          'recall': 0.9574468085106383,
                                                          'f1': 0.9782608695652174,
                                                          'accuracy': 0.9578059071729957,
                                                          'auroc': 0.9829787234042553,
                                                          'threshold': 0.62},
                                       'MOT17-10-FRCNN': {'precision': 0.8108989287377736,
                                                          'recall': 0.9709983268265476,
                                                          'f1': 0.883756345177665,
                                                          'accuracy': 0.8031800601633003,
                                                          'auroc': 0.6504075357559882,
                                                          'threshold': 0.62},
                                       'MOT17-05-FRCNN': {'precision': 0.9820954907161804,
                                                          'recall': 0.9349747474747475,
                                                          'f1': 0.9579560155239328,
                                                          'accuracy': 0.9220623501199041,
                                                          'auroc': 0.9399726430976431,
                                                          'threshold': 0.62}}},
 'frame_scope_caveat': 'Adapt 05 values cover holdout [501,837] (337 frames) with 05 calib [351,500] included in 5-seq macro-F1/NLL '
                       'selection. adapt350 is protocol-aligned with replay2/replay4 except seen-sequence sample weighting (adapt350 '
                       'unweighted; same splits, architecture, optimizer, epochs, batch, seed-reset protocol). adapt150 used 05 train '
                       '[1,150] and is quoted as historical context only. Values quoted with SHA verification; not recomputed.'}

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
    cfg[TARGET_SEQUENCE] = {'train': list(TARGET_TRAIN), 'calib': list(TARGET_CALIB), 'holdout': list(TARGET_HOLDOUT)}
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
        'purpose': 'MOT17 multi-sequence detector-proposal calibration target-domain adaptation + seen replay weighting (seeds 439/440; replay2/replay4 MLP 7->64->32->1; seen sample weights 2.0/4.0, target 05 weight 1.0; adapt350 splits; 5-seq macro-F1 threshold; fixed1920)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration-adapt-replay/{tid}',
            'owner_label': GROUP,
            'notes': 'adapt350 protocol: 05 train [1,350], calib [351,500], holdout [501,837]; seen-sequence replay weights 2.0 vs 4.0, target 05 weight 1.0; weighted BCE per-example loss normalized by weight sum; 5-seq macro-F1; advisory-only effect-free',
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


def check_adapt_quote_object(q, where, errors):
    if not isinstance(q, dict):
        errors.append(where + ': missing quote object')
        return
    if q != QUOTED_ADAPT_BASELINE:
        errors.append(where + ': embedded adapt quote differs from SHA-verified expected constants')
        return
    src = q.get('source_artifact', {})
    if src.get('sha256') != PREV_ADAPT_SHA or src.get('path') != PREV_ADAPT_REL:
        errors.append(where + ': source artifact path/sha mismatch')
    if q.get('seeds') != ADAPT_SEEDS:
        errors.append(where + ': seeds mismatch')
    if q.get('threshold_rule') != THRESHOLD_RULE:
        errors.append(where + ': threshold_rule mismatch')
    caveat = str(q.get('frame_scope_caveat', ''))
    if 'adapt350' not in caveat or 'adapt150' not in caveat or 'SHA' not in caveat:
        errors.append(where + ': frame scope caveat missing key context')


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
    if protocol.get('name') != 'target_domain_adaptation_with_seen_sequence_replay_weighting':
        err('protocol name mismatch')
    if 'seen-sequence' not in str(protocol.get('hypothesis', '')).lower():
        err('protocol hypothesis missing seen-sequence replay statement')
    for v in VARIANTS:
        tb = protocol.get('target_budgets', {}).get(v, {})
        if tb.get('train') != TARGET_TRAIN:
            err(f'protocol target_budgets {v} train mismatch')
        if tb.get('train_frame_count') != 350:
            err(f'protocol target_budgets {v} train frame count mismatch')
        if tb.get('train_unused_frames') != []:
            err(f'protocol target_budgets {v} unused frames mismatch')
        if tb.get('calib') != TARGET_CALIB or tb.get('holdout') != TARGET_HOLDOUT:
            err(f'protocol target_budgets {v} shared ranges mismatch')
        if not _close(tb.get('seen_sequence_weight', 0), SEEN_WEIGHTS[v]) or not _close(tb.get('target_05_weight', 0), TARGET_WEIGHT):
            err(f'protocol target_budgets {v} sample weights mismatch')
    if protocol.get('weighted_bce_formula') != WEIGHTED_BCE_FORMULA:
        err('protocol weighted_bce_formula mismatch')
    if protocol.get('pos_weight_definition') != POS_WEIGHT_DEFINITION:
        err('protocol pos_weight_definition mismatch')
    if protocol.get('sample_weight_assignment') != SAMPLE_WEIGHT_ASSIGNMENT:
        err('protocol sample_weight_assignment mismatch')
    if protocol.get('sample_weight_normalization') != SAMPLE_WEIGHT_NORMALIZATION:
        err('protocol sample_weight_normalization mismatch')
    design = str(protocol.get('design_control', ''))
    if 'only seen-sequence replay weight differs' not in design or 'identical splits' not in design:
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
        if pv.get('train', {}).get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get('frames') != TARGET_TRAIN:
            err(f'splits {v} target train range mismatch')
        stb = splits.get('target_budgets', {}).get(v, {})
        if not _close(stb.get('seen_sequence_weight', 0), SEEN_WEIGHTS[v]) or not _close(stb.get('target_05_weight', 0), TARGET_WEIGHT):
            err(f'splits {v} target_budgets sample weights mismatch')
        hv = splits.get('holdout_test', {}).get('per_variant', {}).get(v, {})
        if hv.get('target_05_evaluated_frames') != TARGET_HOLDOUT:
            err(f'splits {v} holdout target frames mismatch')
        if hv.get('target_05_evaluated_frame_count') != 337:
            err(f'splits {v} holdout target frame count mismatch')
    if splits.get('per_variant', {}).get('replay2', {}).get('train', {}).get('merged', {}).get('rows') != splits.get('per_variant', {}).get('replay4', {}).get('train', {}).get('merged', {}).get('rows'):
        err('replay2 and replay4 training row counts should be identical (same adapt350 splits)')
    for v in VARIANTS:
        tm = splits.get('per_variant', {}).get(v, {}).get('train', {}).get('merged', {})
        if not _close(tm.get('seen_sequence_weight', 0), SEEN_WEIGHTS[v]) or not _close(tm.get('target_05_weight', 0), TARGET_WEIGHT):
            err(f'splits {v} merged sample weights mismatch')
        seen_rows = int(tm.get('seen_train_rows', 0)); tgt_rows = int(tm.get('target_05_train_rows', 0)); rows = int(tm.get('rows', 0))
        if seen_rows <= 0 or tgt_rows <= 0 or rows != seen_rows + tgt_rows:
            err(f'splits {v} weighted row counts inconsistent')
        if not _close(tm.get('weight_sum', 0), seen_rows * SEEN_WEIGHTS[v] + tgt_rows * TARGET_WEIGHT, 1e-6):
            err(f'splits {v} weight_sum inconsistent with seen/target row counts')
        if tm.get('weight_formula') != WEIGHTED_BCE_FORMULA:
            err(f'splits {v} weight_formula mismatch')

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
    if ref_prov.get('previous_adapt_aggregate') != PREV_ADAPT_SHA:
        err('provenance previous_adapt_aggregate sha mismatch')
    if ref_prov.get('previous_adapt_aggregate_path') != PREV_ADAPT_REL:
        err('provenance previous_adapt_aggregate_path mismatch')
    refs = payload.get('comparison_references', {})
    if refs.get('quoted') is not True:
        err('comparison_references.quoted is not True')
    if refs.get('status') != 'quoted_from_sha_verified_adapt_aggregate_not_recomputed_in_this_wave':
        err('comparison_references.status mismatch')
    check_adapt_quote_object(refs.get('adapt_quoted'), 'comparison_references.adapt_quoted', errors)
    caveat = str(refs.get('frame_scope_caveat', ''))
    if 'adapt350' not in caveat or 'adapt150' not in caveat or '[501,837]' not in caveat:
        err('comparison_references frame_scope_caveat missing')

    arch_top = payload.get('architecture', {})
    if set(arch_top.keys()) != set(VARIANTS):
        err('architecture variants mismatch')
    training = payload.get('training', {})
    if training.get('feature_names') != FEATURE_NAMES:
        err('training feature_names mismatch')
    if training.get('loss') != LOSS_NAME:
        err('training loss mismatch')
    if training.get('sample_weighting_formula') != WEIGHTED_BCE_FORMULA:
        err('training sample_weighting_formula mismatch')
    if training.get('pos_weight_definition') != POS_WEIGHT_DEFINITION:
        err('training pos_weight_definition mismatch')
    if training.get('sample_weight_assignment') != SAMPLE_WEIGHT_ASSIGNMENT:
        err('training sample_weight_assignment mismatch')
    if training.get('sample_weight_normalization') != SAMPLE_WEIGHT_NORMALIZATION:
        err('training sample_weight_normalization mismatch')
    expected_sw = {v: {'seen_sequence_weight': SEEN_WEIGHTS[v], 'target_05_weight': TARGET_WEIGHT} for v in VARIANTS}
    if training.get('sample_weights') != expected_sw:
        err('training sample_weights mismatch')
    weighting_blob = str(training.get('weighting', ''))
    for needle in (WEIGHTED_BCE_FORMULA, POS_WEIGHT_DEFINITION, SAMPLE_WEIGHT_ASSIGNMENT, SAMPLE_WEIGHT_NORMALIZATION):
        if needle not in weighting_blob:
            err('training weighting text missing required component')
    if training.get('epochs') != 80 or training.get('batch_size') != 512:
        err('training epochs/batch_size mismatch')
    if not _close(training.get('lr', 0), 0.01) or not _close(training.get('weight_decay', 0), 0.0001):
        err('training lr/weight_decay mismatch')
    if training.get('variants_identical_except') != ['seen_sequence_replay_weight']:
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
        exp_range = list(TARGET_TRAIN)
        exp_unused = []
        if tr.get('seed') != seed or tr.get('epochs') != 80 or tr.get('batch_size') != 512:
            err(f'{v}: training seed/epochs/batch mismatch')
        if tr.get('loss') != LOSS_NAME or tr.get('optimizer') != 'AdamW(lr=0.01, weight_decay=0.0001)':
            err(f'{v}: training loss/optimizer mismatch')
        if tr.get('feature_names') != FEATURE_NAMES:
            err(f'{v}: training feature_names mismatch')
        if tr.get('train_sequences') != TRAIN_SEQUENCES or tr.get('calib_sequences') != CALIB_SEQUENCES:
            err(f'{v}: training sequence lists mismatch')
        if tr.get('target_train_frames') != exp_range or tr.get('target_train_frame_count') != 350:
            err(f'{v}: training target train budget mismatch')
        if tr.get('target_train_unused_frames') != exp_unused:
            err(f'{v}: training target unused frames mismatch')
        if tr.get('target_calib_frames') != TARGET_CALIB or tr.get('target_holdout_frames') != TARGET_HOLDOUT:
            err(f'{v}: training target shared ranges mismatch')
        if tr.get('threshold_selection_rule') != THRESHOLD_RULE:
            err(f'{v}: training threshold_selection_rule mismatch')
        if tr.get('holdout_used_for_selection') is not False:
            err(f'{v}: training holdout_used_for_selection not False')
        if tr.get('identical_across_variants_except') != ['seen_sequence_replay_weight']:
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
        sw = tr.get('sample_weighting', {})
        if not isinstance(sw, dict) or sw.get('variant') != v:
            err(f'{v}: training sample_weighting missing/mismatched variant')
        else:
            if not _close(sw.get('seen_sequence_weight', 0), SEEN_WEIGHTS[v]) or not _close(sw.get('target_05_weight', 0), TARGET_WEIGHT):
                err(f'{v}: training sample_weighting weights mismatch')
            if sw.get('loss_name') != LOSS_NAME or sw.get('loss_formula') != WEIGHTED_BCE_FORMULA or sw.get('pos_weight_definition') != POS_WEIGHT_DEFINITION or sw.get('assignment') != SAMPLE_WEIGHT_ASSIGNMENT or sw.get('normalization') != SAMPLE_WEIGHT_NORMALIZATION:
                err(f'{v}: training sample_weighting formula metadata mismatch')
            sw_seen_rows = int(sw.get('seen_train_rows', 0)); sw_tgt_rows = int(sw.get('target_05_train_rows', 0)); sw_rows = int(sw.get('train_rows', 0))
            spv = splits.get('per_variant', {}).get(v, {}).get('train', {}).get('merged', {})
            if sw_seen_rows != int(spv.get('seen_train_rows', -1)) or sw_tgt_rows != int(spv.get('target_05_train_rows', -2)):
                err(f'{v}: sample_weighting row counts differ from splits metadata')
            if sw_rows != sw_seen_rows + sw_tgt_rows:
                err(f'{v}: sample_weighting total rows mismatch')
            expected_wsum = sw_seen_rows * SEEN_WEIGHTS[v] + sw_tgt_rows * TARGET_WEIGHT
            if not _close(sw.get('weight_sum', 0), expected_wsum, 1e-6):
                err(f'{v}: sample_weighting weight_sum mismatch')
            if sw.get('unique_weights') != sorted({SEEN_WEIGHTS[v], TARGET_WEIGHT}):
                err(f'{v}: sample_weighting unique weights mismatch')
            if pos > 0 and neg > 0 and not _close(float(sw.get('weighted_positive_mass', 0)) + float(sw.get('weighted_negative_mass', 0)), expected_wsum, 1e-6):
                err(f'{v}: weighted positive+negative mass != weight_sum')
            wrs = training.get('weighted_rows_summary', {}).get(v, {})
            for wk in ('seen_train_rows', 'target_05_train_rows', 'train_rows'):
                if wrs.get(wk) != sw.get(wk):
                    err(f'{v}: weighted_rows_summary {wk} differs from sample_weighting')
            for wk in ('weight_sum', 'weighted_positive_mass', 'weighted_negative_mass'):
                if not _close(wrs.get(wk, 0), sw.get(wk, 0), 1e-9):
                    err(f'{v}: weighted_rows_summary {wk} differs from sample_weighting')
            if not _close(sw.get('weight_sum', 0), spv.get('weight_sum', -1), 1e-6):
                err(f'{v}: sample_weighting weight_sum differs from splits metadata')
            for wk in ('weighted_positive_mass', 'weighted_negative_mass'):
                if not _close(sw.get(wk, 0), spv.get(wk, -1), 1e-6):
                    err(f'{v}: sample_weighting {wk} differs from splits metadata')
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
        if ck.get('sample_weighting') != tr.get('sample_weighting'):
            err(f'{v}: checkpoint sample_weighting differs from training metadata')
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
            ge = gate_v.get('evidence', {})
            if ge.get('target_05_evaluated_frames') != [501, 837] or ge.get('seen_sequence_weight') != SEEN_WEIGHTS[v] or ge.get('target_05_weight') != TARGET_WEIGHT or ge.get('loss') != LOSS_NAME:
                err(f'{v}: gate seed evidence weight/loss/frame scope mismatch')

    if raw_thr_values and not all(_close(x, raw_thr_values[0]) for x in raw_thr_values):
        err('raw threshold differs across variants')
    if len(raw_metric_snapshots) == 2:
        for seq in SEQUENCES:
            for k in REQUIRED_METRICS:
                if raw_metric_snapshots['replay2'].get(seq, {}).get(k) is None or raw_metric_snapshots['replay4'].get(seq, {}).get(k) is None:
                    continue
                if abs(float(raw_metric_snapshots['replay2'][seq][k]) - float(raw_metric_snapshots['replay4'][seq][k])) > 1e-12:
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
            st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for adapt-replay wave seeds 439/440')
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
        upload_plan = [('scripts/mot17_proposal_calibration_multiseq_adapt_replay.py', SCRIPT)]
        put(sftp, SCRIPT, remote + '/scripts/mot17_proposal_calibration_multiseq_adapt_replay.py')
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
            f'python3 -u scripts/mot17_proposal_calibration_multiseq_adapt_replay.py '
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


def extract_adapt_baseline(prev_agg, prev_sha):
    errors = []
    info = {
        'quoted': True,
        'source_artifact': {
            'path': PREV_ADAPT_REL,
            'sha256': prev_sha,
            'expected_sha256': PREV_ADAPT_SHA,
            'match': prev_sha == PREV_ADAPT_SHA,
            'schema': prev_agg.get('schema'),
            'wave': prev_agg.get('wave'),
            'wave_ok': prev_agg.get('wave_ok'),
        },
        'threshold_rule': THRESHOLD_RULE,
        'scope': QUOTED_ADAPT_BASELINE['scope'],
        'seeds': ADAPT_SEEDS,
    }
    if prev_sha != PREV_ADAPT_SHA:
        errors.append('previous adapt aggregate sha mismatch')
    if prev_agg.get('schema') != QUOTED_ADAPT_BASELINE['source_artifact']['schema']:
        errors.append('previous adapt aggregate schema mismatch')
    if prev_agg.get('wave') != QUOTED_ADAPT_BASELINE['source_artifact']['wave']:
        errors.append('previous adapt aggregate wave mismatch')
    if prev_agg.get('wave_ok') is not True:
        errors.append('previous adapt aggregate wave_ok is not True')
    seed_mean = prev_agg.get('seed_mean')
    if not isinstance(seed_mean, dict):
        errors.append('previous adapt aggregate seed_mean missing')
        return {'ok': False, 'errors': errors, 'info': info}
    gate = prev_agg.get('gate') or {}
    gate_pv = gate.get('per_variant') or {}
    adapt = {}
    for v in ('adapt350', 'adapt150'):
        sm = seed_mean.get(v)
        if not isinstance(sm, dict):
            errors.append(f'previous adapt aggregate seed_mean missing {v}')
            continue
        tgt = (sm.get('per_sequence') or {}).get(TARGET_SEQUENCE, {})
        th = sm.get('thresholds') or {}
        entry = {
            'target_train': [1, 350] if v == 'adapt350' else [1, 150],
            'target_05_head_seed_mean': {k: float((tgt.get('head') or {}).get(k)) for k in ('f1', 'auroc', 'precision', 'recall')},
            'target_05_head_per_seed': {
                str(s): {k: float((tgt.get('head_per_seed') or {}).get(str(s), {}).get(k)) for k in ('f1', 'auroc', 'precision', 'recall')}
                | {'threshold': float((th.get('threshold') or {}).get('per_seed', {}).get(str(s))), 'temperature': float((th.get('temperature') or {}).get('per_seed', {}).get(str(s)))}
                for s in ADAPT_SEEDS
            },
            'seen_head_seed_mean': {seq: {k: float((sm.get('per_sequence') or {}).get(seq, {}).get('head', {}).get(k)) for k in ('f1', 'auroc')} for seq in SEEN_SEQUENCES},
            'seen_head_per_seed': {seq: {str(s): {k: float((sm.get('per_sequence') or {}).get(seq, {}).get('head_per_seed', {}).get(str(s), {}).get(k)) for k in ('f1', 'auroc')} for s in ADAPT_SEEDS} for seq in SEEN_SEQUENCES},
            'thresholds': {
                'head_per_seed': {str(s): float((th.get('threshold') or {}).get('per_seed', {}).get(str(s))) for s in ADAPT_SEEDS},
                'head_mean': float((th.get('threshold') or {}).get('mean')),
                'head_range': float((th.get('threshold') or {}).get('range')),
                'temperature_per_seed': {str(s): float((th.get('temperature') or {}).get('per_seed', {}).get(str(s))) for s in ADAPT_SEEDS},
                'temperature_mean': float((th.get('temperature') or {}).get('mean')),
                'temperature_range': float((th.get('temperature') or {}).get('range')),
                'raw_threshold_per_seed': {str(s): float((th.get('raw_threshold') or {}).get('per_seed', {}).get(str(s))) for s in ADAPT_SEEDS},
                'raw_threshold_mean': float((th.get('raw_threshold') or {}).get('mean')),
            },
            'gate_status': (gate_pv.get(v) or {}).get('status'),
            'gate_failed_checks': (gate_pv.get(v) or {}).get('failed_checks'),
        }
        adapt[v] = entry
    info['adapt'] = adapt
    if adapt != QUOTED_ADAPT_BASELINE['variants']:
        errors.append('previous adapt aggregate adapt350/adapt150 values differ from embedded expected quote')
    raw = prev_agg.get('raw_new_baseline')
    if not isinstance(raw, dict):
        errors.append('previous adapt aggregate raw_new_baseline missing')
        raw = {}
    raw_per_seq = raw.get('per_sequence') or {}
    raw_out = {
        'raw_threshold': float(raw.get('raw_threshold', -1)),
        'calib_sequences': raw.get('calib_sequences'),
        'target_05_calib_frames': raw.get('target_05_calib_frames'),
        'target_05_holdout_frames': raw.get('target_05_holdout_frames'),
        'per_sequence': {seq: {k: float((raw_per_seq.get(seq) or {}).get(k, float('nan'))) for k in REQUIRED_METRICS} for seq in SEQUENCES},
        'aggregation': raw.get('aggregation'),
    }
    info['raw_new_baseline'] = raw_out
    raw_expected = QUOTED_ADAPT_BASELINE['raw_new_baseline']
    if not _close(raw_out['raw_threshold'], raw_expected['raw_threshold']):
        errors.append('previous adapt raw threshold differs from expected 0.62')
    for seq in SEQUENCES:
        for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold'):
            if not _close(raw_out['per_sequence'][seq][k], raw_expected['per_sequence'][seq][k]):
                errors.append(f'previous adapt raw {seq}/{k} differs from embedded expected quote')
    info['frame_scope_caveat'] = QUOTED_ADAPT_BASELINE['frame_scope_caveat']
    info['gate_statuses'] = {v: adapt.get(v, {}).get('gate_status') for v in ('adapt350', 'adapt150')}
    info['note'] = 'Quoted from the SHA-verified adapt-wave aggregate; not recomputed in this wave.'
    return {'ok': not errors, 'errors': errors, 'info': info}


def verify_embedded_quotes(payloads, adapt_info):
    errors = []
    for p in payloads:
        refs = p.get('comparison_references', {})
        q = refs.get('adapt_quoted')
        check_adapt_quote_object(q, f"seed {p.get('seed')} embedded adapt quote", errors)
        ref_sha = p.get('provenance', {}).get('reference_artifact_sha256', {}).get('previous_adapt_aggregate')
        if ref_sha != PREV_ADAPT_SHA:
            errors.append(f"seed {p.get('seed')} provenance reference sha mismatch")
    if not (isinstance(adapt_info, dict) and adapt_info.get('ok') is True):
        errors.append('adapt baseline info not ok')
    return {
        'ok': not errors,
        'errors': errors,
        'note': 'All embedded quoted adapt350/adapt150 baselines match the SHA-verified previous aggregate and expected constants.',
    }


def verify_raw_consistency(payloads, adapt_info):
    errors = []
    if len(payloads) != 2:
        return {'ok': False, 'errors': ['expected 2 payloads'], 'adapt_raw_baseline_match': False}
    base_raw_thr = payloads[0].get('raw_threshold', {}).get('replay2')
    base_seq = {seq: payloads[0].get('per_sequence_metrics', {}).get('replay2', {}).get(seq, {}).get('raw_detector_baseline', {}) for seq in SEQUENCES}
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
    adapt_match = False
    compared = {}
    if isinstance(adapt_info, dict) and adapt_info.get('ok') is True:
        araw = adapt_info['info']['raw_new_baseline']
        seq_ok = True
        for seq in SEQUENCES:
            compared[seq] = {}
            for key in REQUIRED_METRICS:
                got = base_seq[seq].get(key)
                exp = araw['per_sequence'][seq].get(key)
                ok = got is not None and exp is not None and abs(float(got) - float(exp)) <= 1e-12
                compared[seq][key] = bool(ok)
                if not ok:
                    seq_ok = False
                    errors.append(f'raw baseline mismatch vs adapt wave: {seq}/{key} new={got!r} adapt={exp!r}')
        if not _close(base_raw_thr, araw['raw_threshold'], 1e-12):
            seq_ok = False
            errors.append(f'raw threshold differs from adapt-wave raw threshold: new={base_raw_thr!r} adapt={araw["raw_threshold"]!r}')
        adapt_match = bool(seq_ok and _close(base_raw_thr, araw['raw_threshold'], 1e-12))
    else:
        errors.append('adapt baseline info unavailable for raw comparison')
    return {
        'ok': not errors,
        'errors': errors[:120],
        'raw_threshold_reference': base_raw_thr,
        'adapt_raw_baseline_match': adapt_match,
        'adapt_raw_threshold_expected': 0.62,
        'new_raw_threshold_recomputed': float(base_raw_thr) if isinstance(base_raw_thr, (int, float)) else None,
        'target_05_new_raw': {k: base_seq[TARGET_SEQUENCE].get(k) for k in ('precision', 'recall', 'f1', 'auroc', 'threshold')},
        'target_05_adapt_raw_expected': {k: (0.62 if k == 'threshold' else float(QUOTED_ADAPT_BASELINE['raw_new_baseline']['target_05'][k])) for k in ('precision', 'recall', 'f1', 'auroc', 'threshold')},
        'compared_fields': compared,
        'note': 'Raw baseline threshold and holdout metrics verified identical across both replay variants and both seeds, and identical (tolerance 1e-12 on all REQUIRED_METRICS) to the SHA-verified adapt-wave raw baseline on the same 05 [501,837] scope; raw threshold recomputed as 0.62 (5-seq macro-F1).',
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


def build_hypothesis(payloads, seed_mean, adapt_info):
    if len(payloads) != 2 or len(seed_mean) != len(VARIANTS):
        return {'ok': False, 'errors': ['expected 2 payloads and 2 variants'], 'per_variant': {}, 'summary': {}}
    by_seed = {int(p['seed']): p for p in payloads}
    adapt350_auroc = float(QUOTED_ADAPT_BASELINE['variants']['adapt350']['target_05_head_seed_mean']['auroc'])
    raw10_expected = float(QUOTED_ADAPT_BASELINE['raw_new_baseline']['per_sequence'][SEEN_SEQUENCES[3]]['f1'])
    per_variant = {}
    for v in VARIANTS:
        sm = seed_mean[v]
        t05 = sm['per_sequence'][TARGET_SEQUENCE]
        h05_mean = t05['head']
        r05_mean = t05['raw_detector_baseline']
        seen10 = sm['per_sequence'].get(SEEN_SEQUENCES[3], {})
        h10 = seen10.get('head', {})
        r10 = seen10.get('raw_detector_baseline', {})
        thr_range = float(sm['thresholds']['threshold']['range'])
        iv_ok = all(
            float(sm['per_sequence'][seq]['head']['f1']) >= float(sm['per_sequence'][seq]['raw_detector_baseline']['f1']) - 1e-12
            and float(sm['per_sequence'][seq]['head']['auroc']) > float(sm['per_sequence'][seq]['raw_detector_baseline']['auroc'])
            for seq in SEEN_SEQUENCES
        )
        per_seed_f1 = {}
        for s in NEW_SEEDS:
            p = by_seed.get(s)
            h = p['per_sequence_metrics'][v][TARGET_SEQUENCE]['head'] if p else {}
            r = p['per_sequence_metrics'][v][TARGET_SEQUENCE]['raw_detector_baseline'] if p else {}
            per_seed_f1[str(s)] = {
                'head_f1': float(h.get('f1', 0.0)),
                'raw_f1': float(r.get('f1', 1.0)),
                'head_auroc': float(h.get('auroc', 0.0)),
                'raw_auroc': float(r.get('auroc', 1.0)),
                'pass_f1_ge_raw': bool(float(h.get('f1', 0.0)) >= float(r.get('f1', 1.0)) - 1e-12),
            }
        checks = {
            'i_target_05_seed_mean_auroc_ge_quoted_adapt350': bool(float(h05_mean['auroc']) >= adapt350_auroc - 1e-12),
            'ii_seen_10_seed_mean_f1_ge_raw': bool(float(h10.get('f1', 0.0)) >= float(r10.get('f1', 1.0)) - 1e-12),
            'iii_head_threshold_two_seed_range_le_0_05': bool(thr_range <= 0.05 + 1e-12),
            'iv_seen_all_seqs_seed_mean_f1_ge_raw_and_auroc_gt_raw': bool(iv_ok),
            'v_target_05_each_seed_f1_ge_raw': bool(all(per_seed_f1[str(s)]['pass_f1_ge_raw'] for s in NEW_SEEDS)),
        }
        failed = [k for k, ok in checks.items() if not ok]
        all_pass = all(checks.values())
        per_variant[v] = {
            'variant': v,
            'hypothesis': 'adapt350_forgetting_mitigated',
            'checks': checks,
            'failed_checks': failed,
            'adapt350_forgetting_mitigated': bool(all_pass),
            'hypothesis_label': 'hypothesis_supported' if all_pass else 'hypothesis_not_supported',
            'evidence': {
                'target_05_head_seed_mean_f1': float(h05_mean['f1']),
                'target_05_head_seed_mean_auroc': float(h05_mean['auroc']),
                'quoted_adapt350_target_05_head_seed_mean_auroc': adapt350_auroc,
                'delta_target_05_seed_mean_auroc_minus_quote': float(h05_mean['auroc'] - adapt350_auroc),
                'seen_10_head_seed_mean_f1': float(h10.get('f1', 0.0)),
                'seen_10_raw_f1': float(r10.get('f1', 0.0)),
                'raw_seen_10_expected_f1': raw10_expected,
                'head_threshold_per_seed': {str(s): float(sm['thresholds']['threshold']['per_seed'][str(s)]) for s in NEW_SEEDS},
                'head_threshold_range': thr_range,
                'head_threshold_range_limit': 0.05,
                'target_05_per_seed_f1': per_seed_f1,
                'seen_table': {
                    seq: {
                        'head_seed_mean_f1': float(sm['per_sequence'][seq]['head']['f1']),
                        'head_seed_mean_auroc': float(sm['per_sequence'][seq]['head']['auroc']),
                        'raw_f1': float(sm['per_sequence'][seq]['raw_detector_baseline']['f1']),
                        'raw_auroc': float(sm['per_sequence'][seq]['raw_detector_baseline']['auroc']),
                    } for seq in SEEN_SEQUENCES
                },
                'target_05_raw_f1': float(r05_mean['f1']),
            },
            'rule': 'Predeclared (separately from the gate): adapt350_forgetting_mitigated = (i) 05 holdout seed-mean AUROC >= quoted adapt350 0.8918087121212122 (same frame scope [501,837] and protocol-aligned apart from seen weighting; quoted SHA-verified); (ii) seen MOT17-10 seed-mean F1 >= new raw 0.883756345177665; (iii) head threshold two-seed range <= 0.05; (iv) every seen sequence F1 seed-mean >= raw and AUROC seed-mean > raw; (v) 05 holdout each seed F1 >= raw. All five pass -> hypothesis_supported; otherwise hypothesis_not_supported. hypothesis_supported does not override the gate advisory/diagnostic label.',
        }
    return {
        'name': 'adapt350_forgetting_mitigated',
        'predeclared': True,
        'definition': 'For each replay variant (replay2, replay4): all of (i)-(v) must pass to label hypothesis_supported. (i) target 05 holdout [501,837] seed-mean head AUROC >= quoted adapt350 0.8918087121212122 (same frames/protocol-aligned; SHA-verified quote); (ii) seen MOT17-10 seed-mean head F1 >= new raw 0.883756345177665; (iii) two-seed head threshold range <= 0.05; (iv) all four seen sequences have F1 seed-mean >= raw and AUROC seed-mean > raw; (v) each seed 05 holdout F1 >= raw F1. This hypothesis is recorded separately from the gate; if only gate-b fails the variant remains diagnostic while forgetting_mitigated may still hold descriptively.',
        'quoted_adapt350_target_05_auroc': adapt350_auroc,
        'raw_seen_10_expected_f1': raw10_expected,
        'per_variant': per_variant,
        'summary': {v: {'adapt350_forgetting_mitigated': per_variant[v]['adapt350_forgetting_mitigated'], 'hypothesis_label': per_variant[v]['hypothesis_label'], 'failed_checks': per_variant[v]['failed_checks'], 'gate_status': None, 'gate_admission_label': None} for v in per_variant},
    }


def build_gate(payloads, seed_mean, evidence, hypothesis=None):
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
            t05 = sm['per_sequence'][TARGET_SEQUENCE]
            h05 = t05['head']
            r05 = t05['raw_detector_baseline']
            seen_f1 = {seq: float(sm['per_sequence'][seq]['head']['f1']) for seq in SEEN_SEQUENCES}
            seen_auroc = {seq: float(sm['per_sequence'][seq]['head']['auroc']) for seq in SEEN_SEQUENCES}
            raw_f1 = {seq: float(sm['per_sequence'][seq]['raw_detector_baseline']['f1']) for seq in SEEN_SEQUENCES}
            raw_auroc = {seq: float(sm['per_sequence'][seq]['raw_detector_baseline']['auroc']) for seq in SEEN_SEQUENCES}
            thr_vals = {str(s): float(sm['thresholds']['threshold']['per_seed'][str(s)]) for s in NEW_SEEDS}
            thr_range = float(sm['thresholds']['threshold']['range'])
            raw_thr_vals = {str(s): float(sm['thresholds']['raw_threshold']['per_seed'][str(s)]) for s in NEW_SEEDS}
            temp_vals = {str(s): float(sm['thresholds']['temperature']['per_seed'][str(s)]) for s in NEW_SEEDS}
            t05_head_f1_mean = float(h05['f1']); t05_head_auroc_mean = float(h05['auroc'])
            t05_raw_f1 = float(r05['f1']); t05_raw_auroc = float(r05['auroc'])
        else:
            seen_f1 = seen_auroc = raw_f1 = raw_auroc = thr_vals = raw_thr_vals = temp_vals = {}
            thr_range = None
            t05_head_f1_mean = t05_head_auroc_mean = t05_raw_f1 = t05_raw_auroc = None
        checks = {
            'a_target_05_holdout_seed_mean_f1_ge_raw': bool(t05_head_f1_mean is not None and t05_head_f1_mean >= t05_raw_f1 - 1e-12),
            'b_target_05_holdout_seed_mean_auroc_ge_raw': bool(t05_head_auroc_mean is not None and t05_head_auroc_mean >= t05_raw_auroc - 1e-12),
            'c_seen_holdout_seed_mean_f1_ge_raw_all_seqs': bool(seen_f1 and all(seen_f1[seq] >= raw_f1[seq] - 1e-12 for seq in SEEN_SEQUENCES)),
            'd_seen_holdout_seed_mean_auroc_gt_raw_all_seqs': bool(seen_auroc and all(seen_auroc[seq] > raw_auroc[seq] for seq in SEEN_SEQUENCES)),
            'e_head_threshold_two_seed_range_le_0_05': bool(thr_range is not None and thr_range <= 0.05 + 1e-12),
        }
        failed = [k for k, ok in checks.items() if not ok]
        status = 'advisory_candidate' if (integrity and all(checks.values())) else 'diagnostic_only'
        label = 'advisory-candidate' if status == 'advisory_candidate' else 'diagnostic'
        if not integrity:
            failed.append('integrity_precondition_verified_artifacts_and_zero_returncodes')
        adapt_style = {
            'a_both_seeds_target_05_f1_ge_raw': bool(all(per_seed_checks[str(s)]['a_target_05_holdout_f1_ge_raw'] for s in NEW_SEEDS)),
            'b_both_seeds_target_05_auroc_ge_raw': bool(all(per_seed_checks[str(s)]['b_target_05_holdout_auroc_ge_raw'] for s in NEW_SEEDS)),
            'note': 'Recorded for transparency/comparability with the adapt wave, whose per-seed formulation required both seeds individually. The primary predeclared checks (a)/(b) of this replay wave use the target 05 seed means as assigned; the separate adapt350_forgetting_mitigated hypothesis additionally requires per-seed 05 F1 >= raw.',
        }
        related_hyp = None
        if isinstance(hypothesis, dict) and v in (hypothesis.get('per_variant') or {}):
            hv = hypothesis['per_variant'][v]
            related_hyp = {
                'name': 'adapt350_forgetting_mitigated',
                'adapt350_forgetting_mitigated': hv.get('adapt350_forgetting_mitigated'),
                'hypothesis_label': hv.get('hypothesis_label'),
                'failed_checks': hv.get('failed_checks'),
                'note': 'Separate predeclared hypothesis; hypothesis_supported does not override this gate label.',
            }
        assessments[v] = {
            'variant': v,
            'seeds': list(NEW_SEEDS),
            'status': status,
            'admission_label': label,
            'integrity_precondition_verified_artifacts_and_zero_returncodes': integrity,
            'checks': checks,
            'checks_scope': {
                'a_target_05_holdout_seed_mean_f1_ge_raw': 'unweighted two-seed mean head F1 >= raw F1 on target 05 holdout [501,837] (tolerance 1e-12)',
                'b_target_05_holdout_seed_mean_auroc_ge_raw': 'unweighted two-seed mean head AUROC >= raw AUROC on target 05 holdout [501,837] (tolerance 1e-12)',
                'c_seen_holdout_seed_mean_f1_ge_raw_all_seqs': 'unweighted two-seed mean head F1 >= raw F1 for each seen sequence 02/04/09/10 (tolerance 1e-12)',
                'd_seen_holdout_seed_mean_auroc_gt_raw_all_seqs': 'unweighted two-seed mean head AUROC > raw AUROC (strict) for each seen sequence 02/04/09/10',
                'e_head_threshold_two_seed_range_le_0_05': 'max-min of head thresholds across seeds 439/440 <= 0.05 (tolerance 1e-12)',
            },
            'per_seed_checks': per_seed_checks,
            'per_seed_evidence': per_seed_evidence,
            'adapt_wave_style_per_seed_formulation': adapt_style,
            'evidence': {
                'target_05_head_f1_seed_mean': t05_head_f1_mean,
                'target_05_raw_f1': t05_raw_f1,
                'target_05_head_auroc_seed_mean': t05_head_auroc_mean,
                'target_05_raw_auroc': t05_raw_auroc,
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
                }} for s, tid in ((s, next(t for t, m in TASKS.items() if int(m['seed']) == int(s))) for s in NEW_SEEDS)},
            },
            'related_hypothesis': related_hyp,
            'failed_checks': failed,
            'rule': 'Transparent post-hoc descriptive admission gate, defined before running: for each variant, (a) 05 holdout seed-mean F1 >= raw; (b) 05 holdout seed-mean AUROC >= raw; (c) seen-sequence holdout seed-mean F1 >= raw for each seen sequence; (d) seen-sequence holdout seed-mean AUROC > raw for each seen sequence; (e) head threshold two-seed range <= 0.05. Advisory-candidate only if integrity precondition and all (a)-(e) pass; otherwise diagnostic. The adapt-wave-style per-seed a/b formulation is additionally recorded without changing the primary rule. No rule changes and no seed cherry-picking. Even advisory-candidate remains advisory-only/effect-free, single fixed split, two seeds, target-adapted evidence; not a release or execution authorization.',
        }
    return {
        'rule': 'Transparent post-hoc descriptive gate, defined before running: for each variant, (a) 05 holdout seed-mean F1 >= raw F1; (b) 05 holdout seed-mean AUROC >= raw AUROC; (c) seen-sequence holdout seed-mean F1 >= raw for each seen sequence; (d) seen-sequence holdout seed-mean AUROC > raw for each seen sequence; (e) head threshold two-seed range <= 0.05. Only variants passing all checks are labelled advisory-candidate, otherwise diagnostic. Rules were not adjusted and seeds were not cherry-picked. Adapt-wave-style per-seed a/b is reported separately for comparability; hypothesis (v) separately requires per-seed 05 F1 >= raw.',
        'scope': 'seeds_439_440',
        'raw_baseline_note': 'Raw baseline uses the 5-sequence macro-F1 threshold selected on merged calib (including 05 calib [351,500]); target 05 raw metrics are [501,837] only; recomputed raw baseline verified identical to the SHA-verified adapt-wave raw baseline.',
        'per_variant': assessments,
        'summary': {v: {'status': assessments[v]['status'], 'admission_label': assessments[v]['admission_label'], 'failed_checks': assessments[v]['failed_checks'], 'integrity_precondition': assessments[v]['integrity_precondition_verified_artifacts_and_zero_returncodes']} for v in assessments},
    }


def build_analysis(seed_mean, payloads, adapt_info, hypothesis, runs, evidence):
    if isinstance(adapt_info, dict) and isinstance(adapt_info.get('info'), dict):
        adapt_info = adapt_info['info']
    if len(payloads) != 2 or len(seed_mean) != len(VARIANTS) or not isinstance(adapt_info, dict):
        return None
    by_seed = {int(p['seed']): p for p in payloads}
    ai_adapt = adapt_info.get('adapt', {})
    ai_raw = adapt_info.get('raw_new_baseline', {})
    adapt350 = ai_adapt.get('adapt350', {})
    adapt150 = ai_adapt.get('adapt150', {})
    raw_thr = float(by_seed[NEW_SEEDS[0]]['raw_threshold']['replay2'])

    def intra_row(v):
        sm = seed_mean[v]
        t05 = sm['per_sequence'][TARGET_SEQUENCE]
        h = t05['head']; r = t05['raw_detector_baseline']
        return {
            'head_f1': float(h['f1']), 'head_auroc': float(h['auroc']), 'head_precision': float(h['precision']), 'head_recall': float(h['recall']),
            'raw_f1': float(r['f1']), 'raw_auroc': float(r['auroc']), 'raw_precision': float(r['precision']), 'raw_recall': float(r['recall']),
            'head_threshold_mean': float(sm['thresholds']['threshold']['mean']), 'head_threshold_range': float(sm['thresholds']['threshold']['range']),
            'temperature_mean': float(sm['thresholds']['temperature']['mean']), 'temperature_range': float(sm['thresholds']['temperature']['range']),
        }

    def quoted_row(q):
        q = q or {}
        o = q.get('target_05_head_seed_mean', {})
        th = q.get('thresholds', {})
        return {
            'head_f1': float(o.get('f1', 0.0)), 'head_auroc': float(o.get('auroc', 0.0)),
            'head_precision': float(o.get('precision', 0.0)), 'head_recall': float(o.get('recall', 0.0)),
            'head_threshold_mean': float(th.get('head_mean', 0.0)), 'head_threshold_range': float(th.get('head_range', 0.0)),
            'temperature_mean': float(th.get('temperature_mean', 0.0)), 'temperature_range': float(th.get('temperature_range', 0.0)),
        }

    def delta_rows(new, old):
        return {k: float(new[k] - old[k]) for k in new if k in old}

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
        seg_mean = {seg_name: tsm['holdout_segment_robustness_descriptive_seed_mean']['segments'][seg_name] for seg_name in TARGET_SEGMENTS}
        target[v] = {
            'sequence': TARGET_SEQUENCE, 'scope': 'MOT17-05 holdout [501,837] (337 frames)',
            'evaluated_frames': [501, 837], 'frame_count': 337,
            'proposal_count': int(tsm['head']['proposal_count']) if 'proposal_count' in tsm['head'] else None,
            'gt_count': int(tsm['head']['gt_count']) if 'gt_count' in tsm['head'] else None,
            'head_per_seed': {str(s): per_seed[str(s)]['head'] for s in NEW_SEEDS},
            'raw_detector_baseline_per_seed': {str(s): per_seed[str(s)]['raw_detector_baseline'] for s in NEW_SEEDS},
            'head_seed_mean': {'f1': float(tsm['head']['f1']), 'auroc': float(tsm['head']['auroc']), 'precision': float(tsm['head']['precision']), 'recall': float(tsm['head']['recall']), 'threshold_mean': float(sm['thresholds']['threshold']['mean']), 'threshold_range': float(sm['thresholds']['threshold']['range']), 'temperature_mean': float(sm['thresholds']['temperature']['mean']), 'temperature_range': float(sm['thresholds']['temperature']['range'])},
            'raw_detector_baseline_seed_mean': {'f1': float(tsm['raw_detector_baseline']['f1']), 'auroc': float(tsm['raw_detector_baseline']['auroc']), 'precision': float(tsm['raw_detector_baseline']['precision']), 'recall': float(tsm['raw_detector_baseline']['recall']), 'threshold': float(sm['thresholds']['raw_threshold']['mean'])},
            'delta_head_seed_mean_minus_raw': {'f1': float(tsm['head']['f1'] - tsm['raw_detector_baseline']['f1']), 'auroc': float(tsm['head']['auroc'] - tsm['raw_detector_baseline']['auroc']), 'precision': float(tsm['head']['precision'] - tsm['raw_detector_baseline']['precision']), 'recall': float(tsm['head']['recall'] - tsm['raw_detector_baseline']['recall'])},
            'thresholds': {'head_threshold_per_seed': sm['thresholds']['threshold']['per_seed'], 'head_threshold_mean': sm['thresholds']['threshold']['mean'], 'head_threshold_range': sm['thresholds']['threshold']['range'], 'temperature_per_seed': sm['thresholds']['temperature']['per_seed'], 'temperature_mean': sm['thresholds']['temperature']['mean'], 'temperature_range': sm['thresholds']['temperature']['range'], 'raw_threshold_per_seed': sm['thresholds']['raw_threshold']['per_seed'], 'raw_threshold_mean': sm['thresholds']['raw_threshold']['mean']},
            'per_seed_detail': per_seed,
            'front_back_segments_descriptive': {'note': 'Simple front/back half descriptive robustness; thresholds/temperature reused per seed; no reselection; not used in gate.', 'split_definition': 'front_half=[501,669] (169 frames), back_half=[670,837] (168 frames)', 'segments_seed_mean': seg_mean},
        }

    raw_new = {
        'note': 'New raw detector baseline recomputed in this wave: threshold selected by the 5-sequence macro-F1 rule on merged calib (02/04/09/10 + 05 calib [351,500]); identical across replay variants and seeds; target 05 metrics are [501,837] only.',
        'threshold_rule': THRESHOLD_RULE,
        'raw_threshold': raw_thr,
        'calib_sequences': list(CALIB_SEQUENCES),
        'target_05_calib_frames': list(TARGET_CALIB),
        'target_05_holdout_frames': list(TARGET_HOLDOUT),
        'per_sequence': {seq: {k: by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['replay2'][seq]['raw_detector_baseline'][k] for k in REQUIRED_METRICS if k in by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['replay2'][seq]['raw_detector_baseline']} for seq in SEQUENCES},
        'aggregation': {grp: {'pooled': by_seed[NEW_SEEDS[0]]['aggregation']['replay2'][grp]['pooled']['raw_detector_baseline'], 'macro': by_seed[NEW_SEEDS[0]]['aggregation']['replay2'][grp]['macro']['raw_detector_baseline']} for grp in REQUIRED_GROUPS},
        'target_05_front_back_segments_descriptive': {seg_name: {'frames': TARGET_SEGMENTS[seg_name], 'f1': float(by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['replay2'][TARGET_SEQUENCE]['holdout_segment_robustness_descriptive']['segments'][seg_name]['raw_detector_baseline']['f1']), 'auroc': float(by_seed[NEW_SEEDS[0]]['per_sequence_metrics']['replay2'][TARGET_SEQUENCE]['holdout_segment_robustness_descriptive']['segments'][seg_name]['raw_detector_baseline']['auroc'])} for seg_name in TARGET_SEGMENTS},
        'quoted_adapt_raw': {'raw_threshold': float(ai_raw.get('raw_threshold', 0.0)), 'target_05': {k: ai_raw.get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get(k) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold')}, 'per_sequence': {seq: {'f1': float(ai_raw.get('per_sequence', {}).get(seq, {}).get('f1', 0.0)), 'auroc': float(ai_raw.get('per_sequence', {}).get(seq, {}).get('auroc', 0.0))} for seq in SEQUENCES}},
        'frame_scope_caveat': 'New raw 05 metrics are [501,837] with 05 calib [351,500] included in threshold selection; recomputed threshold expected 0.62 and verified equal to the SHA-verified adapt-wave raw baseline on the same frames.',
    }
    raw_mismatch = []
    if not _close(raw_thr, float(ai_raw.get('raw_threshold', -1)), 1e-12):
        raw_mismatch.append('raw_threshold')
    for seq in SEQUENCES:
        for k in REQUIRED_METRICS:
            got = raw_new['per_sequence'][seq].get(k)
            exp = ai_raw.get('per_sequence', {}).get(seq, {}).get(k)
            if got is None or exp is None or not _close(got, exp, 1e-12):
                raw_mismatch.append(f'{seq}/{k}')
    raw_new['matches_quoted_adapt_raw_on_same_frames'] = not raw_mismatch
    raw_new['mismatches_vs_quoted_adapt_raw'] = raw_mismatch

    quoted350_row = quoted_row(adapt350)
    quoted150_row = quoted_row(adapt150)
    direct = {
        'note': 'Direct comparison of replay2/replay4 with quoted adapt350/adapt150 and the newly recomputed raw baseline on the same five-sequence holdout protocol. adapt350 is protocol-aligned (same splits, architecture, optimizer, epochs, batch, pos_weight definition, seed reset protocol; only seen-sequence sample weight differs); adapt150 used 05 train [1,150] and is quoted as historical context only. Quoted adapt values come from the SHA-verified previous aggregate and were not recomputed.',
        'protocol_alignment': {
            'replay2_vs_quoted_adapt350': 'identical splits (seen unchanged; 05 train [1,350], calib [351,500], holdout [501,837]), architecture 7->64->32->1, fixed1920, 7 features, AdamW lr .01/wd 1e-4, 80 epochs, batch 512, seed reset per variant, global pos_weight=train_neg/train_pos; only difference is seen-sequence per-example sample weight 2.0 vs 1.0 (target 05 = 1.0 both)',
            'replay4_vs_quoted_adapt350': 'same as replay2 but seen-sequence per-example sample weight 4.0; adapt350 unweighted; target 05 weight 1.0 both',
            'adapt150': 'different target 05 train budget [1,150] (unused [151,350]); quoted historical context only, not protocol-identical',
            'seeds': {'replay': list(NEW_SEEDS), 'quoted_adapt': list(ADAPT_SEEDS)},
        },
        'quoted_adapt': {
            'source_artifact': {'path': PREV_ADAPT_REL, 'sha256': PREV_ADAPT_SHA},
            'adapt350_target_05': quoted350_row,
            'adapt150_target_05': quoted150_row,
            'adapt350_seen_head_seed_mean': adapt350.get('seen_head_seed_mean'),
            'adapt150_seen_head_seed_mean': adapt150.get('seen_head_seed_mean'),
            'adapt350_thresholds': adapt350.get('thresholds'),
            'adapt150_thresholds': adapt150.get('thresholds'),
            'raw_new_baseline': {'raw_threshold': float(ai_raw.get('raw_threshold', 0.0)), 'target_05': raw_new['quoted_adapt_raw']['target_05'], 'per_sequence': raw_new['quoted_adapt_raw']['per_sequence']},
        },
        'target_05_table': {
            'quoted_adapt350': quoted350_row,
            'quoted_adapt150': quoted150_row,
            'replay2': intra_row('replay2'),
            'replay4': intra_row('replay4'),
            'replay2_delta_vs_adapt350': delta_rows(intra_row('replay2'), quoted350_row),
            'replay4_delta_vs_adapt350': delta_rows(intra_row('replay4'), quoted350_row),
            'replay2_delta_vs_adapt150': delta_rows(intra_row('replay2'), quoted150_row),
            'replay4_delta_vs_adapt150': delta_rows(intra_row('replay4'), quoted150_row),
        },
        'raw_target_05': raw_new['quoted_adapt_raw']['target_05'],
        'seen_table': {},
        'by_variant': {},
    }
    for v in VARIANTS:
        sm = seed_mean[v]
        intra = intra_row(v)
        seen_head = {seq: {'f1': float(sm['per_sequence'][seq]['head']['f1']), 'auroc': float(sm['per_sequence'][seq]['head']['auroc'])} for seq in SEEN_SEQUENCES}
        seen_raw = {seq: {'f1': float(sm['per_sequence'][seq]['raw_detector_baseline']['f1']), 'auroc': float(sm['per_sequence'][seq]['raw_detector_baseline']['auroc'])} for seq in SEEN_SEQUENCES}
        seen_delta_raw = {seq: {'f1': float(seen_head[seq]['f1'] - seen_raw[seq]['f1']), 'auroc': float(seen_head[seq]['auroc'] - seen_raw[seq]['auroc'])} for seq in SEEN_SEQUENCES}
        seen_delta_350 = {seq: {'f1': float(seen_head[seq]['f1'] - adapt350['seen_head_seed_mean'][seq]['f1']), 'auroc': float(seen_head[seq]['auroc'] - adapt350['seen_head_seed_mean'][seq]['auroc'])} for seq in SEEN_SEQUENCES}
        seen_delta_150 = {seq: {'f1': float(seen_head[seq]['f1'] - adapt150['seen_head_seed_mean'][seq]['f1']), 'auroc': float(seen_head[seq]['auroc'] - adapt150['seen_head_seed_mean'][seq]['auroc'])} for seq in SEEN_SEQUENCES}
        direct['by_variant'][v] = {
            'variant': v,
            'target_05_intra_row': intra,
            'target_05_delta_vs_adapt350': delta_rows(intra, quoted350_row),
            'target_05_delta_vs_adapt150': delta_rows(intra, quoted150_row),
            'target_05_head_seed_mean': target[v]['head_seed_mean'],
            'target_05_head_per_seed': target[v]['head_per_seed'],
            'target_05_raw_seed_mean': target[v]['raw_detector_baseline_seed_mean'],
            'seen_head_seed_mean': seen_head,
            'seen_raw_detector_baseline_seed_mean': seen_raw,
            'seen_delta_head_seed_mean_minus_new_raw': seen_delta_raw,
            'seen_delta_head_seed_mean_minus_quoted_adapt350': seen_delta_350,
            'seen_delta_head_seed_mean_minus_quoted_adapt150': seen_delta_150,
            'thresholds': target[v]['thresholds'],
            'raw_threshold': raw_thr,
        }
    for seq in SEEN_SEQUENCES:
        raw_s = float(seed_mean[VARIANTS[0]]['per_sequence'][seq]['raw_detector_baseline']['f1'])
        raw_a = float(seed_mean[VARIANTS[0]]['per_sequence'][seq]['raw_detector_baseline']['auroc'])
        row = {
            'new_raw_seed_mean': {'f1': raw_s, 'auroc': raw_a},
            'quoted_adapt350_head_seed_mean': {'f1': float(adapt350['seen_head_seed_mean'][seq]['f1']), 'auroc': float(adapt350['seen_head_seed_mean'][seq]['auroc'])},
            'quoted_adapt150_head_seed_mean': {'f1': float(adapt150['seen_head_seed_mean'][seq]['f1']), 'auroc': float(adapt150['seen_head_seed_mean'][seq]['auroc'])},
        }
        for v in VARIANTS:
            bh = direct['by_variant'][v]['seen_head_seed_mean'][seq]
            row[v] = {
                'head_f1': bh['f1'], 'head_auroc': bh['auroc'],
                'delta_f1_vs_new_raw': float(bh['f1'] - raw_s), 'delta_auroc_vs_new_raw': float(bh['auroc'] - raw_a),
                'delta_f1_vs_quoted_adapt350': float(bh['f1'] - adapt350['seen_head_seed_mean'][seq]['f1']),
                'delta_auroc_vs_quoted_adapt350': float(bh['auroc'] - adapt350['seen_head_seed_mean'][seq]['auroc']),
                'delta_f1_vs_quoted_adapt150': float(bh['f1'] - adapt150['seen_head_seed_mean'][seq]['f1']),
                'delta_auroc_vs_quoted_adapt150': float(bh['auroc'] - adapt150['seen_head_seed_mean'][seq]['auroc']),
            }
        direct['seen_table'][seq] = row

    seen_changes = {}
    for seq in SEEN_SEQUENCES:
        # Take per-sequence raw/quoted rows from the already-built per-sequence direct table.
        table_row = direct['seen_table'][seq]
        entry = {
            'holdout_frames': SEEN_SPLITS[seq]['holdout'],
            'new_raw_seed_mean': dict(table_row['new_raw_seed_mean']),
            'quoted_adapt350_head_seed_mean': dict(table_row['quoted_adapt350_head_seed_mean']),
            'quoted_adapt150_head_seed_mean': dict(table_row['quoted_adapt150_head_seed_mean']),
            'variants': {},
        }
        for v in VARIANTS:
            heads = {str(s): by_seed[s]['per_sequence_metrics'][v][seq]['head'] for s in NEW_SEEDS}
            sm_head = seed_mean[v]['per_sequence'][seq]['head']
            sm_raw = seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']
            entry['variants'][v] = {
                'head_per_seed': {k: {'f1': float(x['f1']), 'auroc': float(x['auroc']), 'precision': float(x['precision']), 'recall': float(x['recall'])} for k, x in heads.items()},
                'head_seed_mean': {'f1': float(sm_head['f1']), 'auroc': float(sm_head['auroc']), 'precision': float(sm_head['precision']), 'recall': float(sm_head['recall'])},
                'raw_detector_baseline_seed_mean': {'f1': float(sm_raw['f1']), 'auroc': float(sm_raw['auroc']), 'precision': float(sm_raw['precision']), 'recall': float(sm_raw['recall']), 'threshold': float(sm_raw['threshold'])},
                'delta_head_seed_mean_minus_raw': {'f1': float(sm_head['f1'] - sm_raw['f1']), 'auroc': float(sm_head['auroc'] - sm_raw['auroc'])},
                'delta_head_seed_mean_minus_quoted_adapt350': {'f1': float(sm_head['f1'] - adapt350['seen_head_seed_mean'][seq]['f1']), 'auroc': float(sm_head['auroc'] - adapt350['seen_head_seed_mean'][seq]['auroc'])},
                'delta_head_seed_mean_minus_quoted_adapt150': {'f1': float(sm_head['f1'] - adapt150['seen_head_seed_mean'][seq]['f1']), 'auroc': float(sm_head['auroc'] - adapt150['seen_head_seed_mean'][seq]['auroc'])},
            }
        seen_changes[seq] = entry
    # Hard assertions: each sequence must use its own raw/quoted row and its own variant head values.
    for seq in SEEN_SEQUENCES:
        trow = direct['seen_table'][seq]
        ent = seen_changes[seq]
        if ent['new_raw_seed_mean'] != trow['new_raw_seed_mean']:
            raise RuntimeError(f'seen_holdout_changes raw mismatch vs direct table for {seq}')
        if ent['quoted_adapt350_head_seed_mean'] != trow['quoted_adapt350_head_seed_mean'] or ent['quoted_adapt150_head_seed_mean'] != trow['quoted_adapt150_head_seed_mean']:
            raise RuntimeError(f'seen_holdout_changes quoted mismatch vs direct table for {seq}')
        raw_sm = seed_mean[VARIANTS[0]]['per_sequence'][seq]['raw_detector_baseline']
        for key in ('f1', 'auroc'):
            if abs(float(ent['new_raw_seed_mean'][key]) - float(raw_sm[key])) > 1e-12:
                raise RuntimeError(f'seen_holdout_changes raw {seq}/{key} != seed_mean raw')
            if abs(float(ent['new_raw_seed_mean'][key]) - float(raw_new['per_sequence'][seq][key])) > 1e-12:
                raise RuntimeError(f'seen_holdout_changes raw {seq}/{key} != raw_new_baseline')
            if abs(float(ent['quoted_adapt350_head_seed_mean'][key]) - float(adapt350['seen_head_seed_mean'][seq][key])) > 1e-12:
                raise RuntimeError(f'seen_holdout_changes quoted adapt350 {seq}/{key} mismatch')
            if abs(float(ent['quoted_adapt150_head_seed_mean'][key]) - float(adapt150['seen_head_seed_mean'][seq][key])) > 1e-12:
                raise RuntimeError(f'seen_holdout_changes quoted adapt150 {seq}/{key} mismatch')
            expected350 = float(QUOTED_ADAPT_BASELINE['variants']['adapt350']['seen_head_seed_mean'][seq][key])
            expected150 = float(QUOTED_ADAPT_BASELINE['variants']['adapt150']['seen_head_seed_mean'][seq][key])
            if abs(float(ent['quoted_adapt350_head_seed_mean'][key]) - expected350) > 1e-12 or abs(float(ent['quoted_adapt150_head_seed_mean'][key]) - expected150) > 1e-12:
                raise RuntimeError(f'seen_holdout_changes quoted constant mismatch {seq}/{key}')
        for v in VARIANTS:
            vh = ent['variants'][v]['head_seed_mean']
            src = seed_mean[v]['per_sequence'][seq]['head']
            if abs(float(vh['f1']) - float(src['f1'])) > 1e-12 or abs(float(vh['auroc']) - float(src['auroc'])) > 1e-12:
                raise RuntimeError(f'seen_holdout_changes variants {v} head mismatch vs seed_mean for {seq}')
            if abs(float(vh['f1']) - float(trow[v]['head_f1'])) > 1e-12 or abs(float(vh['auroc']) - float(trow[v]['head_auroc'])) > 1e-12:
                raise RuntimeError(f'seen_holdout_changes variants {v} head mismatch vs direct table for {seq}')
            for s in NEW_SEEDS:
                ph = ent['variants'][v]['head_per_seed'][str(s)]
                src_ps = by_seed[s]['per_sequence_metrics'][v][seq]['head']
                for key in ('f1', 'auroc', 'precision', 'recall'):
                    if abs(float(ph[key]) - float(src_ps[key])) > 1e-12:
                        raise RuntimeError(f'seen_holdout_changes variants {v} per-seed {s} {key} mismatch for {seq}')

    return {
        'target_05_analysis': target,
        'raw_new_baseline': raw_new,
        'direct_comparison_to_quoted_adapt': direct,
        'seen_holdout_changes': seen_changes,
        'hypothesis': hypothesis,
    }


def verify_seen_changes_consistency(analysis, seed_mean, payloads, adapt_info):
    errors = []
    per_seq = {}
    if not isinstance(analysis, dict) or len(payloads) != 2 or not isinstance(seed_mean, dict) or not (isinstance(adapt_info, dict) and adapt_info.get('ok') is True):
        return {'ok': False, 'errors': ['missing inputs for seen_holdout_changes consistency'], 'per_sequence': {}}
    shc = analysis.get('seen_holdout_changes')
    direct = analysis.get('direct_comparison_to_quoted_adapt') or {}
    raw_new = analysis.get('raw_new_baseline') or {}
    ai = adapt_info.get('info') or {}
    adapt350 = (ai.get('adapt') or {}).get('adapt350') or {}
    adapt150 = (ai.get('adapt') or {}).get('adapt150') or {}
    by_seed = {int(p['seed']): p for p in payloads}

    def close(a, b):
        return isinstance(a, (int, float)) and not isinstance(a, bool) and isinstance(b, (int, float)) and not isinstance(b, bool) and abs(float(a) - float(b)) <= 1e-12

    if not isinstance(shc, dict):
        return {'ok': False, 'errors': ['seen_holdout_changes missing'], 'per_sequence': {}}
    for seq in SEEN_SEQUENCES:
        errs = []
        ent = shc.get(seq) or {}
        drow = (direct.get('seen_table') or {}).get(seq) or {}
        raw_sm = seed_mean[VARIANTS[0]]['per_sequence'][seq]['raw_detector_baseline']
        raw_new_seq = (raw_new.get('per_sequence') or {}).get(seq) or {}
        for key in ('f1', 'auroc'):
            val = (ent.get('new_raw_seed_mean') or {}).get(key)
            if not (close(val, raw_sm.get(key)) and close(val, raw_new_seq.get(key)) and close(val, (drow.get('new_raw_seed_mean') or {}).get(key))):
                errs.append(f'raw {key} not consistent with per-seq raw baseline/direct table')
            for s in NEW_SEEDS:
                for v in VARIANTS:
                    src = by_seed[s]['per_sequence_metrics'][v][seq]['raw_detector_baseline'][key]
                    if not close(val, src):
                        errs.append(f'raw {key} differs from seed {s} variant {v} raw')
            q350 = (ent.get('quoted_adapt350_head_seed_mean') or {}).get(key)
            q150 = (ent.get('quoted_adapt150_head_seed_mean') or {}).get(key)
            if not (close(q350, (drow.get('quoted_adapt350_head_seed_mean') or {}).get(key)) and close(q350, ((adapt350.get('seen_head_seed_mean') or {}).get(seq) or {}).get(key)) and close(q350, QUOTED_ADAPT_BASELINE['variants']['adapt350']['seen_head_seed_mean'][seq][key])):
                errs.append(f'quoted adapt350 {key} not consistent with adapt baseline/direct table')
            if not (close(q150, (drow.get('quoted_adapt150_head_seed_mean') or {}).get(key)) and close(q150, ((adapt150.get('seen_head_seed_mean') or {}).get(seq) or {}).get(key)) and close(q150, QUOTED_ADAPT_BASELINE['variants']['adapt150']['seen_head_seed_mean'][seq][key])):
                errs.append(f'quoted adapt150 {key} not consistent with adapt baseline/direct table')
        vsum = {}
        for v in VARIANTS:
            ve = (ent.get('variants') or {}).get(v) or {}
            hmean = ve.get('head_seed_mean') or {}
            src_head = seed_mean[v]['per_sequence'][seq]['head']
            exp_f1 = sum(float(by_seed[s]['per_sequence_metrics'][v][seq]['head']['f1']) for s in NEW_SEEDS) / 2.0
            exp_auroc = sum(float(by_seed[s]['per_sequence_metrics'][v][seq]['head']['auroc']) for s in NEW_SEEDS) / 2.0
            if not (close(hmean.get('f1'), src_head.get('f1')) and close(hmean.get('auroc'), src_head.get('auroc')) and close(hmean.get('f1'), exp_f1) and close(hmean.get('auroc'), exp_auroc) and close(hmean.get('f1'), (drow.get(v) or {}).get('head_f1')) and close(hmean.get('auroc'), (drow.get(v) or {}).get('head_auroc'))):
                errs.append(f'variants {v} head seed mean not consistent with per-seq seed_mean/payload/direct table')
            for s in NEW_SEEDS:
                ph = (ve.get('head_per_seed') or {}).get(str(s)) or {}
                src_ps = by_seed[s]['per_sequence_metrics'][v][seq]['head']
                for key in ('f1', 'auroc', 'precision', 'recall'):
                    if not close(ph.get(key), src_ps[key]):
                        errs.append(f'variants {v} head_per_seed {s} {key} not from same-seq payload')
            rmean = ve.get('raw_detector_baseline_seed_mean') or {}
            src_raw = seed_mean[v]['per_sequence'][seq]['raw_detector_baseline']
            for key in ('f1', 'auroc', 'precision', 'recall', 'threshold'):
                if not close(rmean.get(key), src_raw.get(key)):
                    errs.append(f'variants {v} raw seed mean {key} not consistent with per-seq seed_mean')
            d = ve.get('delta_head_seed_mean_minus_raw') or {}
            if not (close(d.get('f1'), float(hmean.get('f1', 0)) - float(rmean.get('f1', 0))) and close(d.get('auroc'), float(hmean.get('auroc', 0)) - float(rmean.get('auroc', 0)))):
                errs.append(f'variants {v} delta head-raw mismatch')
            vsum[v] = {'head_seed_mean': hmean, 'raw_detector_baseline_seed_mean': rmean}
        if errs:
            errors.extend([f'{seq}: {e}' for e in errs])
        per_seq[seq] = {
            'new_raw_seed_mean': ent.get('new_raw_seed_mean'),
            'quoted_adapt350_head_seed_mean': ent.get('quoted_adapt350_head_seed_mean'),
            'quoted_adapt150_head_seed_mean': ent.get('quoted_adapt150_head_seed_mean'),
            'variants': vsum,
            'ok': not errs,
        }
    return {'ok': not errors, 'errors': errors[:120], 'per_sequence': per_seq, 'note': 'Every seen sequence in seen_holdout_changes is checked against (i) that sequence raw baseline in seed_mean/raw_new_baseline/direct_comparison and both payloads, (ii) that sequence quoted adapt350/adapt150 head seed mean in the SHA-verified adapt baseline and embedded expected quote, and (iii) that sequence replay2/replay4 head values recomputed from same-sequence per-seed result.json metrics. Cross-sequence copying is detected.'}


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
    if not PREV_ADAPT_AGG.exists():
        checks['reference_aggregate_exists'] = False
        detail['reference_aggregate_exists'] = False
        adapt_info = {'ok': False, 'errors': ['previous adapt aggregate missing'], 'info': None}
    else:
        prev_sha = sha256_file(PREV_ADAPT_AGG)
        checks['reference_aggregate_exists'] = True
        checks['reference_adapt_aggregate_sha_matches_expected'] = prev_sha == PREV_ADAPT_SHA
        detail['reference_adapt_aggregate_sha256'] = prev_sha
        detail['reference_adapt_aggregate_expected_sha256'] = PREV_ADAPT_SHA
        try:
            prev_agg = json.loads(PREV_ADAPT_AGG.read_text(encoding='utf-8'))
            adapt_info = extract_adapt_baseline(prev_agg, prev_sha)
            checks['reference_adapt_baseline_quote_valid'] = bool(adapt_info.get('ok'))
            checks['reference_adapt_baseline_quotes_match_expected'] = bool(adapt_info.get('ok'))
            if not adapt_info.get('ok'):
                detail['reference_errors'] = adapt_info.get('errors', [])
        except Exception as exc:
            adapt_info = {'ok': False, 'errors': [sanitize_text(repr(exc))], 'info': None}
            checks['reference_adapt_baseline_quote_valid'] = False
            checks['reference_adapt_baseline_quotes_match_expected'] = False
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
    return checks, detail, adapt_info, queue_state


def dry_run():
    log(f'dry-run start wave={WAVE} owner={OWNER} tasks={list(TASKS)}')
    checks, detail, adapt_info, queue_state = validate_preconditions(include_private=True)
    dry = {'mode': 'dry_run', 'wave': WAVE, 'owner': OWNER, 'group': GROUP, 'tasks': TASKS, 'artifact_root': ARTIFACT_REL, 'checks': checks, 'detail': detail, 'reference_check': adapt_info, 'queue': queue_state, 'dry_run_ok': bool(checks and all(checks.values()))}
    print(json.dumps(sanitize_obj(dry), ensure_ascii=False, indent=2), flush=True)
    if not dry['dry_run_ok']:
        raise SystemExit('dry-run validation failed: ' + ','.join(k for k, v in checks.items() if not v))


def load_saved_run_entry(tid, m):
    seed = int(m['seed'])
    local = ARTIFACT_ROOT / tid
    result_path = local / 'result.json'
    runner_path = local / 'runner_result.json'
    runner_result = {}
    if runner_path.exists():
        try:
            runner_result = json.loads(runner_path.read_text(encoding='utf-8'))
        except Exception as exc:
            runner_result = {'error': sanitize_text(repr(exc))}
    entry = {'task_id': tid, 'resource': m['resource'], 'seed': seed, 'returncode': runner_result.get('returncode'), 'runner_result': runner_result}
    if not result_path.exists():
        entry['error'] = 'result.json missing'
        return entry, None
    try:
        payload = json.loads(result_path.read_text(encoding='utf-8'))
        ckpts = {}
        x = runner_result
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
                'sample_weighting': payload.get('variants_detail', {}).get(v, {}).get('checkpoint', {}).get('sample_weighting'),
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
            'sample_weights': payload.get('training', {}).get('sample_weights'),
            'weighted_rows_summary': payload.get('training', {}).get('weighted_rows_summary'),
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
        return entry, None
    return entry, payload


def rebuild_from_saved_results():
    started_rebuild = time.perf_counter()
    log(f'rebuild-from-results start wave={WAVE} owner={OWNER} artifact_root={ARTIFACT_REL}')
    old_path = ARTIFACT_ROOT / 'aggregate.json'
    if not old_path.exists():
        raise SystemExit('rebuild refused: previous aggregate.json missing')
    old_sha = sha256_file(old_path)
    old_agg = json.loads(old_path.read_text(encoding='utf-8'))
    checks_now, detail_now, adapt_info, queue_state_now = validate_preconditions(include_private=True)
    if not adapt_info.get('ok'):
        raise SystemExit('rebuild refused: adapt baseline validation failed: ' + json.dumps(adapt_info.get('errors', []), ensure_ascii=False))
    if not checks_now.get('training_script_syntax_ok'):
        raise SystemExit('rebuild refused: training script syntax check failed')
    safe_precondition = {k: bool(v) for k, v in checks_now.items()}
    runs = []
    payloads = []
    verifications = {}
    result_shas = {}
    runner_shas = {}
    for tid, m in TASKS.items():
        local = ARTIFACT_ROOT / tid
        entry, payload = load_saved_run_entry(tid, m)
        runs.append(entry)
        if payload is not None:
            payloads.append(payload)
        rp = local / 'result.json'
        rr = local / 'runner_result.json'
        result_shas[tid] = sha256_file(rp) if rp.exists() else None
        runner_shas[tid] = sha256_file(rr) if rr.exists() else None
        verification = verify_local_result(local, int(m['seed'])) if payload is not None else {'ok': False, 'errors': ['missing result.json']}
        verifications[tid] = {'ok': bool(verification.get('ok')), 'errors': verification.get('errors', [])}
    old_cps = {(c.get('seed'), c.get('task_id'), c.get('variant')): c for c in (old_agg.get('checkpoints') or [])}
    cp_compare = []
    cp_unchanged = True
    for tid, m in TASKS.items():
        for v in VARIANTS:
            fp = ARTIFACT_ROOT / tid / ('result_' + v + '.pt')
            sha = sha256_file(fp) if fp.exists() else None
            b = int(fp.stat().st_size) if fp.exists() else None
            old = old_cps.get((int(m['seed']), tid, v), {})
            same = bool(sha and sha == old.get('sha256') and b == old.get('bytes'))
            cp_unchanged = cp_unchanged and same
            cp_compare.append({'task_id': tid, 'seed': int(m['seed']), 'variant': v, 'relative_path': f'{ARTIFACT_REL}/{tid}/result_{v}.pt', 'bytes': b, 'sha256': sha, 'unchanged_vs_previous_aggregate': bool(same)})
    live_remote = [remote_final_tmp_check(r) for r in dict.fromkeys(m['resource'] for m in TASKS.values())]
    qst_now = QueueStore(QUEUE).status()
    now_tasks = [t for t in qst_now['plan']['tasks'] if t['id'] in TASKS]
    rebuild_meta = {
        'mode': 'rebuilt_from_saved_two_result_json_without_gpu',
        'reason': 'Fix seen_holdout_changes per-sequence raw/quoted rows that previously copied MOT17-10 values into every seen sequence; add hard assertions and a per-sequence consistency verifier.',
        'rebuilt_from_aggregate_sha256': old_sha,
        'rebuilt_from_aggregate_relative_path': f'{ARTIFACT_REL}/aggregate.json',
        'source_result_json_sha256': result_shas,
        'source_runner_result_json_sha256': runner_shas,
        'source_checkpoints': cp_compare,
        'checkpoints_revalidated_unchanged': bool(cp_unchanged),
        'saved_result_verification': verifications,
        'precondition_checks_current': safe_precondition,
        'current_queue': {
            'digest': qst_now.get('digest'),
            'revision': qst_now['plan'].get('revision'),
            'lease_count': len(qst_now.get('leases', [])),
            'leases_empty': len(qst_now.get('leases', [])) == 0,
            'leases': [{'task_id': l.get('task_id'), 'owner': l.get('owner'), 'resource_id': l.get('resource_id')} for l in qst_now.get('leases', [])],
            'leases_held_by_this_owner': sum(1 for l in qst_now.get('leases', []) if l.get('owner') == OWNER),
            'leases_held_by_other_agents': sum(1 for l in qst_now.get('leases', []) if l.get('owner') != OWNER),
            'our_tasks': [{'id': t['id'], 'state': t.get('state')} for t in now_tasks],
        },
        'current_queue_leases_empty': len(qst_now.get('leases', [])) == 0,
        'current_queue_clear_of_our_owner': all(l.get('owner') != OWNER for l in qst_now.get('leases', [])),
        'current_remote_tmp_final_cleanup': live_remote,
        'current_remote_tmp_base_absent': bool(live_remote and all(x.get('base_absent') is True for x in live_remote)),
        'note': 'Rebuilt locally from the two saved result.json/runner_result.json/checkpoint files without claiming any GPU or queue task. Original run-time queue, remote-cleanup, precondition-check and timing evidence are preserved in the aggregate; current_queue/current_remote_tmp_final_cleanup record rebuild-time observations. At rebuild time other agents may hold leases on shared GPUHubs; leases_held_by_this_owner is 0.',
        'rebuilt_at_unix': float(time.time()),
        'rebuild_pre_aggregation_wall_seconds': float(time.perf_counter() - started_rebuild),
    }
    if not (all(v['ok'] for v in verifications.values()) and cp_unchanged and len(payloads) == len(TASKS)):
        raise SystemExit('rebuild refused: saved artifacts failed verification: ' + json.dumps({'verifications': verifications, 'checkpoints_unchanged': cp_unchanged, 'payload_count': len(payloads)}, ensure_ascii=False))
    preserved = {
        'queue': old_agg.get('queue'),
        'remote_tmp_final_cleanup': old_agg.get('remote_tmp_final_cleanup'),
        'timing': old_agg.get('timing'),
        'precondition_checks': (old_agg.get('config') or {}).get('precondition_checks'),
    }
    finalize_wave(runs, payloads, checks_now, adapt_info, old_agg.get('initial_queue') or {}, 0.0, 0.0, rebuild_meta=rebuild_meta, preserved=preserved)


def finalize_wave(runs, payloads, checks_pre, adapt_info, initial_queue, started, started_unix, rebuild_meta=None, preserved=None):
    evidence = build_evidence_verification(payloads, runs)
    embedded_quote = verify_embedded_quotes(payloads, adapt_info) if len(payloads) == 2 else {'ok': False, 'errors': ['expected 2 payloads']}
    raw_consistency = verify_raw_consistency(payloads, adapt_info) if len(payloads) == 2 else {'ok': False, 'errors': ['expected 2 payloads'], 'adapt_raw_baseline_match': False}
    seed_mean = aggregate_two_seed(payloads)
    hypothesis = build_hypothesis(payloads, seed_mean, adapt_info)
    gate = build_gate(payloads, seed_mean, evidence, hypothesis)
    try:
        analysis = build_analysis(seed_mean, payloads, adapt_info, hypothesis, runs, evidence)
    except Exception as exc:
        log('analysis failed: ' + sanitize_text(repr(exc)))
        analysis = None
    if isinstance(hypothesis, dict) and isinstance(hypothesis.get('per_variant'), dict):
        for v in VARIANTS:
            hv = hypothesis['per_variant'].get(v)
            if not isinstance(hv, dict):
                continue
            gv = (gate.get('per_variant') or {}).get(v, {})
            hv['gate_status'] = gv.get('status')
            hv['gate_admission_label'] = gv.get('admission_label')
            hv['gate_failed_checks'] = gv.get('failed_checks')
            hv['final_admission_note'] = 'hypothesis_supported is separate from the gate and does not override the gate admission label; final admission label is ' + str(gv.get('admission_label'))
            hs = (hypothesis.get('summary') or {}).get(v)
            if isinstance(hs, dict):
                hs['gate_status'] = gv.get('status')
                hs['gate_admission_label'] = gv.get('admission_label')
                hs['gate_failed_checks'] = gv.get('failed_checks')
    seen_changes_consistency = verify_seen_changes_consistency(analysis, seed_mean, payloads, adapt_info)
    if rebuild_meta is not None and isinstance(preserved, dict):
        remote_final = preserved.get('remote_tmp_final_cleanup') or []
        remote_final_ok = bool(remote_final and all(x.get('base_absent') is True for x in remote_final))
        queue_info = preserved.get('queue') or {}
        our_leases = queue_info.get('our_leases') or []
    else:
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
        and adapt_info.get('ok') is True and embedded_quote.get('ok') is True
        and raw_consistency.get('ok') is True and raw_consistency.get('adapt_raw_baseline_match') is True
        and seen_changes_consistency.get('ok') is True
        and isinstance(hypothesis, dict) and len(hypothesis.get('per_variant', {})) == len(VARIANTS)
        and isinstance(gate, dict) and len(gate.get('per_variant', {})) == len(VARIANTS)
        and remote_final_ok and queue_info['leases_empty'] and queue_info['leases_clear_of_owner'] and queue_info['our_tasks_all_terminal']
    )
    protocol_evidence = None
    replay_cmp = None
    if len(payloads) == 2:
        p0 = payloads[0]
        protocol_evidence = {
            'splits': {
                'seen_splits_unchanged': {seq: {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')} for seq in SEEN_SEQUENCES},
                'target_05_train': list(TARGET_TRAIN),
                'target_05_calib': list(TARGET_CALIB),
                'target_05_holdout': list(TARGET_HOLDOUT),
                'target_05_holdout_frame_count': 337,
                'per_variant_frames': {v: {seq: {k: p0['splits']['per_variant'][v]['per_sequence'][seq][k] for k in ('train', 'calib', 'holdout')} for seq in SEQUENCES} for v in VARIANTS},
                'identical_across_variants': True,
                'holdout_never_used_for_training_or_selection': True,
            },
            'normalization': 'fixed1920 (1920x1080 constants for every sequence; 7 features: confidence,x_norm,y_norm,w_norm,h_norm,area_norm,aspect)',
            'features': list(FEATURE_NAMES),
            'architecture': {v: p0['architecture'][v] for v in VARIANTS},
            'training': {
                'loss_name': LOSS_NAME,
                'weighted_bce_formula': WEIGHTED_BCE_FORMULA,
                'pos_weight_definition': POS_WEIGHT_DEFINITION,
                'sample_weight_assignment': SAMPLE_WEIGHT_ASSIGNMENT,
                'sample_weight_normalization': SAMPLE_WEIGHT_NORMALIZATION,
                'sample_weights_by_variant': {v: {'seen_sequence_weight': SEEN_WEIGHTS[v], 'target_05_weight': TARGET_WEIGHT} for v in VARIANTS},
                'optimizer': 'AdamW(lr=0.01, weight_decay=1e-4)',
                'epochs': 80,
                'batch_size': 512,
                'seeds': list(NEW_SEEDS),
                'seed_reset_protocol': 'random.seed + numpy.random.seed + torch.manual_seed (+ torch.cuda.manual_seed_all) reset to the seed before constructing each variant model; per-variant seed reset; both variants trained in the same process sequentially',
                'variants_identical_except': ['seen_sequence_replay_weight'],
                'no_dropout_or_other_regularization': True,
                'training_data': '4 seen train + 05 train [1,350] (identical for both variants)',
            },
            'calibration': {
                'temperature': 'NLL of sigmoid(logits/temperature) on merged 5-seq calib; grid [0.5,3.0] 101 points; ties -> closer to 1.0',
                'head_threshold': 'maximize unweighted mean of 5 per-seq calib F1 on grid [0.05,1.0] step 0.01; ties -> higher macro precision, then higher macro recall, then lower threshold',
                'raw_threshold': 'same 5-seq macro-F1 rule on raw detector confidence',
                'calib_sequences': list(CALIB_SEQUENCES),
                'calib_ranges': {seq: list(p0['splits']['per_variant']['replay2']['per_sequence'][seq]['calib']) for seq in CALIB_SEQUENCES},
                'holdout_used_for_selection': False,
                'pooled_f1_control_secondary_only': True,
            },
            'evaluation': {
                'holdout_frames': {seq: list(p0['splits']['per_variant']['replay2']['per_sequence'][seq]['holdout']) for seq in SEQUENCES},
                'target_05_holdout_frames': list(TARGET_HOLDOUT),
                'target_05_holdout_frame_count': 337,
                'iou_threshold': 0.5,
                'gt_filter': 'class==1 and mark==1',
                'assignment': 'single-frame confidence-greedy one-to-one GT matching; duplicates/unmatched detections labeled 0 (FP)',
                'raw_new_baseline': {
                    'raw_threshold': raw_consistency.get('new_raw_threshold_recomputed'),
                    'adapt_raw_baseline_match': raw_consistency.get('adapt_raw_baseline_match'),
                    'target_05_new_raw': raw_consistency.get('target_05_new_raw'),
                    'target_05_adapt_raw_expected': raw_consistency.get('target_05_adapt_raw_expected'),
                },
            },
            'gate_definition': {
                'a': '05 holdout seed-mean head F1 >= raw F1 (tolerance 1e-12)',
                'b': '05 holdout seed-mean head AUROC >= raw AUROC (tolerance 1e-12)',
                'c': 'seen 02/04/09/10 seed-mean head F1 >= raw F1 each (tolerance 1e-12)',
                'd': 'seen 02/04/09/10 seed-mean head AUROC > raw AUROC each (strict)',
                'e': 'head threshold two-seed range <= 0.05 (tolerance 1e-12)',
                'admission': 'advisory-candidate only if integrity precondition and a-e all pass; otherwise diagnostic; adapt-wave-style per-seed a/b additionally recorded; hypothesis (v) separately requires per-seed 05 F1 >= raw',
            },
            'hypothesis_definition': {
                'name': 'adapt350_forgetting_mitigated',
                'i': '05 holdout seed-mean head AUROC >= quoted adapt350 0.8918087121212122 (same frames / protocol-aligned apart from seen weighting; SHA-verified quote)',
                'ii': 'seen MOT17-10 seed-mean head F1 >= new raw 0.883756345177665',
                'iii': 'head threshold two-seed range <= 0.05',
                'iv': 'all seen sequences F1 seed-mean >= raw and AUROC seed-mean > raw',
                'v': '05 holdout each seed head F1 >= raw F1',
                'decision': 'all pass -> hypothesis_supported; otherwise hypothesis_not_supported; separate from gate admission',
            },
            'quoted_adapt_baseline': {
                'path': PREV_ADAPT_REL,
                'sha256': PREV_ADAPT_SHA,
                'match': bool(adapt_info.get('ok')),
                'seeds': list(ADAPT_SEEDS),
                'protocol_alignment': 'adapt350 protocol-aligned except seen sample weight; adapt150 historical context only',
            },
            'training_statistics_per_run': [
                {
                    'seed': e.get('run_seed'), 'task_id': e.get('task_id'), 'resource': e.get('resource'), 'variant': v,
                    'seen_sequence_weight': SEEN_WEIGHTS[v], 'target_05_weight': TARGET_WEIGHT,
                    'positive_weight': (e.get('training', {}) or {}).get('positive_weight', {}).get(v),
                    'train_positive_proposals': (e.get('training', {}) or {}).get('train_positive_proposals', {}).get(v),
                    'train_negative_proposals': (e.get('training', {}) or {}).get('train_negative_proposals', {}).get(v),
                    'seen_weighted_rows': ((e.get('training', {}) or {}).get('weighted_rows_summary', {}).get(v, {}) or {}).get('seen_train_rows'),
                    'target_05_weighted_rows': ((e.get('training', {}) or {}).get('weighted_rows_summary', {}).get(v, {}) or {}).get('target_05_train_rows'),
                    'train_rows': ((e.get('training', {}) or {}).get('weighted_rows_summary', {}).get(v, {}) or {}).get('train_rows'),
                    'weight_sum': ((e.get('training', {}) or {}).get('weighted_rows_summary', {}).get(v, {}) or {}).get('weight_sum'),
                    'weighted_positive_mass': ((e.get('training', {}) or {}).get('weighted_rows_summary', {}).get(v, {}) or {}).get('weighted_positive_mass'),
                    'weighted_negative_mass': ((e.get('training', {}) or {}).get('weighted_rows_summary', {}).get(v, {}) or {}).get('weighted_negative_mass'),
                    'unique_weights': ((e.get('training', {}) or {}).get('per_variant', {}).get(v, {}) or {}).get('sample_weighting', {}).get('unique_weights'),
                    'train_loss_first_epoch': ((e.get('training', {}) or {}).get('per_variant', {}).get(v, {}) or {}).get('train_loss_first_epoch'),
                    'train_loss_final_epoch': ((e.get('training', {}) or {}).get('per_variant', {}).get(v, {}) or {}).get('train_loss_final_epoch'),
                    'weight_sum_check': 'seen_rows * seen_weight + target_rows * 1.0',
                    'checkpoint_bytes': ((e.get('checkpoints', {}) or {}).get(v, {}) or {}).get('bytes'),
                    'checkpoint_sha256': ((e.get('checkpoints', {}) or {}).get(v, {}) or {}).get('sha256'),
                } for e in runs for v in VARIANTS
            ],
        }
        def _intra(v):
            sm = seed_mean[v]
            t = sm['per_sequence'][TARGET_SEQUENCE]
            return {
                'target_05_head_f1': float(t['head']['f1']),
                'target_05_head_auroc': float(t['head']['auroc']),
                'threshold_mean': float(sm['thresholds']['threshold']['mean']),
                'threshold_range': float(sm['thresholds']['threshold']['range']),
                'temperature_mean': float(sm['thresholds']['temperature']['mean']),
                'temperature_range': float(sm['thresholds']['temperature']['range']),
            }
        r2s = _intra('replay2'); r4s = _intra('replay4')
        replay_cmp = {
            'note': 'replay4 vs replay2 descriptive delta on identical splits/holdout; single fixed split, 2 seeds; not a statistical test.',
            'replay2': r2s,
            'replay4': r4s,
            'delta_replay4_minus_replay2': {k: float(r4s[k] - r2s[k]) for k in r2s},
            'seen_head_delta_replay4_minus_replay2': {seq: {
                'f1': float(seed_mean['replay4']['per_sequence'][seq]['head']['f1'] - seed_mean['replay2']['per_sequence'][seq]['head']['f1']),
                'auroc': float(seed_mean['replay4']['per_sequence'][seq]['head']['auroc'] - seed_mean['replay2']['per_sequence'][seq]['head']['auroc']),
            } for seq in SEEN_SEQUENCES},
            'raw_baseline_identical': True,
        }
    checklist = [
        {'item': 'previous_adapt_aggregate_sha256_verified', 'ok': bool(adapt_info.get('ok') and (adapt_info.get('info') or {}).get('source_artifact', {}).get('match')), 'detail': (adapt_info.get('info') or {}).get('source_artifact')},
        {'item': 'training_script_syntax_ok_and_uploaded_sha_match', 'ok': bool(checks_pre.get('training_script_syntax_ok') and all(x['upload_plan']['sha_match'] for x in evidence['per_run'])), 'detail': 'upload_plan sha_match per run' if evidence['per_run'] else None},
        {'item': 'both_runs_returncode_zero', 'ok': bool(evidence.get('all_runs_returncode_zero')), 'detail': {x['task_id']: x['returncode'] for x in evidence.get('per_run', [])}},
        {'item': 'both_seeds_x_both_variants_artifacts_remote_local_sha_match', 'ok': bool(evidence.get('all_remote_local_sha_match')), 'detail': 'result.json and both checkpoints per run'},
        {'item': 'both_seeds_x_both_variants_checkpoint_local_json_detail_bytes_match', 'ok': bool(evidence.get('all_checkpoint_bytes_local_json_detail_match')), 'detail': 'recorded bytes and sha256 agree'},
        {'item': 'splits_identical_to_adapt350_seen_unchanged_05_1_350_calib_351_500_holdout_501_837', 'ok': bool(len(payloads) == 2 and all(p.get('protocol', {}).get('seen_splits_unchanged') == {seq: {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')} for seq in SEEN_SEQUENCES} and p.get('protocol', {}).get('target_common_calib') == TARGET_CALIB and p.get('protocol', {}).get('target_common_holdout') == TARGET_HOLDOUT and all(p.get('splits', {}).get('per_variant', {}).get(v, {}).get('per_sequence', {}).get(TARGET_SEQUENCE, {}).get(k) == rng for v in VARIANTS for k, rng in (('train', TARGET_TRAIN), ('calib', TARGET_CALIB), ('holdout', TARGET_HOLDOUT))) for p in payloads)), 'detail': 'seen 02/04/09/10 unchanged; 05 train [1,350], calib [351,500], holdout [501,837] (337 frames) for both replay2/replay4'},
        {'item': 'sample_weighting_protocol_replay2_seen2_target1_replay4_seen4_target1_formula_normalized', 'ok': bool(len(payloads) == 2 and all(p.get('protocol', {}).get('weighted_bce_formula') == WEIGHTED_BCE_FORMULA and p.get('protocol', {}).get('pos_weight_definition') == POS_WEIGHT_DEFINITION and p.get('protocol', {}).get('sample_weight_assignment') == SAMPLE_WEIGHT_ASSIGNMENT and p.get('protocol', {}).get('sample_weight_normalization') == SAMPLE_WEIGHT_NORMALIZATION and p.get('training', {}).get('sample_weights') == {v: {'seen_sequence_weight': SEEN_WEIGHTS[v], 'target_05_weight': TARGET_WEIGHT} for v in VARIANTS} and p.get('training', {}).get('variants_identical_except') == ['seen_sequence_replay_weight'] and p.get('training', {}).get('optimizer') == 'AdamW(lr=0.01, weight_decay=0.0001)' and p.get('training', {}).get('epochs') == 80 and p.get('training', {}).get('batch_size') == 512 and p.get('training', {}).get('feature_names') == FEATURE_NAMES for p in payloads)), 'detail': 'per-example BCEWithLogits reduction=none; loss_batch = sum(w_i*per_example_i)/sum(w_i); pos_weight=train_neg/train_pos from merged train labels; architecture/optimizer/epochs/batch unchanged'},
        {'item': 'holdout_never_used_for_temperature_threshold_or_model_selection', 'ok': bool(len(payloads) == 2 and all(p.get('protocol', {}).get('holdout_used_for_temperature_threshold_model_selection') is False and all(p.get('calibration_selection', {}).get(v, {}).get('holdout_used_for_selection') is False for v in VARIANTS) for p in payloads)), 'detail': 'flags false in all payloads'},
        {'item': 'five_sequence_macro_f1_head_and_raw_thresholds_and_nll_temperature', 'ok': bool(len(payloads) == 2 and all(p.get('threshold_rule', {}).get('name') == THRESHOLD_RULE and all(p.get('calibration_selection', {}).get(v, {}).get('calib_sequences') == CALIB_SEQUENCES for v in VARIANTS) and all(set(p.get('calibration_selection', {}).get(v, {}).get('head_threshold', {}).get('macro_calib', {}).get('per_sequence', {}).keys()) == set(CALIB_SEQUENCES) for v in VARIANTS) for p in payloads)), 'detail': 'merged calib includes 4 seen + 05 [351,500]; NLL temperature; macro-F1 thresholds'},
        {'item': 'new_raw_baseline_recomputed_and_exactly_matches_adapt_wave_on_same_05_501_837', 'ok': bool(raw_consistency.get('ok') is True and raw_consistency.get('adapt_raw_baseline_match') is True), 'detail': raw_consistency},
        {'item': 'seen_holdout_changes_per_sequence_raw_quoted_and_variant_head_match_sources', 'ok': bool(seen_changes_consistency.get('ok') is True), 'detail': seen_changes_consistency},
        {'item': 'gate_checks_a_to_e_evaluated_for_both_variants_and_both_seeds', 'ok': bool(len(gate.get('per_variant', {})) == len(VARIANTS) and all(len(gate['per_variant'][v]['checks']) == 5 and len(gate['per_variant'][v]['per_seed_checks']) == 2 for v in VARIANTS)), 'detail': {'replay2': gate['summary'].get('replay2'), 'replay4': gate['summary'].get('replay4')}},
        {'item': 'predeclared_adapt350_forgetting_mitigated_hypothesis_evaluated_both_variants', 'ok': bool(isinstance(hypothesis, dict) and len(hypothesis.get('per_variant', {})) == len(VARIANTS) and all(len(hypothesis['per_variant'][v]['checks']) == 5 for v in VARIANTS)), 'detail': hypothesis.get('summary') if isinstance(hypothesis, dict) else None},
        {'item': 'quoted_adapt350_adapt150_present_with_sha_and_match_verified_aggregate', 'ok': bool(embedded_quote.get('ok') is True and adapt_info.get('ok') is True), 'detail': 'sha256 ' + PREV_ADAPT_SHA},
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
                'sha256': c.get('sha256'), 'json_sha256': c.get('json_sha256'), 'detail_sha256': c.get('detail_sha256'), 'remote_sha256': c.get('remote_sha256'),
                'sample_weighting': c.get('sample_weighting'), 'match': c.get('match'),
            })
    limitations = [
        'Target-domain adaptation + seen replay weighting wave: 05 train [1,350] and 05 calib [351,500] are used; only 05 holdout [501,837] (337 frames) is untouched by training/selection. Quotes adapt150/adapt350 from the previous SHA-verified aggregate; not recomputed here. adapt350 is protocol-aligned apart from seen-sequence sample weighting; adapt150 differed in target train budget [1,150] and is historical context only.',
        'Sample weights apply only to per-example BCE: per_example_i = BCEWithLogits(logits_i, labels_i, pos_weight, reduction=none); loss_batch = sum_{i in batch}(w_i * per_example_i) / sum_{i in batch}(w_i). Seen-sequence weights are 2.0 (replay2) / 4.0 (replay4); target 05 weight is 1.0 in both; pos_weight is still train_neg/train_pos from the merged unweighted training labels; no dropout or other optimizer/regularization/epoch change.',
        'Single fixed temporal split, two seeds (439/440), one run per variant/seed; seed mean/range is descriptive only; no bootstrap, repeated-split uncertainty, or statistical significance test; single-run timing/latency is not a benchmark.',
        'Proposal matching is single-frame IoU>=0.5 confidence-greedy one-to-one GT assignment (class==1 and mark==1); duplicate/unmatched detections are FP; no tracking, association, temporal smoothing, or identity metrics; MOT17-09 has very few negative proposals so AUROC is high variance.',
        '05 resolution 640x480 under fixed1920 constants shifts geometry features; no native-resolution branch is trained; results apply only to MOT17 FRCNN proposal classification in this protocol.',
        'Front/back half robustness for 05 holdout is descriptive only (front [501,669], back [670,837], same thresholds/temperature reused, no reselection); halves are not independent test sets and do not enter the gate.',
        'Threshold/temperature grids are discrete and macro-F1 weights the 5 calib sequences equally; tie-breaks follow original rule. The gate is post-hoc descriptive; even advisory-candidate is advisory-only/effect-free and not a release, deployment, or execution authorization.',
        'The predeclared adapt350_forgetting_mitigated hypothesis is separate from the gate: if it passes but gate-b fails, the admission label remains diagnostic while forgetting mitigation is described as holding descriptively. Quoted adapt350 .8918087121212122 is SHA-verified on the same [501,837] frames; adapt150 is a different target train budget.',
        'Gate checks (a)/(b) use 05 seed means as assigned; the adapt-wave-style per-seed a/b formulation is additionally recorded (not used to change the primary label), and hypothesis (v) separately requires per-seed 05 F1 >= raw.',
        'Raw detector baseline uses raw detector confidence with the 5-sequence macro-F1 threshold selected on merged calib including 05 calib [351,500]; it was recomputed in this wave and verified identical to the adapt-wave raw baseline on the same 05 [501,837] scope; it is a per-proposal confidence baseline, not a tracking baseline.',
        'Raw frames, GT annotations, and det.txt were uploaded only to remote GPUHub /tmp directories for this wave and deleted afterward; only hashes, counts, metrics, and relative artifact paths are recorded; no GitHub publishing is performed.',
        'Checkpoint sizes are reported actual bytes for each variant/seed; expected near prior 14,773B but actual may differ because schema/variant strings and sample-weighting metadata differ; checkpoint format keeps the same state_dict and adds sample_weighting metadata only.',
    ]
    config_precondition_checks = checks_pre
    if rebuild_meta is not None and isinstance(preserved, dict) and isinstance(preserved.get('precondition_checks'), dict):
        config_precondition_checks = preserved.get('precondition_checks')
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
            'splits': {
                'per_variant': {v: expected_variant_splits(v) for v in VARIANTS},
                'seen_splits_unchanged': {seq: SEEN_SPLITS[seq] for seq in SEEN_SEQUENCES},
                'target_common_train': TARGET_TRAIN,
                'target_common_calib': TARGET_CALIB,
                'target_common_holdout': TARGET_HOLDOUT,
                'target_holdout_frame_count': 337,
                'note': 'Splits identical to adapt350 for both replay variants: seen 02/04/09/10 train/calib/holdout unchanged; 05 train [1,350], calib [351,500], holdout [501,837] (337 frames). Only sample weights differ across replay2/replay4.',
            },
            'normalization': {'variant': 'fixed1920', 'policy': 'fixed 1920x1080 constants for every sequence; area=(w*h)/(1920*1080); aspect=w/h'},
            'variants': {v: {'architecture': expected_arch(v), 'threshold_rule': THRESHOLD_RULE, 'target_train': list(TARGET_TRAIN), 'seen_sequence_weight': SEEN_WEIGHTS[v], 'target_05_weight': TARGET_WEIGHT, 'loss_name': LOSS_NAME} for v in VARIANTS},
            'training': {
                'loss': LOSS_NAME,
                'weighted_bce_formula': WEIGHTED_BCE_FORMULA,
                'pos_weight_definition': POS_WEIGHT_DEFINITION,
                'sample_weight_assignment': SAMPLE_WEIGHT_ASSIGNMENT,
                'sample_weight_normalization': SAMPLE_WEIGHT_NORMALIZATION,
                'optimizer': 'AdamW(lr=0.01, weight_decay=1e-4)',
                'epochs': 80,
                'batch_size': 512,
                'new_seeds': NEW_SEEDS,
                'large': 'MLP 7->64->32->1 (GELU), 2625 params',
                'variants_identical_except': ['seen_sequence_replay_weight'],
                'per_variant_seed_reset': True,
                'no_dropout_or_other_regularization': True,
            },
            'calibration_protocol': {
                'temperature': 'NLL grid [0.5,3.0] on merged 5-sequence calib (4 seen + 05 [351,500]); ties -> closer to 1.0',
                'head_threshold': 'macro F1 = unweighted mean of 5 per-sequence calib F1 values; grid [0.05,1.0,0.01]; ties -> higher macro precision, then higher macro recall, then lower threshold',
                'raw_threshold': 'same 5-sequence macro-F1 rule on raw detector confidence',
                'pooled_f1_control': 'recorded and evaluated as secondary control only',
                'holdout_used_for_selection': False,
            },
            'gate_protocol': {
                'a': '05 holdout seed-mean head F1 >= raw',
                'b': '05 holdout seed-mean head AUROC >= raw',
                'c': 'seen 02/04/09/10 seed-mean head F1 >= raw each',
                'd': 'seen 02/04/09/10 seed-mean head AUROC > raw each',
                'e': 'head threshold two-seed range <= 0.05',
                'admission': 'advisory-candidate only if integrity precondition and a-e all pass, else diagnostic',
                'adapt_wave_style_per_seed_formulation': 'recorded additionally for comparability; does not alter primary checks',
            },
            'hypothesis_protocol': {
                'name': 'adapt350_forgetting_mitigated',
                'checks': ['i: 05 seed-mean AUROC >= quoted adapt350 .8918087121212122', 'ii: seen10 seed-mean F1 >= raw .883756345177665', 'iii: head threshold two-seed range <= .05', 'iv: all seen seed-mean F1 >= raw and AUROC > raw', 'v: each seed 05 F1 >= raw'],
                'decision': 'all pass -> hypothesis_supported; separate from gate admission; hypothesis_supported does not override diagnostic gate label',
            },
            'precondition_checks': config_precondition_checks,
            'reference_check': adapt_info,
        },
        'initial_queue': initial_queue,
        'runs': runs,
        'seed_mean': seed_mean,
        'quoted_adapt_baseline': {
            'info': adapt_info.get('info'),
            'ok': adapt_info.get('ok'),
            'errors': adapt_info.get('errors', []),
            'sha_verification': {
                'path': PREV_ADAPT_REL,
                'sha256': sha256_file(PREV_ADAPT_AGG) if PREV_ADAPT_AGG.exists() else None,
                'expected_sha256': PREV_ADAPT_SHA,
                'match': bool(PREV_ADAPT_AGG.exists() and sha256_file(PREV_ADAPT_AGG) == PREV_ADAPT_SHA),
            },
            'frame_scope_caveat': QUOTED_ADAPT_BASELINE['frame_scope_caveat'],
        },
        'embedded_quote_consistency': embedded_quote,
        'raw_baseline_consistency': raw_consistency,
        'target_05_analysis': analysis.get('target_05_analysis') if analysis else None,
        'direct_comparison_to_quoted_adapt': analysis.get('direct_comparison_to_quoted_adapt') if analysis else None,
        'seen_holdout_changes': analysis.get('seen_holdout_changes') if analysis else None,
        'seen_holdout_changes_consistency': seen_changes_consistency,
        'raw_new_baseline': analysis.get('raw_new_baseline') if analysis else None,
        'replay_variant_comparison': replay_cmp,
        'hypothesis': hypothesis,
        'gate': gate,
        'protocol_evidence': protocol_evidence,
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
        'limitations': limitations,
        'timing': (dict(preserved.get('timing') or {}) if (rebuild_meta is not None and isinstance(preserved, dict) and preserved.get('timing')) else {'wall_seconds_total': float(time.perf_counter() - started), 'started_unix': float(started_unix), 'finished_unix': float(time.time())}),
    }
    if rebuild_meta is not None:
        agg['rebuild'] = rebuild_meta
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
        'runs': [{'task_id': e['task_id'], 'seed': e.get('run_seed', e['seed']), 'resource': e['resource'], 'returncode': e.get('returncode'), 'sample_weights': e.get('sample_weights'), 'checkpoints': e.get('checkpoints'), 'temperature': e.get('temperature'), 'threshold': e.get('threshold'), 'raw_threshold': e.get('raw_threshold')} for e in runs],
        'gate': gate.get('summary'),
        'gate_detail': gate.get('per_variant'),
        'hypothesis': hypothesis.get('summary') if isinstance(hypothesis, dict) else None,
        'hypothesis_detail': hypothesis.get('per_variant') if isinstance(hypothesis, dict) else None,
        'checkpoints': new_checkpoints,
        'evidence_verification': {k: v for k, v in evidence.items() if k != 'per_run'},
        'raw_baseline_consistency': raw_consistency,
        'queue': {'digest': queue_info['digest'], 'revision': queue_info['revision'], 'lease_count': queue_info['lease_count'], 'leases_empty': queue_info['leases_empty'], 'our_leases': len(our_leases), 'leases_clear_of_owner': queue_info['leases_clear_of_owner'], 'our_tasks': queue_info['our_tasks']},
        'remote_tmp_final_cleanup': remote_final,
        'reference_check': {'ok': adapt_info.get('ok'), 'errors': adapt_info.get('errors', []), 'sha256': (adapt_info.get('info') or {}).get('source_artifact', {}).get('sha256')},
        'checklist': checklist,
        'target_05_analysis': analysis.get('target_05_analysis') if analysis else None,
        'direct_comparison_to_quoted_adapt': analysis.get('direct_comparison_to_quoted_adapt') if analysis else None,
        'replay_variant_comparison': replay_cmp,
        'local_absolute_path_scan': agg['local_absolute_path_scan'],
        'seen_holdout_changes_consistency': {k: v for k, v in seen_changes_consistency.items() if k != 'per_sequence'},
        'seen_holdout_changes': analysis.get('seen_holdout_changes') if analysis else None,
        'timing': agg['timing'],
    }
    print(json.dumps(sanitize_obj(summary), ensure_ascii=False, indent=2), flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--dry-run', action='store_true')
    ap.add_argument('--rebuild-from-results', action='store_true')
    args = ap.parse_args()
    if args.dry_run:
        dry_run()
        return
    if args.rebuild_from_results:
        rebuild_from_saved_results()
        return
    started = time.perf_counter()
    started_unix = time.time()
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    log(f'starting wave owner={OWNER} tasks={list(TASKS)} seeds={ {tid: m["seed"] for tid, m in TASKS.items()} } base={BASE} artifact_root={ARTIFACT_REL}')
    checks_pre, detail_pre, adapt_info, initial_queue = validate_preconditions(include_private=True)
    if not checks_pre or not all(checks_pre.values()) or not adapt_info.get('ok'):
        log('precondition failure: ' + json.dumps({'checks': checks_pre, 'reference_errors': adapt_info.get('errors')}, ensure_ascii=False))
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
                        'sample_weighting': payload.get('variants_detail', {}).get(v, {}).get('checkpoint', {}).get('sample_weighting'),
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
                    'sample_weights': payload.get('training', {}).get('sample_weights'),
                    'weighted_rows_summary': payload.get('training', {}).get('weighted_rows_summary'),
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
    finalize_wave(runs, payloads, checks_pre, adapt_info, initial_queue, started, started_unix)




if __name__ == '__main__':
    main()
