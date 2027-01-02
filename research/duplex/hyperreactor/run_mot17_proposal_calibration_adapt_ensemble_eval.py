"""Local orchestrator for the MOT17 adapt150+adapt350 probability ensemble evaluation wave.

Evaluation-only: claims two reused terminal MOT17 GPUHub slots (gpuhub-a and gpuhub-b),
uploads the four SHA-verified published checkpoints plus private five-sequence MOT17
gt/det/seqinfo data to remote /tmp, runs the identical full evaluation on both hosts,
downloads only result.json, cross-validates a/b, verifies single-member reproduction
against the SHA-verified published adapt aggregate and public evidence, writes
aggregate.json, cleans remote /tmp, releases the queue slots and confirms leases=[].
No training, no new checkpoint, no manifest mutation, no GitHub action.
"""
from __future__ import annotations

import argparse
import ast
import base64
import concurrent.futures
import hashlib
import json
import os
import pathlib
import re
import shlex
import subprocess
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
PUBLISH_ROOT = ROOT.parent / 'publish-mot-adapt-20270102'
PUBLIC_MANIFEST = PUBLISH_ROOT / 'research/duplex/hyperreactor/checkpoints/20270101/manifest.json'
PUBLIC_EVIDENCE = PUBLISH_ROOT / 'research/duplex/hyperreactor/evidence/mot17-proposal-calibration-adapt-20270102.json'
SOURCE_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/aggregate.json'
SOURCE_AGG_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/aggregate.json'
EXPECTED_SOURCE_AGG_SHA256 = 'ce3aa64a3f985baa774cc4370b0025a1b997aec7167e5a90196cb815e21976b5'
EXPECTED_PUBLIC_EVIDENCE_SHA256 = '3e9f997e1f3f30648ec81fcb5ddc0712958ad7dd1e3cbf0dce80067029548ca2'
EXPECTED_PUBLIC_COMMIT = '62ceeeae74283f023c2c20b6b77fcddd3b9534d0'
PUBLIC_MANIFEST_REL = 'research/duplex/hyperreactor/checkpoints/20270101/manifest.json'
PUBLIC_EVIDENCE_REL = 'research/duplex/hyperreactor/evidence/mot17-proposal-calibration-adapt-20270102.json'
EVAL_SCRIPT = ROOT / 'mot17_proposal_calibration_adapt_ensemble_eval.py'
RUNNER_SCRIPT = ROOT / 'run_mot17_proposal_calibration_adapt_ensemble_eval.py'
OWNER = 'codex-mot17-adapt-ensemble-20270102'
GROUP = 'model-training'
BASE = '/tmp/hr-mot17-adapt-ensemble-20270102'
WAVE = 'MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102'
ARTIFACT_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102'
ARTIFACT_ROOT = ROOT / ARTIFACT_REL
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
MAX_TASKS = 256
SCHEMA_RESULT = 'hyperreactor.mot17.proposal-calibration-adapt-ensemble-eval.result/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-adapt-ensemble-eval.aggregate/1'
TASKS = {
    'mot17-target-presence-wide-gpuhub-a-20270101': {'resource': 'gpuhub-a', 'role': 'full_eval_replica_a'},
    'mot17-target-presence-wide-gpuhub-b-20270101': {'resource': 'gpuhub-b', 'role': 'full_eval_replica_b'},
}
SEQUENCES = [
    'MOT17-02-FRCNN',
    'MOT17-04-FRCNN',
    'MOT17-09-FRCNN',
    'MOT17-10-FRCNN',
    'MOT17-05-FRCNN',
]
SEEN_SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
TARGET_SEQUENCE = 'MOT17-05-FRCNN'
CALIB_SEQUENCES = SEEN_SEQUENCES + [TARGET_SEQUENCE]
CALIB_SPLITS = {
    'MOT17-02-FRCNN': [301, 400],
    'MOT17-04-FRCNN': [701, 900],
    'MOT17-09-FRCNN': [351, 450],
    'MOT17-10-FRCNN': [401, 500],
    'MOT17-05-FRCNN': [351, 500],
}
HOLDOUT_SPLITS = {
    'MOT17-02-FRCNN': [401, 600],
    'MOT17-04-FRCNN': [901, 1050],
    'MOT17-09-FRCNN': [451, 525],
    'MOT17-10-FRCNN': [501, 654],
    'MOT17-05-FRCNN': [501, 837],
}
CORE_METRIC_KEYS = [
    'precision', 'recall', 'f1', 'accuracy', 'auroc',
    'tp', 'fp', 'fn', 'tn', 'threshold',
    'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall',
]
THRESHOLD_GRID_VALUES = [round(0.05 + 0.01 * i, 4) for i in range(101)]

MEMBERS = [
    {
        'member_id': 'seed437_adapt150',
        'seed': 437,
        'variant': 'adapt150',
        'task_id': 'mot17-target-presence-wide-gpuhub-a-20270101',
        'resource': 'gpuhub-a',
        'source_artifact_rel': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result_adapt150.pt',
        'manifest_source_artifact': 'model-training-20270101/artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result_adapt150.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed437-adapt150-20270102.pt',
        'file': 'mot17-proposal-adapt-seed437-adapt150-20270102.pt',
        'sha256': 'fbef20bf3df0d88b8865f2c772e0ef7133ca5c5a8cdcce776cb5c6f6a80b2f6a',
        'bytes': 14773,
        'temperature': 2.325,
        'threshold': 0.21,
        'raw_threshold': 0.62,
    },
    {
        'member_id': 'seed437_adapt350',
        'seed': 437,
        'variant': 'adapt350',
        'task_id': 'mot17-target-presence-wide-gpuhub-a-20270101',
        'resource': 'gpuhub-a',
        'source_artifact_rel': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result_adapt350.pt',
        'manifest_source_artifact': 'model-training-20270101/artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result_adapt350.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed437-adapt350-20270102.pt',
        'file': 'mot17-proposal-adapt-seed437-adapt350-20270102.pt',
        'sha256': '95a20e2c745e26b9e070c32d92916ea10514642a9fdcbe1e939662d1ec786009',
        'bytes': 14773,
        'temperature': 1.9,
        'threshold': 0.18,
        'raw_threshold': 0.62,
    },
    {
        'member_id': 'seed438_adapt150',
        'seed': 438,
        'variant': 'adapt150',
        'task_id': 'mot17-target-presence-wide-gpuhub-b-20270101',
        'resource': 'gpuhub-b',
        'source_artifact_rel': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-b-20270101/result_adapt150.pt',
        'manifest_source_artifact': 'model-training-20270101/artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-b-20270101/result_adapt150.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed438-adapt150-20270102.pt',
        'file': 'mot17-proposal-adapt-seed438-adapt150-20270102.pt',
        'sha256': '986328664c6eae7bc61314ee06d62ea171e22e55edc6901a2094f8996c492f5a',
        'bytes': 14773,
        'temperature': 1.9,
        'threshold': 0.2,
        'raw_threshold': 0.62,
    },
    {
        'member_id': 'seed438_adapt350',
        'seed': 438,
        'variant': 'adapt350',
        'task_id': 'mot17-target-presence-wide-gpuhub-b-20270101',
        'resource': 'gpuhub-b',
        'source_artifact_rel': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-b-20270101/result_adapt350.pt',
        'manifest_source_artifact': 'model-training-20270101/artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-b-20270101/result_adapt350.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed438-adapt350-20270102.pt',
        'file': 'mot17-proposal-adapt-seed438-adapt350-20270102.pt',
        'sha256': '759b4e2510ae23b2623f351948c5061209485174cbdb6c0cac79e89d43a5df4e',
        'bytes': 14773,
        'temperature': 1.85,
        'threshold': 0.26,
        'raw_threshold': 0.62,
    },
]
MEMBER_IDS = [m['member_id'] for m in MEMBERS]
ENSEMBLE_KEYS = ['ensemble4_mean_prob', 'ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob']
ENSEMBLE_MEMBERS = {
    'ensemble4_mean_prob': ['seed437_adapt150', 'seed437_adapt350', 'seed438_adapt150', 'seed438_adapt350'],
    'ensemble2_seed437_mean_prob': ['seed437_adapt150', 'seed437_adapt350'],
    'ensemble2_seed438_mean_prob': ['seed438_adapt150', 'seed438_adapt350'],
}
QUOTED_EXPECTED = {
    'adapt150_05_head_seed_mean': {
        'f1': 0.977572024827905,
        'auroc': 0.7893443362193362,
        'threshold_mean': 0.20500000000000002,
        'threshold_range': 0.009999999999999981,
        'temperature_mean': 2.1125,
        'temperature_range': 0.42500000000000027,
    },
    'adapt350_05_head_seed_mean': {
        'f1': 0.9770672496640933,
        'auroc': 0.8918087121212122,
        'threshold_mean': 0.22,
        'threshold_range': 0.08000000000000002,
        'temperature_mean': 1.875,
        'temperature_range': 0.04999999999999982,
    },
    'adapt150_05_head_per_seed': {
        '437': {'f1': 0.9766863537457258, 'auroc': 0.8104181697931698, 'threshold': 0.21, 'temperature': 2.325},
        '438': {'f1': 0.9784576959100841, 'auroc': 0.7682705026455027, 'threshold': 0.2, 'temperature': 1.9},
    },
    'adapt350_05_head_per_seed': {
        '437': {'f1': 0.9785247432306257, 'auroc': 0.8946834415584416, 'threshold': 0.18, 'temperature': 1.9},
        '438': {'f1': 0.975609756097561, 'auroc': 0.8889339826839827, 'threshold': 0.26, 'temperature': 1.85},
    },
    'raw_05_baseline': {'f1': 0.9579560155239328, 'auroc': 0.9399726430976431, 'threshold': 0.62},
    'raw_seen10_f1': 0.883756345177665,
    'hypothesis_constants': {
        'i_05_auroc_floor_quoted_adapt350_mean': 0.8918087121212122,
        'ii_05_f1_floor_min_quoted_adapt150_adapt350': 0.9770672496640933,
        'iii_seen10_f1_floor_raw': 0.883756345177665,
        'v_ensemble2_two_seed_threshold_range_limit': 0.05,
    },
}

SOURCE_FILES = {}
SOURCE_FILES['MOT17-02-FRCNN'] = {
    'gt.txt': PRIVATE / 'train/MOT17-02-FRCNN/gt/gt.txt',
    'det.txt': PRIVATE / 'train/MOT17-02-FRCNN/det/det.txt',
    'seqinfo.ini': PRIVATE / 'train/MOT17-02-FRCNN/seqinfo.ini',
}
for _seq in ('MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN'):
    SOURCE_FILES[_seq] = {
        'gt.txt': PRIVATE / 'sequences' / _seq / 'gt.txt',
        'det.txt': PRIVATE / 'sequences' / _seq / 'det.txt',
        'seqinfo.ini': PRIVATE / 'sequences' / _seq / 'seqinfo.ini',
    }

QUEUE_LOCK = threading.Lock()
SANITIZE_PAIRS = sorted([
    (str(PRIVATE), '<private-data>'),
    (str(ROOT), '<workspace>'),
    (str(ROOT.parent), '<transferkit-local>'),
    (str(pathlib.Path.home()), '<home>'),
] + [
    (str(CFG[r]['user']), '<remote-user>') for r in ('gpuhub-a', 'gpuhub-b') if CFG.get(r, {}).get('user')
] + [
    (str(CFG[r]['host']), '<remote-host>') for r in ('gpuhub-a', 'gpuhub-b') if CFG.get(r, {}).get('host')
], key=lambda item: len(item[0]), reverse=True)
LOCAL_PATH_RE = re.compile(r'(?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s"\x27]*')
REMOTE_HOST_USERS = [str(CFG[r]['user']) for r in ('gpuhub-a', 'gpuhub-b') if CFG.get(r, {}).get('user')]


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
        for src, _dst in SANITIZE_PAIRS[:4]:
            if src and src in text:
                hits.append(where)
                break
        else:
            if LOCAL_PATH_RE.search(text):
                hits.append(where)
    return hits


def log(message):
    print('[' + time.strftime('%Y-%m-%dT%H:%M:%S') + '] ' + sanitize_text(message), flush=True)


def sha256_file(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def load_json(path):
    return json.loads(pathlib.Path(path).read_text(encoding='utf-8'))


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


def task_obj(tid, m):
    return {
        'id': tid,
        'purpose': 'MOT17 adapt150+adapt350 probability ensemble evaluation-only dual-host cross-check (no training, no new checkpoint)',
        'priority': 36,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration-adapt-ensemble-eval/{tid}',
            'owner_label': GROUP,
            'notes': 'evaluation-only probability ensemble on four SHA-verified published adapt checkpoints; five-sequence macro-F1; advisory-only effect-free',
        },
        'checkpoint': None,
    }


def probe_resource(resource):
    v = CFG.get(resource, {})
    out = {
        'resource': resource,
        'ssh_ok': False,
        'host_key_match': False,
        'torch_version': None,
        'cuda_available': False,
        'cuda_device_count': 0,
        'probe_returncode': None,
        'tmp_base_absent': False,
        'probe_ok': False,
        'error': None,
    }
    client = None
    try:
        client = connect(resource)
        client.get_transport().set_keepalive(30)
        hk = client.get_transport().get_remote_server_key()
        fp = 'SHA256:' + base64.b64encode(hashlib.sha256(hk.asbytes()).digest()).decode().rstrip('=')
        out['host_key_match'] = bool(fp == v.get('host_key_sha256'))
        cmd = "python3 - <<'PROBE_EOF'\nimport json, torch\nr={'torch_version': torch.__version__, 'cuda_available': bool(torch.cuda.is_available()), 'cuda_device_count': int(torch.cuda.device_count()) if torch.cuda.is_available() else 0}\nprint(json.dumps(r))\nPROBE_EOF"
        _, so, se = client.exec_command(cmd, timeout=90)
        txt = so.read().decode('utf-8', 'replace').strip()
        err = se.read().decode('utf-8', 'replace').strip()
        rc = so.channel.recv_exit_status()
        out['ssh_ok'] = True
        out['probe_returncode'] = rc
        lines = [ln for ln in txt.splitlines() if ln.strip().startswith('{')]
        if lines:
            info = json.loads(lines[-1])
            out['torch_version'] = info.get('torch_version')
            out['cuda_available'] = bool(info.get('cuda_available'))
            out['cuda_device_count'] = int(info.get('cuda_device_count', 0))
        out['probe_error'] = sanitize_text(err[:300]) if rc != 0 else ''
        _, so2, _ = client.exec_command(f'test -e {BASE} && echo EXISTS || echo ABSENT', timeout=30)
        tmp_state = so2.read().decode('utf-8', 'replace').strip()
        out['tmp_base_absent'] = bool(tmp_state == 'ABSENT')
        out['probe_ok'] = bool(out['ssh_ok'] and out['host_key_match'] and rc == 0 and out['cuda_available'] and out['tmp_base_absent'])
    except Exception as exc:
        out['error'] = sanitize_text(repr(exc))
    finally:
        if client is not None:
            try:
                client.close()
            except Exception:
                pass
    return out


def compare_expected_actual(expected, actual, path='$', errors=None, tol=1e-12):
    if errors is None:
        errors = []
    if isinstance(expected, dict):
        if not isinstance(actual, dict):
            errors.append(f'{path}: expected dict, got {type(actual).__name__}')
            return errors
        for k in expected:
            if k not in actual:
                errors.append(f'{path}.{k}: missing')
            else:
                compare_expected_actual(expected[k], actual[k], path + '.' + str(k), errors, tol)
    elif isinstance(expected, (int, float)) and not isinstance(expected, bool):
        if not isinstance(actual, (int, float)) or isinstance(actual, bool):
            errors.append(f'{path}: expected numeric, got {actual!r}')
        elif abs(float(expected) - float(actual)) > tol:
            errors.append(f'{path}: expected={expected!r} actual={actual!r} abs_diff={abs(float(expected) - float(actual))!r}')
    else:
        if expected != actual:
            errors.append(f'{path}: expected={expected!r} actual={actual!r}')
    return errors


def build_checkpoint_provenance(agg, ev, manifest_doc, manifest_sha, commit_observed):
    members_out = []
    all_ok = True
    for spec in MEMBERS:
        src_path = ROOT / spec['source_artifact_rel']
        pub_path = PUBLISH_ROOT / spec['published_public_path']
        src_exists = src_path.exists()
        pub_exists = pub_path.exists()
        src_bytes = int(src_path.stat().st_size) if src_exists else None
        pub_bytes = int(pub_path.stat().st_size) if pub_exists else None
        src_sha = sha256_file(src_path) if src_exists else None
        pub_sha = sha256_file(pub_path) if pub_exists else None
        source_check = {
            'exists': bool(src_exists),
            'bytes': src_bytes,
            'sha256': src_sha,
            'expected_sha256': spec['sha256'],
            'expected_bytes': int(spec['bytes']),
            'sha_match': bool(src_sha == spec['sha256']),
            'bytes_match': bool(src_bytes == int(spec['bytes'])),
        }
        published_check = {
            'exists': bool(pub_exists),
            'bytes': pub_bytes,
            'sha256': pub_sha,
            'sha_match': bool(pub_sha == spec['sha256']),
            'bytes_match': bool(pub_bytes == int(spec['bytes'])),
            'matches_source_file': bool(pub_sha and src_sha and pub_sha == src_sha),
        }
        mfiles = manifest_doc.get('files', []) if isinstance(manifest_doc, dict) else []
        mhits = [e for e in mfiles if isinstance(e, dict) and e.get('public_path') == spec['published_public_path']]
        if mhits:
            me = mhits[0]
            manifest_entry = {
                'present': True,
                'public_path': me.get('public_path'),
                'source_artifact': me.get('source_artifact'),
                'bytes': me.get('bytes'),
                'sha256': me.get('sha256'),
                'sha_match': bool(me.get('sha256') == spec['sha256']),
                'bytes_match': bool(int(me.get('bytes', -1)) == int(spec['bytes'])),
                'source_artifact_match': bool(me.get('source_artifact') == spec['manifest_source_artifact']),
            }
        else:
            manifest_entry = {'present': False}
        ehits = [e for e in ev.get('checkpoints', []) if isinstance(e, dict) and e.get('seed') == spec['seed'] and e.get('variant') == spec['variant']]
        if ehits:
            ee = ehits[0]
            evidence_entry = {
                'present': True,
                'seed': ee.get('seed'),
                'variant': ee.get('variant'),
                'public_path': ee.get('public_path'),
                'source_artifact': ee.get('source_artifact'),
                'bytes': ee.get('bytes'),
                'sha256': ee.get('sha256'),
                'sha_match': bool(ee.get('sha256') == spec['sha256']),
                'bytes_match': bool(int(ee.get('bytes', -1)) == int(spec['bytes'])),
                'public_path_match': bool(ee.get('public_path') == spec['published_public_path']),
                'source_artifact_match': bool(ee.get('source_artifact') == spec['manifest_source_artifact']),
            }
        else:
            evidence_entry = {'present': False}
        ahits = [e for e in agg.get('checkpoints', []) if isinstance(e, dict) and e.get('seed') == spec['seed'] and e.get('variant') == spec['variant']]
        if ahits:
            ae = ahits[0]
            agg_entry = {
                'present': True,
                'seed': ae.get('seed'),
                'variant': ae.get('variant'),
                'resource': ae.get('resource'),
                'relative_path': ae.get('relative_path'),
                'bytes': ae.get('bytes'),
                'sha256': ae.get('sha256'),
                'sha_match': bool(ae.get('sha256') == spec['sha256']),
                'bytes_match': bool(int(ae.get('bytes', -1)) == int(spec['bytes'])),
                'source_artifact_match': bool(ae.get('relative_path') == spec['source_artifact_rel']),
            }
        else:
            agg_entry = {'present': False}
        entry_all = bool(
            source_check['exists'] and source_check['sha_match'] and source_check['bytes_match']
            and published_check['exists'] and published_check['sha_match'] and published_check['bytes_match'] and published_check['matches_source_file']
            and manifest_entry.get('present') and manifest_entry.get('sha_match') and manifest_entry.get('bytes_match') and manifest_entry.get('source_artifact_match')
            and evidence_entry.get('present') and evidence_entry.get('sha_match') and evidence_entry.get('bytes_match') and evidence_entry.get('public_path_match') and evidence_entry.get('source_artifact_match')
            and agg_entry.get('present') and agg_entry.get('sha_match') and agg_entry.get('bytes_match') and agg_entry.get('source_artifact_match')
        )
        all_ok = all_ok and entry_all
        members_out.append({
            'member_id': spec['member_id'],
            'seed': spec['seed'],
            'variant': spec['variant'],
            'source_artifact': spec['source_artifact_rel'],
            'source_file': source_check,
            'published_public_path': spec['published_public_path'],
            'published_file': published_check,
            'public_manifest_entry': manifest_entry,
            'public_evidence_entry': evidence_entry,
            'source_aggregate_entry': agg_entry,
            'all_match': bool(entry_all),
        })
    return {
        'members': members_out,
        'all_match': bool(all_ok),
        'source_aggregate': {
            'path': SOURCE_AGG_REL,
            'sha256': sha256_file(SOURCE_AGG) if SOURCE_AGG.exists() else None,
            'expected_sha256': EXPECTED_SOURCE_AGG_SHA256,
        },
        'public_evidence': {
            'public_path': PUBLIC_EVIDENCE_REL,
            'sha256': sha256_file(PUBLIC_EVIDENCE) if PUBLIC_EVIDENCE.exists() else None,
            'expected_sha256': EXPECTED_PUBLIC_EVIDENCE_SHA256,
        },
        'public_manifest': {
            'public_path': PUBLIC_MANIFEST_REL,
            'sha256_observed': manifest_sha,
            'commit_observed': commit_observed,
            'commit_expected': EXPECTED_PUBLIC_COMMIT,
            'commit_match': bool(commit_observed == EXPECTED_PUBLIC_COMMIT),
        },
        'note': 'Checkpoint SHA-256 and bytes verified against source artifacts, published public files, public manifest entries, source aggregate entries and public evidence entries; evaluation never mutates these files.',
    }


def validate_preconditions(include_private=True, do_probe=True):
    checks = {}
    detail = {}
    errors = []
    refs = {}

    for name, path in (('eval_script', EVAL_SCRIPT), ('runner_script', RUNNER_SCRIPT)):
        try:
            ast.parse(path.read_text(encoding='utf-8'), filename=path.name)
            checks[name + '_syntax_ok'] = True
        except Exception as exc:
            checks[name + '_syntax_ok'] = False
            errors.append(f'{name} syntax: {exc!r}')
    eval_src = EVAL_SCRIPT.read_text(encoding='utf-8')
    checks['eval_script_evaluation_only_guard'] = bool(
        ('torch.save(' not in eval_src) and ('.backward()' not in eval_src) and ('optimizer.' not in eval_src) and ('torch.optim' not in eval_src) and ('train_variant' not in eval_src)
    )
    script_guard = {'eval_script_sha256': sha256_file(EVAL_SCRIPT), 'runner_script_sha256': sha256_file(RUNNER_SCRIPT)}
    for name, path in (('eval_script', EVAL_SCRIPT), ('runner_script', RUNNER_SCRIPT)):
        src = path.read_text(encoding='utf-8')
        local_hits = LOCAL_PATH_RE.findall(src)
        user_hits = [u for u in REMOTE_HOST_USERS if u and u in src]
        checks[name + '_no_local_abs_path'] = bool(len(local_hits) == 0)
        checks[name + '_no_remote_username'] = bool(len(user_hits) == 0)
        script_guard[name + '_local_abs_path_hit_count'] = len(local_hits)
        script_guard[name + '_remote_username_present'] = bool(len(user_hits) > 0)

    agg = None
    ev = None
    manifest_doc = None
    manifest_sha = None
    commit_observed = None
    agg_sha = None
    ev_sha = None
    try:
        agg_sha = sha256_file(SOURCE_AGG)
        checks['source_aggregate_exists'] = True
        checks['source_aggregate_sha_matches_expected'] = bool(agg_sha == EXPECTED_SOURCE_AGG_SHA256)
        agg = load_json(SOURCE_AGG)
    except Exception as exc:
        checks['source_aggregate_exists'] = False
        checks['source_aggregate_sha_matches_expected'] = False
        errors.append(f'source aggregate: {exc!r}')
    try:
        ev_sha = sha256_file(PUBLIC_EVIDENCE)
        checks['public_evidence_exists'] = True
        checks['public_evidence_sha_matches_expected'] = bool(ev_sha == EXPECTED_PUBLIC_EVIDENCE_SHA256)
        ev = load_json(PUBLIC_EVIDENCE)
    except Exception as exc:
        checks['public_evidence_exists'] = False
        checks['public_evidence_sha_matches_expected'] = False
        errors.append(f'public evidence: {exc!r}')
    try:
        manifest_sha = sha256_file(PUBLIC_MANIFEST)
        checks['public_manifest_exists'] = True
        manifest_doc = load_json(PUBLIC_MANIFEST)
    except Exception as exc:
        checks['public_manifest_exists'] = False
        errors.append(f'public manifest: {exc!r}')
    try:
        r = subprocess.run(['git', '-C', str(PUBLISH_ROOT), 'rev-parse', 'HEAD'], capture_output=True, text=True, timeout=20)
        if r.returncode == 0:
            commit_observed = r.stdout.strip()
    except Exception:
        commit_observed = None

    expected_members_metrics = {}
    expected_raw_metrics = {}
    quoted_checks = {'aggregate_matches_expected': [], 'public_evidence_matches_expected': [], 'public_evidence_metrics_match_aggregate': []}
    if agg is not None and ev is not None:
        try:
            for spec in MEMBERS:
                v = spec['variant']; s = str(spec['seed']); mid = spec['member_id']
                expected_members_metrics[mid] = {}
                for seq in SEQUENCES:
                    a_m = agg['seed_mean'][v]['per_sequence'][seq]['head_per_seed'][s]
                    e_m = ev['seed_mean'][v]['per_sequence'][seq]['head_per_seed'][s]
                    expected_members_metrics[mid][seq] = {k: a_m[k] for k in CORE_METRIC_KEYS}
                    quoted_checks['public_evidence_metrics_match_aggregate'].extend(
                        compare_expected_actual(a_m, e_m, f'members.{mid}.{seq}')
                    )
            for seq in SEQUENCES:
                a_raw = agg['raw_new_baseline']['per_sequence'][seq]
                e_raw = ev['raw_new_baseline']['per_sequence'][seq]
                expected_raw_metrics[seq] = {k: a_raw[k] for k in CORE_METRIC_KEYS}
                quoted_checks['public_evidence_metrics_match_aggregate'].extend(
                    compare_expected_actual(a_raw, e_raw, f'raw.{seq}')
                )
            b = agg['budget_comparison']
            eb = ev['budget_comparison']
            raw_05 = {
                'f1': agg['raw_new_baseline']['per_sequence'][TARGET_SEQUENCE]['f1'],
                'auroc': agg['raw_new_baseline']['per_sequence'][TARGET_SEQUENCE]['auroc'],
                'threshold': agg['raw_new_baseline']['per_sequence'][TARGET_SEQUENCE]['threshold'],
            }
            raw_seen10_f1 = agg['raw_new_baseline']['per_sequence']['MOT17-10-FRCNN']['f1']
            agg_effective_quotes = {
                'adapt150_05_head_seed_mean': b['target_05_head_seed_mean']['adapt150'],
                'adapt350_05_head_seed_mean': b['target_05_head_seed_mean']['adapt350'],
                'adapt150_05_head_per_seed': b['target_05_head_per_seed']['adapt150'],
                'adapt350_05_head_per_seed': b['target_05_head_per_seed']['adapt350'],
                'raw_05_baseline': raw_05,
                'raw_seen10_f1': raw_seen10_f1,
                'hypothesis_constants': QUOTED_EXPECTED['hypothesis_constants'],
            }
            ev_raw_05 = {
                'f1': ev['raw_new_baseline']['per_sequence'][TARGET_SEQUENCE]['f1'],
                'auroc': ev['raw_new_baseline']['per_sequence'][TARGET_SEQUENCE]['auroc'],
                'threshold': ev['raw_new_baseline']['per_sequence'][TARGET_SEQUENCE]['threshold'],
            }
            ev_effective_quotes = {
                'adapt150_05_head_seed_mean': eb['target_05_head_seed_mean']['adapt150'],
                'adapt350_05_head_seed_mean': eb['target_05_head_seed_mean']['adapt350'],
                'adapt150_05_head_per_seed': eb['target_05_head_per_seed']['adapt150'],
                'adapt350_05_head_per_seed': eb['target_05_head_per_seed']['adapt350'],
                'raw_05_baseline': ev_raw_05,
                'raw_seen10_f1': ev['raw_new_baseline']['per_sequence']['MOT17-10-FRCNN']['f1'],
                'hypothesis_constants': QUOTED_EXPECTED['hypothesis_constants'],
            }
            for key in ('adapt150_05_head_seed_mean', 'adapt350_05_head_seed_mean', 'adapt150_05_head_per_seed', 'adapt350_05_head_per_seed', 'raw_05_baseline'):
                quoted_checks['aggregate_matches_expected'].extend(
                    compare_expected_actual(QUOTED_EXPECTED[key], agg_effective_quotes[key], f'agg.{key}')
                )
                quoted_checks['public_evidence_matches_expected'].extend(
                    compare_expected_actual(QUOTED_EXPECTED[key], ev_effective_quotes[key], f'ev.{key}')
                )
            if abs(float(raw_seen10_f1) - QUOTED_EXPECTED['raw_seen10_f1']) > 1e-12:
                quoted_checks['aggregate_matches_expected'].append(f'agg.raw_seen10_f1 mismatch: {raw_seen10_f1!r}')
            if abs(float(ev['raw_new_baseline']['per_sequence']['MOT17-10-FRCNN']['f1']) - QUOTED_EXPECTED['raw_seen10_f1']) > 1e-12:
                quoted_checks['public_evidence_matches_expected'].append('ev.raw_seen10_f1 mismatch')
            checks['source_aggregate_quotes_match_predeclared'] = bool(len(quoted_checks['aggregate_matches_expected']) == 0)
            checks['public_evidence_quotes_match_predeclared'] = bool(len(quoted_checks['public_evidence_matches_expected']) == 0)
            checks['public_evidence_metrics_match_aggregate'] = bool(len(quoted_checks['public_evidence_metrics_match_aggregate']) == 0)
            refs['agg_quotes'] = agg_effective_quotes
            refs['seen_head_seed_mean_by_variant'] = b.get('seen_holdout_head_seed_mean_by_variant')
            refs['agg_seed_mean_head'] = {
                v: {seq: agg['seed_mean'][v]['per_sequence'][seq]['head'] for seq in SEQUENCES}
                for v in ('adapt150', 'adapt350')
            }
            refs['agg_raw_per_sequence'] = {seq: expected_raw_metrics[seq] for seq in SEQUENCES}
        except Exception as exc:
            checks['source_aggregate_quotes_match_predeclared'] = False
            checks['public_evidence_quotes_match_predeclared'] = False
            checks['public_evidence_metrics_match_aggregate'] = False
            errors.append(f'quoted metric extraction: {exc!r}')
    else:
        checks['source_aggregate_quotes_match_predeclared'] = False
        checks['public_evidence_quotes_match_predeclared'] = False
        checks['public_evidence_metrics_match_aggregate'] = False

    prov = build_checkpoint_provenance(agg or {}, ev or {}, manifest_doc, manifest_sha, commit_observed)
    checks['checkpoint_provenance_all_match'] = bool(prov['all_match'])
    refs['checkpoint_provenance'] = prov
    detail['checkpoint_provenance'] = prov
    detail['quoted_constant_checks'] = {
        'aggregate_matches_expected_errors': quoted_checks['aggregate_matches_expected'],
        'public_evidence_matches_expected_errors': quoted_checks['public_evidence_matches_expected'],
        'public_evidence_metrics_match_aggregate_errors': quoted_checks['public_evidence_metrics_match_aggregate'][:20],
        'public_evidence_metrics_diff_count': len(quoted_checks['public_evidence_metrics_match_aggregate']),
    }
    refs['expected_members_metrics'] = expected_members_metrics
    refs['expected_raw_metrics'] = expected_raw_metrics

    if include_private:
        private_inputs = {}
        for seq in SEQUENCES:
            for name in ('gt.txt', 'det.txt', 'seqinfo.ini'):
                p = SOURCE_FILES[seq][name]
                exists = p.exists() and p.stat().st_size > 0
                private_inputs[f'{seq}/{name}'] = {
                    'exists': bool(exists),
                    'bytes': int(p.stat().st_size) if p.exists() else None,
                    'sha256': sha256_file(p) if exists else None,
                }
        checks['private_data_files_present'] = all(x['exists'] for x in private_inputs.values())
        detail['private_inputs'] = private_inputs
        detail['private_inputs_note'] = 'Private MOT17 gt/det/seqinfo local paths omitted; files are uploaded to remote /tmp data/ only during evaluation and removed afterwards.'
    for r in ('gpuhub-a', 'gpuhub-b'):
        cfg = CFG.get(r, {})
        checks['provider_config_' + r + '_present'] = bool(cfg.get('host') and cfg.get('port') and cfg.get('user') and cfg.get('identity_file'))

    try:
        qst = QueueStore(QUEUE).status()
    except Exception as exc:
        errors.append(f'queue status: {exc!r}')
        qst = {'plan': {'tasks': [], 'resources': [], 'revision': None}, 'leases': [], 'digest': None, 'audit': None}
    tasks_list = qst['plan'].get('tasks', [])
    tasks_now = {t['id']: t for t in tasks_list}
    resources = {r['id']: {'state': r.get('state'), 'capacity': r.get('capacity')} for r in qst['plan'].get('resources', []) if r.get('id') in ('gpuhub-a', 'gpuhub-b')}
    task_states = {}
    for tid in TASKS:
        if tid in tasks_now:
            st = tasks_now[tid]['state']
            task_states[tid] = st
            checks['task_slot_' + tid + '_terminal'] = bool(st in TERMINAL_STATES)
        else:
            task_states[tid] = 'absent'
            checks['task_slot_' + tid + '_terminal'] = bool(len(tasks_list) < MAX_TASKS)
    checks['queue_leases_empty_before'] = bool(len(qst.get('leases', [])) == 0)
    checks['queue_gpuhub_a_ready'] = bool(resources.get('gpuhub-a', {}).get('state') == 'ready')
    checks['queue_gpuhub_b_ready'] = bool(resources.get('gpuhub-b', {}).get('state') == 'ready')
    queue_state = {
        'digest': qst.get('digest'),
        'revision': qst['plan'].get('revision'),
        'leases': qst.get('leases', []),
        'lease_count': len(qst.get('leases', [])),
        'leases_empty': bool(len(qst.get('leases', [])) == 0),
        'resources': resources,
        'task_states': task_states,
        'task_count': len(tasks_list),
        'max_tasks': MAX_TASKS,
        'audit': qst.get('audit'),
    }
    refs['initial_queue'] = queue_state
    detail['initial_queue'] = queue_state

    if do_probe:
        probes = {r: probe_resource(r) for r in ('gpuhub-a', 'gpuhub-b')}
        detail['probes'] = probes
        for r in ('gpuhub-a', 'gpuhub-b'):
            checks['probe_' + r + '_ready'] = bool(probes[r].get('probe_ok'))
    refs['probes'] = detail.get('probes', {})
    detail['script_guard'] = script_guard
    detail['source_aggregate_sha256'] = agg_sha
    detail['public_evidence_sha256'] = ev_sha
    detail['public_manifest_sha256'] = manifest_sha
    detail['public_commit_observed'] = commit_observed
    detail['errors'] = [sanitize_text(e) for e in errors]
    return checks, detail, refs, queue_state


def dry_run():
    log(f'dry-run start wave={WAVE} owner={OWNER} tasks={list(TASKS)}')
    checks, detail, refs, queue_state = validate_preconditions(include_private=True, do_probe=True)
    dry = {
        'mode': 'dry_run',
        'wave': WAVE,
        'owner': OWNER,
        'group': GROUP,
        'tasks': TASKS,
        'artifact_root': ARTIFACT_REL,
        'base_remote': BASE,
        'checks': checks,
        'detail': detail,
        'queue': queue_state,
        'dry_run_ok': bool(checks and all(checks.values())),
    }
    print(json.dumps(sanitize_obj(dry), ensure_ascii=False, indent=2), flush=True)
    if not dry['dry_run_ok']:
        raise SystemExit('dry-run validation failed: ' + ','.join(k for k, v in checks.items() if not v))


def recompute_gate_for_payload(payload, object_key):
    raw = payload['raw_baseline']
    threshold_range = float(payload['ensemble2_summary']['thresholds']['range'])
    if object_key == 'ensemble2_seed_mean':
        summary = payload['ensemble2_summary']['seed_mean']
    else:
        summary = payload['ensembles'][object_key]
    t05 = summary['target_05']
    r05 = raw['target_05']
    seen = summary['seen']
    rseen = raw['seen']
    checks = {
        'a_target_05_holdout_f1_ge_raw': bool(float(t05['f1']) >= float(r05['f1']) - 1e-12),
        'b_target_05_holdout_auroc_ge_raw': bool(float(t05['auroc']) >= float(r05['auroc']) - 1e-12),
        'c_seen_holdout_f1_ge_raw_all_seqs': bool(all(float(seen[s]['f1']) >= float(rseen[s]['f1']) - 1e-12 for s in SEEN_SEQUENCES)),
        'd_seen_holdout_auroc_gt_raw_all_seqs': bool(all(float(seen[s]['auroc']) > float(rseen[s]['auroc']) for s in SEEN_SEQUENCES)),
        'e_two_seed_threshold_range_le_0_05': bool(True if object_key == 'ensemble4_mean_prob' else threshold_range <= 0.05 + 1e-12),
    }
    failed = [k for k, v in checks.items() if not v]
    all_pass = len(failed) == 0
    return {
        'checks': checks,
        'failed_checks': failed,
        'all_checks_pass': bool(all_pass),
        'status': 'advisory_candidate_comparison' if all_pass else 'diagnostic_only',
        'admission_label': 'advisory-comparison-candidate' if all_pass else 'diagnostic',
        'recommend_advisory_comparison': bool(all_pass),
    }


def recompute_hyp_for_payload(payload, object_key):
    raw = payload['raw_baseline']
    threshold_range = float(payload['ensemble2_summary']['thresholds']['range'])
    if object_key == 'ensemble2_seed_mean':
        summary = payload['ensemble2_summary']['seed_mean']
    else:
        summary = payload['ensembles'][object_key]
    t05 = summary['target_05']
    seen = summary['seen']
    rseen = raw['seen']
    checks = {
        'i_target_05_auroc_ge_quoted_adapt350_mean': bool(float(t05['auroc']) >= 0.8918087121212122 - 1e-12),
        'ii_target_05_f1_ge_min_quoted_adapt150_adapt350': bool(float(t05['f1']) >= 0.9770672496640933 - 1e-12),
        'iii_seen10_f1_ge_raw': bool(float(seen['MOT17-10-FRCNN']['f1']) >= 0.883756345177665 - 1e-12),
        'iv_seen_all_f1_ge_raw_and_auroc_gt_raw': bool(all(float(seen[s]['f1']) >= float(rseen[s]['f1']) - 1e-12 and float(seen[s]['auroc']) > float(rseen[s]['auroc']) for s in SEEN_SEQUENCES)),
        'v_two_seed_ensemble2_threshold_range_le_0_05': bool(True if object_key == 'ensemble4_mean_prob' else threshold_range <= 0.05 + 1e-12),
    }
    failed = [k for k, v in checks.items() if not v]
    supported = len(failed) == 0
    return {'checks': checks, 'failed_checks': failed, 'hypothesis_supported': bool(supported)}


def verify_local_result(local_dir, payload, tid):
    errors = []

    def err(msg):
        errors.append(str(msg))

    if payload.get('schema') != SCHEMA_RESULT:
        err(f'schema mismatch: {payload.get("schema")!r}')
    if payload.get('wave') != WAVE:
        err(f'wave mismatch: {payload.get("wave")!r}')
    if payload.get('mode') != 'evaluation_only':
        err(f'mode mismatch: {payload.get("mode")!r}')
    evonly = payload.get('evaluation_only', {})
    if evonly.get('training_performed') is not False or evonly.get('new_checkpoints_saved') is not False or evonly.get('temperature_refit_performed') is not False or evonly.get('manifest_mutated') is not False or evonly.get('member_selection_performed') is not False or evonly.get('holdout_used_for_selection') is not False or evonly.get('checkpoint_writes') != []:
        err('evaluation_only flags not all false/empty')
    if payload.get('path_scan', {}).get('ok') is not True or int(payload.get('path_scan', {}).get('hit_count', -1)) != 0:
        err('result path_scan not ok')
    cv = payload.get('checkpoint_validation', {})
    if cv.get('loaded_member_count') != 4 or cv.get('all_sha256_match') is not True or cv.get('all_metadata_match') is not True or cv.get('all_bytes_match_expected') is not True or cv.get('checkpoint_sha_verified_before_inference') is not True:
        err('checkpoint_validation not all ok')
    ckpt_list = payload.get('checkpoints', [])
    if len(ckpt_list) != 4:
        err('checkpoint list length != 4')
    for spec in MEMBERS:
        mid = spec['member_id']
        cks = [c for c in ckpt_list if c.get('member_id') == mid]
        if not cks:
            err(f'missing checkpoint entry {mid}')
        else:
            ck = cks[0]
            if ck.get('sha256') != spec['sha256'] or int(ck.get('bytes', -1)) != int(spec['bytes']) or ck.get('sha_match') is not True or ck.get('metadata_match') is not True:
                err(f'{mid}: checkpoint entry sha/bytes/metadata mismatch')
            if abs(float(ck.get('temperature_stored', -1.0)) - float(spec['temperature'])) > 1e-9:
                err(f'{mid}: checkpoint temperature mismatch')
            if abs(float(ck.get('threshold_stored', -1.0)) - float(spec['threshold'])) > 1e-9:
                err(f'{mid}: checkpoint threshold mismatch')
        mem = payload.get('members', {}).get(mid)
        if not isinstance(mem, dict):
            err(f'missing member payload {mid}')
            continue
        if abs(float(mem.get('temperature_used_for_probability', -1.0)) - float(spec['temperature'])) > 1e-9:
            err(f'{mid}: member temperature_used mismatch')
        if abs(float(mem.get('threshold_used', -1.0)) - float(spec['threshold'])) > 1e-9:
            err(f'{mid}: member threshold_used mismatch')
        if mem.get('calibration_threshold_recompute', {}).get('matches_stored_threshold') is not True:
            err(f'{mid}: calibration threshold recompute mismatch')
        for seq in SEQUENCES:
            m = mem.get('holdout', {}).get(seq, {}).get('metrics', {})
            if any(k not in m for k in CORE_METRIC_KEYS):
                err(f'{mid}/{seq}: missing metrics keys')
    raw = payload.get('raw_baseline', {})
    if abs(float(raw.get('threshold', -1.0)) - 0.62) > 1e-12:
        err('raw baseline threshold != 0.62')
    if raw.get('calibration_selection', {}).get('matches_predeclared_threshold_0_62') is not True:
        err('raw calibration selection does not confirm 0.62')
    for seq in SEQUENCES:
        m = raw.get('holdout', {}).get(seq, {}).get('metrics', {})
        if any(k not in m for k in CORE_METRIC_KEYS):
            err(f'raw/{seq}: missing metrics keys')
    for obj_key in ENSEMBLE_KEYS:
        ens = payload.get('ensembles', {}).get(obj_key)
        if not isinstance(ens, dict):
            err(f'missing ensemble payload {obj_key}')
            continue
        thr = float(ens.get('threshold', -1.0))
        if not any(abs(thr - g) <= 1e-12 for g in THRESHOLD_GRID_VALUES):
            err(f'{obj_key}: threshold {thr} not in grid')
        if abs(float(ens.get('calibration_selection', {}).get('selected_threshold', -1.0)) - thr) > 1e-12:
            err(f'{obj_key}: calibration selected_threshold != threshold')
        if ens.get('calibration_selection', {}).get('holdout_used_for_selection') is not False:
            err(f'{obj_key}: holdout_used_for_selection not false')
        definition = ens.get('definition', {})
        if list(definition.get('member_ids', [])) != ENSEMBLE_MEMBERS[obj_key] or int(definition.get('member_count', -1)) != len(ENSEMBLE_MEMBERS[obj_key]):
            err(f'{obj_key}: member ids/count mismatch')
        if abs(sum(float(v) for v in definition.get('weights', {}).values()) - 1.0) > 1e-12:
            err(f'{obj_key}: weights do not sum to 1')
        if ens.get('members') != ENSEMBLE_MEMBERS[obj_key]:
            err(f'{obj_key}: members list mismatch')
        for seq in SEQUENCES:
            m = ens.get('holdout', {}).get(seq, {}).get('metrics', {})
            if any(k not in m for k in CORE_METRIC_KEYS):
                err(f'{obj_key}/{seq}: missing metrics keys')
            if abs(float(m.get('threshold', -1.0)) - thr) > 1e-12:
                err(f'{obj_key}/{seq}: metric threshold mismatch')
        if abs(float(ens.get('target_05', {}).get('f1', -999.0)) - float(ens.get('holdout', {}).get(TARGET_SEQUENCE, {}).get('metrics', {}).get('f1', -998.0))) > 1e-15:
            err(f'{obj_key}: target_05 f1 inconsistent with holdout metrics')
    e2 = payload.get('ensemble2_summary', {})
    thr_info = e2.get('thresholds', {})
    t437 = float(payload.get('ensembles', {}).get('ensemble2_seed437_mean_prob', {}).get('threshold', -1.0))
    t438 = float(payload.get('ensembles', {}).get('ensemble2_seed438_mean_prob', {}).get('threshold', -1.0))
    if abs(float(thr_info.get('per_seed', {}).get('437', -1.0)) - t437) > 1e-12 or abs(float(thr_info.get('per_seed', {}).get('438', -1.0)) - t438) > 1e-12:
        err('ensemble2 per-seed thresholds mismatch')
    expected_range = max(t437, t438) - min(t437, t438)
    if abs(float(thr_info.get('range', -1.0)) - expected_range) > 1e-12:
        err('ensemble2 threshold range mismatch')
    if bool(thr_info.get('e_two_seed_threshold_range_le_0_05')) != bool(expected_range <= 0.05 + 1e-12):
        err('ensemble2 e threshold range flag mismatch')
    consistency = payload.get('consistency', {})
    if consistency.get('ok') is not True or consistency.get('all_assertions_ok') is not True or consistency.get('all_per_sequence_ok') is not True:
        err('consistency not ok')
    if set((consistency.get('per_sequence') or {}).keys()) != set(SEQUENCES):
        err('consistency per_sequence keys mismatch')
    else:
        for seq in SEQUENCES:
            if consistency['per_sequence'][seq].get('all_ok') is not True:
                err(f'consistency per_sequence[{seq}] not ok')
    gate = payload.get('gate', {})
    for obj_key in ENSEMBLE_KEYS + ['ensemble2_seed_mean']:
        g = (gate.get('objects') or {}).get(obj_key)
        if not isinstance(g, dict):
            err(f'gate missing object {obj_key}')
            continue
        re_g = recompute_gate_for_payload(payload, obj_key)
        for field in ('checks', 'failed_checks', 'all_checks_pass', 'status', 'admission_label', 'recommend_advisory_comparison'):
            if g.get(field) != re_g[field]:
                err(f'gate {obj_key}.{field} mismatch')
        s = (gate.get('summary') or {}).get(obj_key, {})
        if s.get('status') != re_g['status'] or s.get('failed_checks') != re_g['failed_checks']:
            err(f'gate summary {obj_key} mismatch')
    hyp = payload.get('hypothesis', {})
    if hyp.get('name') != 'adapt_ensemble_pareto_bridge' or hyp.get('primary_object') != 'ensemble4_mean_prob':
        err('hypothesis name/primary object mismatch')
    primary = hyp.get('primary')
    if not isinstance(primary, dict):
        err('hypothesis primary missing')
    else:
        re_h = recompute_hyp_for_payload(payload, 'ensemble4_mean_prob')
        if primary.get('checks') != re_h['checks'] or primary.get('failed_checks') != re_h['failed_checks'] or primary.get('hypothesis_supported') != re_h['hypothesis_supported']:
            err('hypothesis primary mismatch with local recompute')
        expected_verdict = 'hypothesis_supported' if re_h['hypothesis_supported'] else 'hypothesis_not_supported'
        if hyp.get('verdict') != expected_verdict or hyp.get('hypothesis_supported') != re_h['hypothesis_supported']:
            err('hypothesis top-level verdict/supported mismatch')
    for obj_key in ['ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob', 'ensemble2_seed_mean']:
        sh = (hyp.get('secondary_descriptive') or {}).get(obj_key)
        if not isinstance(sh, dict):
            err(f'hypothesis secondary missing {obj_key}')
            continue
        re_h = recompute_hyp_for_payload(payload, obj_key)
        if sh.get('checks') != re_h['checks'] or sh.get('failed_checks') != re_h['failed_checks'] or sh.get('hypothesis_supported') != re_h['hypothesis_supported']:
            err(f'hypothesis secondary {obj_key} mismatch with local recompute')
    gate_statuses = {k: (gate.get('objects', {}).get(k, {}).get('status')) for k in ENSEMBLE_KEYS + ['ensemble2_seed_mean']}
    summary = {
        'ensemble4_threshold': float(payload.get('ensembles', {}).get('ensemble4_mean_prob', {}).get('threshold', -1.0)),
        'ensemble4_05_f1': float(payload.get('ensembles', {}).get('ensemble4_mean_prob', {}).get('target_05', {}).get('f1', -1.0)),
        'ensemble4_05_auroc': float(payload.get('ensembles', {}).get('ensemble4_mean_prob', {}).get('target_05', {}).get('auroc', -1.0)),
        'ensemble2_thresholds': {'437': t437, '438': t438, 'range': float(thr_info.get('range', -1.0))},
        'ensemble2_seed_mean_05_f1': float(e2.get('seed_mean', {}).get('target_05', {}).get('f1', -1.0)),
        'ensemble2_seed_mean_05_auroc': float(e2.get('seed_mean', {}).get('target_05', {}).get('auroc', -1.0)),
        'gate_statuses': gate_statuses,
        'hypothesis_verdict': hyp.get('verdict'),
        'hypothesis_supported': hyp.get('hypothesis_supported'),
        'only_gate_b_failed': hyp.get('only_gate_b_failed'),
        'consistency_ok': bool(consistency.get('ok')),
        'gate_hypothesis_reverified': bool(len(errors) == 0),
    }
    return {'ok': bool(len(errors) == 0), 'errors': errors[:50], 'summary': summary}


def run_node(tid, m):
    with QUEUE_LOCK:
        st = QueueStore(QUEUE)
        tasks = {x['id']: x for x in st.status()['plan']['tasks']}
        if tid not in tasks:
            if len(tasks) >= MAX_TASKS:
                raise RuntimeError(f'{tid}: absent and queue at MAX_TASKS={MAX_TASKS}')
            st.enqueue(task_obj(tid, m), OWNER)
            log(f'{tid}: enqueued')
        elif tasks[tid]['state'] in TERMINAL_STATES:
            st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for adapt ensemble evaluation wave')
            log(f'{tid}: requeued terminal task (was {tasks[tid]["state"]})')
        else:
            raise RuntimeError(f'{tid}: existing task state={tasks[tid]["state"]} is not terminal; refusing to reuse')
    while True:
        try:
            with QUEUE_LOCK:
                claim = st.claim_next(OWNER, GROUP, task_id=tid, lease_us=LEASE_US)
            break
        except Exception as exc:
            if 'capacity is occupied' not in str(exc):
                raise
            log(f'{tid}: capacity occupied, sleeping 5.0s before retry')
            time.sleep(5.0)
    log(f'{tid}: claimed on {claim["resource_id"]} (fence_epoch={claim["fence_epoch"]}, lease_expires_at_us={claim["lease_expires_at_us"]})')
    remote = f'{BASE}/{tid}'
    local = ARTIFACT_ROOT / tid
    local.mkdir(parents=True, exist_ok=True)
    rr = {
        'task_id': tid,
        'resource': m['resource'],
        'role': m['role'],
        'owner': OWNER,
        'group': GROUP,
        'base_remote': BASE,
        'lease': {'fence_epoch': claim.get('fence_epoch'), 'lease_expires_at_us': claim.get('lease_expires_at_us')},
        'evaluation': 'identical full four-member probability ensemble evaluation on this host; cross-host replica',
    }
    outcome = 'failed'
    detail = 'not completed'
    client = None
    sftp = None
    try:
        client = connect(m['resource'])
        client.get_transport().set_keepalive(30)
        setup_out = client.exec_command(f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/ckpts {remote}/data {remote}/out')[1].read()
        if client.exec_command(f'test -d {remote}/scripts && test -d {remote}/ckpts && test -d {remote}/data && test -d {remote}/out && echo OK')[1].read().decode('utf-8', 'replace').strip() != 'OK':
            raise RuntimeError('remote directory setup failed')
        sftp = client.open_sftp()
        upload_plan = [('scripts/mot17_proposal_calibration_adapt_ensemble_eval.py', EVAL_SCRIPT)]
        for spec in MEMBERS:
            upload_plan.append(('ckpts/' + spec['file'], ROOT / spec['source_artifact_rel']))
        for seq in SEQUENCES:
            for name in ('gt.txt', 'det.txt', 'seqinfo.ini'):
                upload_plan.append((f'data/{seq}/{name}', SOURCE_FILES[seq][name]))
        for rel, src in upload_plan:
            put(sftp, src, remote + '/' + rel)
        uploaded = {rel: int(sftp.stat(remote + '/' + rel).st_size) for rel, _ in upload_plan}
        sftp.close()
        sftp = None
        local_sha = {rel: sha256_file(src) for rel, src in upload_plan}
        remote_sha = remote_sha256(client, [remote + '/' + rel for rel, _ in upload_plan])
        remote_sha_rel = {rel: remote_sha.get(remote + '/' + rel) for rel, _ in upload_plan}
        mismatches = [rel for rel in local_sha if local_sha[rel] != remote_sha_rel.get(rel)]
        rr['upload_plan'] = {
            'files': list(local_sha.keys()),
            'file_count': len(local_sha),
            'remote_root': remote,
            'local_sha256': local_sha,
            'remote_sha256': remote_sha_rel,
            'sha_match': bool(len(mismatches) == 0),
            'mismatches': mismatches,
        }
        rr['uploaded_bytes'] = uploaded
        if mismatches:
            raise RuntimeError('upload sha256 mismatch: ' + ','.join(mismatches[:5]))
        cmd = (
            f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 '
            f'python3 -u scripts/mot17_proposal_calibration_adapt_ensemble_eval.py '
            f'--data-root data --ckpt-root ckpts --out out --device cuda:0'
        )
        rr['command'] = cmd
        _, out_stream, err_stream = client.exec_command(cmd)
        stdout = out_stream.read().decode('utf-8', 'replace')
        stderr = err_stream.read().decode('utf-8', 'replace')
        code = out_stream.channel.recv_exit_status()
        rr['returncode'] = code
        rr['stdout_tail'] = sanitize_text(stdout[-4000:])
        rr['stderr_tail'] = sanitize_text(stderr[-8000:])
        remote_out_names = []
        try:
            sftp = client.open_sftp()
            remote_out_names = sorted(sftp.listdir(remote + '/out'))
            rr['remote_out_file_count'] = len(remote_out_names)
            rr['remote_out_only_result_json'] = bool(remote_out_names == ['result.json'])
            rr['no_new_checkpoints_remote'] = bool(not any(n.endswith('.pt') for n in remote_out_names))
        except Exception as exc:
            rr['remote_out_check_error'] = sanitize_text(repr(exc))
            rr['remote_out_only_result_json'] = False
            rr['no_new_checkpoints_remote'] = False
        try:
            rsha = remote_sha256(client, [remote + '/out/result.json'])
            rr['remote_artifact_sha256'] = {'result.json': rsha.get(remote + '/out/result.json')}
        except Exception as exc:
            rr['remote_artifact_sha256'] = {}
            rr.setdefault('remote_hash_errors', []).append(sanitize_text(repr(exc)))
        if sftp is None:
            sftp = client.open_sftp()
        try:
            sftp.get(remote + '/out/result.json', str(local / 'result.json'))
        except IOError:
            rr.setdefault('missing', []).append('result.json')
        sftp.close()
        sftp = None
        local_out_shas = {}
        if (local / 'result.json').exists():
            local_out_shas['result.json'] = sha256_file(local / 'result.json')
        rr['local_artifact_sha256'] = local_out_shas
        dl = {
            'remote_sha256': (rr.get('remote_artifact_sha256') or {}).get('result.json'),
            'local_sha256': local_out_shas.get('result.json'),
            'match': bool((rr.get('remote_artifact_sha256') or {}).get('result.json') and (rr.get('remote_artifact_sha256') or {}).get('result.json') == local_out_shas.get('result.json')),
            'relative_path': f'{ARTIFACT_REL}/{tid}/result.json',
        }
        rr['download_sha_check'] = {'result.json': dl}
        if (local / 'result.json').exists():
            payload = load_json(local / 'result.json')
            verification = verify_local_result(local, payload, tid)
        else:
            verification = {'ok': False, 'errors': ['result.json missing after download'], 'summary': {}}
        if not dl['match']:
            verification.setdefault('errors', []).append('downloaded result.json sha256 differs from remote sha256')
            verification['ok'] = False
        if not (rr.get('remote_out_only_result_json') and rr.get('no_new_checkpoints_remote')):
            verification.setdefault('errors', []).append('remote out directory is not exactly result.json')
            verification['ok'] = False
        rr['verification'] = verification
        if code == 0 and verification['ok']:
            outcome = 'done'
            detail = f'returncode=0; verification_ok=true; result_sha256={local_out_shas.get("result.json")}'
        else:
            outcome = 'failed'
            detail = sanitize_text(f'returncode={code}; verification_errors={"; ".join(verification.get("errors", []))[:400]}')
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
                rr['remote_cleanup'] = sanitize_text(cleaned)
                try:
                    client.exec_command(f'rmdir {BASE} 2>/dev/null || true')[1].read()
                except Exception:
                    pass
                absent = client.exec_command(f'test ! -e {remote} && echo REMOTE_ABSENT')[1].read().decode('utf-8', 'replace').strip()
                rr['remote_absent_after_cleanup'] = bool(absent == 'REMOTE_ABSENT')
                base_absent = client.exec_command(f'test ! -e {BASE} && echo BASE_ABSENT')[1].read().decode('utf-8', 'replace').strip()
                rr['base_absent_after_task_cleanup'] = bool(base_absent == 'BASE_ABSENT')
                if not (cleaned == 'REMOTE_CLEANED' and rr['remote_absent_after_cleanup']):
                    outcome = 'failed'
                    detail = sanitize_text(detail + '; remote_cleanup_failed')
            except Exception as exc:
                rr['remote_cleanup_error'] = sanitize_text(repr(exc))
                rr['remote_absent_after_cleanup'] = False
                outcome = 'failed'
                detail = sanitize_text(detail + '; remote_cleanup_error')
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
        log(f'{tid}: safe_run exception {sanitize_text(repr(exc))}')
        return {'task_id': tid, 'resource': m['resource'], 'role': m['role'], 'returncode': -1, 'error': sanitize_text(repr(exc))}


def remote_final_tmp_check(resource):
    client = None
    try:
        client = connect(resource)
        client.get_transport().set_keepalive(30)
        cmd = f'rmdir {BASE} 2>/dev/null || true; if [ ! -e {BASE} ]; then echo BASE_ABSENT; else echo BASE_REMAINS; fi'
        out = client.exec_command(cmd, timeout=30)[1].read().decode('utf-8', 'replace').strip()
        return {
            'resource': resource,
            'base_remote': BASE,
            'output': sanitize_text(out),
            'base_absent': bool('BASE_ABSENT' in out),
        }
    except Exception as exc:
        return {'resource': resource, 'base_remote': BASE, 'base_absent': False, 'error': sanitize_text(repr(exc))}
    finally:
        if client is not None:
            try:
                client.close()
            except Exception:
                pass


def deterministic_view(payload):
    view = json.loads(json.dumps(payload))
    for key in ('timing', 'device', 'device_info'):
        view.pop(key, None)
    return view


def deterministic_digest(payload):
    canonical = json.dumps(deterministic_view(payload), sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    return hashlib.sha256(canonical.encode('utf-8')).hexdigest()


def compare_results(a, b):
    diffs = []
    stats = {'numeric_comparisons': 0, 'numeric_mismatch_count': 0, 'max_abs_diff': 0.0, 'other_comparisons': 0, 'other_mismatch_count': 0}

    def rec(x, y, path):
        if isinstance(x, dict) and isinstance(y, dict):
            if set(x.keys()) != set(y.keys()):
                stats['other_mismatch_count'] += 1
                diffs.append({'path': path, 'kind': 'key_set_mismatch', 'a_keys': sorted(set(x.keys()) - set(y.keys()))[:5], 'b_keys': sorted(set(y.keys()) - set(x.keys()))[:5]})
                return
            for k in x:
                rec(x[k], y[k], path + '.' + str(k))
        elif isinstance(x, list) and isinstance(y, list):
            if len(x) != len(y):
                stats['other_mismatch_count'] += 1
                diffs.append({'path': path, 'kind': 'length_mismatch', 'a_len': len(x), 'b_len': len(y)})
                return
            for i, (xi, yi) in enumerate(zip(x, y)):
                rec(xi, yi, path + '[' + str(i) + ']')
        elif isinstance(x, (int, float)) and not isinstance(x, bool) and isinstance(y, (int, float)) and not isinstance(y, bool):
            d = abs(float(x) - float(y))
            stats['numeric_comparisons'] += 1
            if d > stats['max_abs_diff']:
                stats['max_abs_diff'] = d
            if d > 0.0:
                stats['numeric_mismatch_count'] += 1
                if len(diffs) < 20:
                    diffs.append({'path': path, 'kind': 'numeric_mismatch', 'a': x, 'b': y, 'abs_diff': d})
        else:
            stats['other_comparisons'] += 1
            if x != y:
                stats['other_mismatch_count'] += 1
                if len(diffs) < 20:
                    diffs.append({'path': path, 'kind': 'value_mismatch', 'a': repr(x)[:200], 'b': repr(y)[:200]})

    rec(deterministic_view(a), deterministic_view(b), '$')
    return {
        'digest_a': deterministic_digest(a),
        'digest_b': deterministic_digest(b),
        'digests_match': bool(deterministic_digest(a) == deterministic_digest(b)),
        'all_equal': bool(len(diffs) == 0),
        'stats': stats,
        'diff_samples': diffs,
        'ignored_for_cross_host_equality': ['timing', 'device', 'device_info'],
    }


def build_evidence_verification(runs):
    per_run = []
    for e in runs:
        tid = e['task_id']
        rr = e.get('runner_result') or {}
        xcheck = (rr.get('download_sha_check') or {}).get('result.json', {})
        remote_sha = (rr.get('remote_artifact_sha256') or {}).get('result.json')
        local_rr_sha = (rr.get('local_artifact_sha256') or {}).get('result.json')
        rj_local_sha = e.get('result_sha256')
        rj_match = bool(rj_local_sha) and rj_local_sha == remote_sha == local_rr_sha == xcheck.get('local_sha256') and xcheck.get('match') is True and xcheck.get('remote_sha256') == remote_sha
        upload = rr.get('upload_plan') or {}
        upload_ok = bool(upload.get('sha_match') is True and upload.get('local_sha256') == upload.get('remote_sha256'))
        local_up = upload.get('local_sha256') or {}
        remote_up = upload.get('remote_sha256') or {}
        ckpt_uploads = {}
        for spec in MEMBERS:
            rel = 'ckpts/' + spec['file']
            ckpt_uploads[spec['member_id']] = {
                'relative_path': rel,
                'expected_sha256': spec['sha256'],
                'local_sha256': local_up.get(rel),
                'remote_sha256': remote_up.get(rel),
                'match': bool(local_up.get(rel) == spec['sha256'] and remote_up.get(rel) == spec['sha256']),
            }
        cleanup_ok = bool(rr.get('remote_cleanup') == 'REMOTE_CLEANED' and rr.get('remote_absent_after_cleanup') is True)
        release_ok = bool((rr.get('released') or {}).get('outcome') == 'done')
        ver_ok = bool((rr.get('verification') or {}).get('ok') is True)
        returncode_zero = bool(e.get('returncode') == 0)
        no_new_ckpts = bool(rr.get('no_new_checkpoints_remote') is True and rr.get('remote_out_only_result_json') is True)
        per_run.append({
            'task_id': tid,
            'resource': e.get('resource'),
            'role': e.get('role'),
            'owner': OWNER,
            'returncode': e.get('returncode'),
            'returncode_zero': returncode_zero,
            'result_json': {
                'relative_path': f'{ARTIFACT_REL}/{tid}/result.json',
                'bytes': e.get('result_bytes'),
                'local_sha256': rj_local_sha,
                'remote_sha256': remote_sha,
                'download_check_local_sha256': local_rr_sha,
                'match': bool(rj_match),
            },
            'upload_plan': {
                'file_count': upload.get('file_count'),
                'files': upload.get('files'),
                'sha_match': upload_ok,
            },
            'checkpoint_uploads': ckpt_uploads,
            'all_checkpoint_uploads_match': bool(all(c['match'] for c in ckpt_uploads.values())),
            'remote_out_only_result_json': bool(rr.get('remote_out_only_result_json')),
            'remote_out_file_count': rr.get('remote_out_file_count'),
            'no_new_checkpoints_remote': no_new_ckpts,
            'remote_cleanup': rr.get('remote_cleanup'),
            'remote_absent_after_cleanup': rr.get('remote_absent_after_cleanup'),
            'base_absent_after_task_cleanup': rr.get('base_absent_after_task_cleanup'),
            'released': rr.get('released'),
            'release_ok': release_ok,
            'verification_ok': ver_ok,
            'verification_errors': (rr.get('verification') or {}).get('errors', []),
            'gate_hypothesis_reverified': bool((rr.get('verification') or {}).get('summary', {}).get('gate_hypothesis_reverified')),
            'runner_exception': rr.get('exception'),
            'cleanup_ok': cleanup_ok,
        })
    all_returncodes_zero = all(x['returncode_zero'] for x in per_run)
    all_remote_local_sha_match = all(x['result_json']['match'] for x in per_run)
    all_upload_sha_match = all(x['upload_plan']['sha_match'] for x in per_run)
    all_checkpoint_uploads_match = all(x['all_checkpoint_uploads_match'] for x in per_run)
    all_no_new_ckpts = all(x['no_new_checkpoints_remote'] for x in per_run)
    all_cleanup_ok = all(x['cleanup_ok'] for x in per_run)
    all_release_ok = all(x['release_ok'] for x in per_run)
    all_ok = bool(
        len(per_run) == len(TASKS) and all_returncodes_zero and all_remote_local_sha_match and all_upload_sha_match
        and all_checkpoint_uploads_match and all_no_new_ckpts and all_cleanup_ok and all_release_ok
        and all(x['verification_ok'] and x['gate_hypothesis_reverified'] for x in per_run)
    )
    return {
        'all_runs_returncode_zero': all_returncodes_zero,
        'all_remote_local_result_sha_match': all_remote_local_sha_match,
        'all_upload_sha_match': all_upload_sha_match,
        'all_checkpoint_uploads_match_expected_sha256': all_checkpoint_uploads_match,
        'all_no_new_checkpoints_saved_remote': all_no_new_ckpts,
        'all_remote_tmp_task_cleanup_verified': all_cleanup_ok,
        'all_queue_releases_ok': all_release_ok,
        'all_ok': all_ok,
        'per_run': per_run,
    }


def build_single_member_reproduction(canonical, refs):
    expected_members = refs.get('expected_members_metrics', {})
    expected_raw = refs.get('expected_raw_metrics', {})
    tolerance = 1e-12
    diffs_all = []
    per_member = {}
    all_match = True
    for spec in MEMBERS:
        mid = spec['member_id']
        seqs_out = {}
        member_match = True
        for seq in SEQUENCES:
            exp = expected_members.get(mid, {}).get(seq, {})
            rec = canonical['members'][mid]['holdout'][seq]['metrics']
            abs_diffs = {}
            for k in CORE_METRIC_KEYS:
                if k not in exp or k not in rec:
                    abs_diffs[k] = None
                    continue
                abs_diffs[k] = float(abs(float(rec[k]) - float(exp[k])))
            seq_match = bool(len(exp) > 0 and all(v is not None and v <= tolerance for v in abs_diffs.values()))
            if not seq_match:
                member_match = False
                bad = {k: {'aggregate': exp.get(k), 'recomputed': rec.get(k), 'abs_diff': abs_diffs.get(k)} for k in CORE_METRIC_KEYS if abs_diffs.get(k) is None or abs_diffs[k] > tolerance}
                diffs_all.append({'scope': 'single_member', 'member': mid, 'sequence': seq, 'diffs': bad})
            seqs_out[seq] = {
                'expected_from_aggregate': exp,
                'recomputed': rec,
                'abs_diffs': abs_diffs,
                'max_abs_diff': max([v for v in abs_diffs.values() if v is not None], default=None),
                'match': seq_match,
            }
        all_match = all_match and member_match
        per_member[mid] = {
            'member_id': mid,
            'seed': spec['seed'],
            'variant': spec['variant'],
            'all_sequences_match': bool(member_match),
            'sequences': seqs_out,
        }
    raw_out = {}
    raw_all = True
    for seq in SEQUENCES:
        exp = expected_raw.get(seq, {})
        rec = canonical['raw_baseline']['holdout'][seq]['metrics']
        abs_diffs = {k: float(abs(float(rec[k]) - float(exp[k]))) for k in CORE_METRIC_KEYS if k in exp and k in rec}
        seq_match = bool(len(abs_diffs) == len(CORE_METRIC_KEYS) and all(v <= tolerance for v in abs_diffs.values()))
        if not seq_match:
            raw_all = False
            bad = {k: {'aggregate': exp.get(k), 'recomputed': rec.get(k), 'abs_diff': abs_diffs.get(k)} for k in CORE_METRIC_KEYS if abs_diffs.get(k) is None or abs_diffs[k] > tolerance}
            diffs_all.append({'scope': 'raw_baseline', 'sequence': seq, 'diffs': bad})
        raw_out[seq] = {'expected_from_aggregate': exp, 'recomputed': rec, 'abs_diffs': abs_diffs, 'match': seq_match}
    quoted_mean_rep = {}
    quoted_mean_all = True
    for variant in ('adapt150', 'adapt350'):
        vout = {}
        for seq in SEQUENCES:
            recs = [canonical['members'][mid]['holdout'][seq]['metrics'] for mid in MEMBER_IDS if canonical['members'][mid]['variant'] == variant]
            means = {k: float(sum(float(m[k]) for m in recs) / len(recs)) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold')}
            quoted = refs.get('agg_seed_mean_head', {}).get(variant, {}).get(seq, {})
            diffs = {}
            for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc'):
                if k in quoted:
                    diffs[k] = float(abs(means[k] - float(quoted[k])))
            seq_match = bool(len(diffs) == 5 and all(v <= tolerance for v in diffs.values()))
            quoted_mean_all = quoted_mean_all and seq_match
            if not seq_match:
                diffs_all.append({'scope': 'single_member_seed_mean', 'variant': variant, 'sequence': seq, 'diffs': diffs, 'quoted': {k: quoted.get(k) for k in diffs}, 'recomputed_mean': {k: means[k] for k in diffs}})
            vout[seq] = {
                'recomputed_mean_f1': means['f1'],
                'quoted_seed_mean_f1': quoted.get('f1'),
                'delta_f1': None if quoted.get('f1') is None else float(means['f1'] - float(quoted['f1'])),
                'recomputed_mean_auroc': means['auroc'],
                'quoted_seed_mean_auroc': quoted.get('auroc'),
                'delta_auroc': None if quoted.get('auroc') is None else float(means['auroc'] - float(quoted['auroc'])),
                'abs_diffs': diffs,
                'match': seq_match,
            }
        quoted_mean_rep[variant] = vout
    return {
        'note': 'Single-member metrics recomputed in this same run with each checkpoint stored temperature and stored threshold, compared to the SHA-verified published adapt aggregate (and public evidence). Differences, if any, are listed explicitly.',
        'tolerance': tolerance,
        'per_member': per_member,
        'raw_baseline_reproduction': {'per_sequence': raw_out, 'all_sequences_match': bool(raw_all)},
        'quoted_adapt_seed_mean_reproduction': {'per_variant': quoted_mean_rep, 'all_match': bool(quoted_mean_all)},
        'all_within_tolerance': bool(all_match and raw_all and quoted_mean_all),
        'differences': diffs_all,
    }


def build_quoted_comparison(canonical, refs):
    q = refs['agg_quotes']
    a150 = q['adapt150_05_head_seed_mean']
    a350 = q['adapt350_05_head_seed_mean']
    raw05 = q['raw_05_baseline']
    seen_quoted = refs.get('seen_head_seed_mean_by_variant', {})
    out = {}
    for obj_key in ENSEMBLE_KEYS + ['ensemble2_seed_mean']:
        if obj_key == 'ensemble2_seed_mean':
            summary = canonical['ensemble2_summary']['seed_mean']
            threshold = float(canonical['ensemble2_summary']['thresholds']['mean'])
            threshold_detail = {'mean_of_two_seed_thresholds': threshold, 'per_seed': canonical['ensemble2_summary']['thresholds']['per_seed'], 'range': canonical['ensemble2_summary']['thresholds']['range']}
        else:
            summary = canonical['ensembles'][obj_key]
            threshold = float(summary['threshold'])
            threshold_detail = {'threshold': threshold}
        t05 = summary['target_05']
        seen = summary['seen']
        seen_per_seq = {}
        for s in SEEN_SEQUENCES:
            m = seen[s]
            raws = refs['agg_raw_per_sequence'][s]
            q150 = seen_quoted.get('adapt150', {}).get(s, {}).get('f1')
            q350 = seen_quoted.get('adapt350', {}).get(s, {}).get('f1')
            seen_per_seq[s] = {
                'recomputed_f1': float(m['f1']),
                'raw_f1': float(raws['f1']),
                'delta_f1_minus_raw': float(m['f1'] - raws['f1']),
                'recomputed_auroc': float(m['auroc']),
                'raw_auroc': float(raws['auroc']),
                'delta_auroc_minus_raw': float(m['auroc'] - raws['auroc']),
                'quoted_adapt150_seed_mean_f1': q150,
                'delta_f1_minus_adapt150': None if q150 is None else float(m['f1'] - q150),
                'quoted_adapt350_seed_mean_f1': q350,
                'delta_f1_minus_adapt350': None if q350 is None else float(m['f1'] - q350),
            }
        m10 = seen['MOT17-10-FRCNN']
        raw10 = refs['agg_raw_per_sequence']['MOT17-10-FRCNN']['f1']
        q150_10 = seen_quoted.get('adapt150', {}).get('MOT17-10-FRCNN', {}).get('f1')
        q350_10 = seen_quoted.get('adapt350', {}).get('MOT17-10-FRCNN', {}).get('f1')
        out[obj_key] = {
            'threshold': threshold_detail,
            'target_05': {
                'recomputed_f1': float(t05['f1']),
                'quoted_adapt150_f1': a150['f1'],
                'quoted_adapt350_f1': a350['f1'],
                'min_quoted_f1': min(a150['f1'], a350['f1']),
                'delta_f1_minus_adapt150': float(t05['f1'] - a150['f1']),
                'delta_f1_minus_adapt350': float(t05['f1'] - a350['f1']),
                'delta_f1_minus_min_quoted': float(t05['f1'] - min(a150['f1'], a350['f1'])),
                'recomputed_auroc': float(t05['auroc']),
                'quoted_adapt150_auroc': a150['auroc'],
                'quoted_adapt350_auroc': a350['auroc'],
                'delta_auroc_minus_adapt150': float(t05['auroc'] - a150['auroc']),
                'delta_auroc_minus_adapt350': float(t05['auroc'] - a350['auroc']),
                'raw_f1': raw05['f1'],
                'delta_f1_minus_raw': float(t05['f1'] - raw05['f1']),
                'raw_auroc': raw05['auroc'],
                'delta_auroc_minus_raw': float(t05['auroc'] - raw05['auroc']),
            },
            'seen10': {
                'recomputed_f1': float(m10['f1']),
                'raw_f1': float(raw10),
                'delta_f1_minus_raw': float(m10['f1'] - raw10),
                'quoted_adapt150_seed_mean_f1': q150_10,
                'delta_f1_minus_adapt150': None if q150_10 is None else float(m10['f1'] - q150_10),
                'quoted_adapt350_seed_mean_f1': q350_10,
                'delta_f1_minus_adapt350': None if q350_10 is None else float(m10['f1'] - q350_10),
            },
            'seen_per_sequence': seen_per_seq,
        }
    return out


def sync_hypothesis_gate_fields(hyp, gate_objects):
    primary = hyp['primary']
    g = gate_objects['ensemble4_mean_prob']
    primary['gate_all_checks_pass'] = g['all_checks_pass']
    primary['gate_status'] = g['status']
    primary['gate_admission_label'] = g['admission_label']
    primary['gate_failed_checks'] = list(g['failed_checks'])
    primary['only_gate_b_failed'] = bool(g['failed_checks'] == ['b_target_05_holdout_auroc_ge_raw'])
    hyp['gate_status'] = g['status']
    hyp['gate_admission_label'] = g['admission_label']
    hyp['gate_all_checks_pass'] = g['all_checks_pass']
    hyp['gate_failed_checks'] = list(g['failed_checks'])
    hyp['only_gate_b_failed'] = primary['only_gate_b_failed']
    for obj_key in ['ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob', 'ensemble2_seed_mean']:
        if obj_key in hyp.get('secondary_descriptive', {}) and obj_key in gate_objects:
            sec = hyp['secondary_descriptive'][obj_key]
            gg = gate_objects[obj_key]
            sec['gate_all_checks_pass'] = gg['all_checks_pass']
            sec['gate_status'] = gg['status']
            sec['gate_admission_label'] = gg['admission_label']
            sec['gate_failed_checks'] = list(gg['failed_checks'])
            sec['only_gate_b_failed'] = bool(gg['failed_checks'] == ['b_target_05_holdout_auroc_ge_raw'])
    return hyp


def build_aggregate(payloads_by_tid, runs, refs, probes, queue_initial, queue_final_status, remote_final, wall_seconds, started_unix, artifact_meta):
    canonical = payloads_by_tid.get('mot17-target-presence-wide-gpuhub-a-20270101')
    payload_pair = [payloads_by_tid[tid] for tid in TASKS if tid in payloads_by_tid]
    evidence = build_evidence_verification(runs)
    cross = compare_results(payload_pair[0], payload_pair[1]) if len(payload_pair) == 2 else {'all_equal': False, 'digests_match': False, 'error': 'fewer than two payloads'}
    prov = refs['checkpoint_provenance']
    checkpoint_prov_ok = bool(prov.get('all_match'))
    consistency_ok = bool(canonical and canonical.get('consistency', {}).get('ok') is True)
    checkpoint_validation_ok = bool(canonical and canonical.get('checkpoint_validation', {}).get('all_sha256_match') is True and canonical.get('checkpoint_validation', {}).get('all_metadata_match') is True)
    path_scan_ok = bool(canonical and canonical.get('path_scan', {}).get('ok') is True)
    integrity = bool(
        canonical is not None and len(payload_pair) == 2 and evidence['all_ok'] and cross.get('all_equal')
        and consistency_ok and checkpoint_prov_ok and checkpoint_validation_ok and path_scan_ok
    )
    gate_source = json.loads(json.dumps(canonical['gate'])) if canonical else {'objects': {}, 'summary': {}}
    gate_source['integrity_precondition_verified'] = integrity
    for obj_key, g in list(gate_source.get('objects', {}).items()):
        g['integrity_precondition_verified'] = integrity
        if integrity:
            g['status_effective'] = g['status']
            g['admission_label_effective'] = g['admission_label']
            g['recommend_advisory_comparison_effective'] = g['recommend_advisory_comparison']
            g['failed_checks_with_integrity'] = list(g['failed_checks'])
        else:
            g['status_effective'] = 'diagnostic_only'
            g['admission_label_effective'] = 'diagnostic'
            g['recommend_advisory_comparison_effective'] = False
            g['failed_checks_with_integrity'] = list(g['failed_checks']) + ['integrity_precondition']
        g['status'] = g['status_effective']
        g['admission_label'] = g['admission_label_effective']
        g['recommend_advisory_comparison'] = g['recommend_advisory_comparison_effective']
    gate_source['summary'] = {
        k: {
            'status': v['status_effective'],
            'admission_label': v['admission_label_effective'],
            'failed_checks': v['failed_checks_with_integrity'],
            'all_checks_pass': bool(v['all_checks_pass'] and integrity),
            'recommend_advisory_comparison': bool(v['recommend_advisory_comparison_effective']),
        } for k, v in gate_source.get('objects', {}).items()
    }
    gate_source['raw_baseline_note'] = 'Raw baseline threshold 0.62 selected on merged five-sequence calib; 05 metrics cover [501,837] only. Raw values recomputed and verified against SHA-verified published adapt aggregate.'
    agg_hyp = json.loads(json.dumps(canonical['hypothesis'])) if canonical else {'hypothesis_supported': False}
    if canonical:
        agg_hyp['integrity_precondition_verified'] = integrity
        agg_hyp = sync_hypothesis_gate_fields(agg_hyp, gate_source['objects'])
        if not integrity:
            agg_hyp['pareto_bridge_note'] = sanitize_text(agg_hyp.get('pareto_bridge_note', '') + ' Integrity precondition failed; status forced to diagnostic-only.')
    single_rep = build_single_member_reproduction(canonical, refs) if canonical else {}
    quoted_comparison = build_quoted_comparison(canonical, refs) if canonical else {}
    raw_q = canonical.get('quoted_references', {}) if canonical else {}
    quote_agreement_errors = []
    if canonical:
        quote_agreement_errors = compare_expected_actual(QUOTED_EXPECTED['adapt150_05_head_seed_mean'], raw_q.get('adapt150_05_head_seed_mean', {}), 'remote.quoted.adapt150')
        quote_agreement_errors += compare_expected_actual(QUOTED_EXPECTED['adapt350_05_head_seed_mean'], raw_q.get('adapt350_05_head_seed_mean', {}), 'remote.quoted.adapt350')
        quote_agreement_errors += compare_expected_actual(QUOTED_EXPECTED['adapt350_05_head_per_seed'], raw_q.get('adapt350_05_head_per_seed', {}), 'remote.quoted.adapt350_per_seed')
        quote_agreement_errors += compare_expected_actual(QUOTED_EXPECTED['adapt150_05_head_per_seed'], raw_q.get('adapt150_05_head_per_seed', {}), 'remote.quoted.adapt150_per_seed')
        quote_agreement_errors += compare_expected_actual(QUOTED_EXPECTED['raw_05_baseline'], raw_q.get('raw_05_baseline', {}), 'remote.quoted.raw05')
        if abs(float(raw_q.get('raw_seen10_f1', -1.0)) - QUOTED_EXPECTED['raw_seen10_f1']) > 1e-12:
            quote_agreement_errors.append('remote.quoted.raw_seen10_f1 mismatch')
    quoted_references_agg = {
        'source_artifact': SOURCE_AGG_REL,
        'source_sha256': refs.get('agg_sha', EXPECTED_SOURCE_AGG_SHA256),
        'source_sha256_expected': EXPECTED_SOURCE_AGG_SHA256,
        'public_evidence_path': PUBLIC_EVIDENCE_REL,
        'public_evidence_sha256': refs.get('ev_sha', EXPECTED_PUBLIC_EVIDENCE_SHA256),
        'public_evidence_sha256_expected': EXPECTED_PUBLIC_EVIDENCE_SHA256,
        'public_checkpoint_manifest_path': PUBLIC_MANIFEST_REL,
        'public_commit_expected': EXPECTED_PUBLIC_COMMIT,
        'public_commit_observed': prov.get('public_manifest', {}).get('commit_observed'),
        'adapt150_05_head_seed_mean': refs['agg_quotes']['adapt150_05_head_seed_mean'],
        'adapt350_05_head_seed_mean': refs['agg_quotes']['adapt350_05_head_seed_mean'],
        'adapt150_05_head_per_seed': refs['agg_quotes']['adapt150_05_head_per_seed'],
        'adapt350_05_head_per_seed': refs['agg_quotes']['adapt350_05_head_per_seed'],
        'seen_holdout_head_seed_mean_by_variant': refs.get('seen_head_seed_mean_by_variant'),
        'raw_05_baseline': refs['agg_quotes']['raw_05_baseline'],
        'raw_seen10_f1': refs['agg_quotes']['raw_seen10_f1'],
        'raw_per_sequence': refs.get('agg_raw_per_sequence'),
        'hypothesis_constants': QUOTED_EXPECTED['hypothesis_constants'],
        'remote_quoted_references_match_aggregate': bool(len(quote_agreement_errors) == 0),
        'remote_quoted_references_errors': quote_agreement_errors,
        'scope_caveat': 'Quoted adapt150/adapt350 seed means come from the SHA-verified published adapt aggregate/public evidence and were recomputed for single-member references in this run. Old four-seed completely held-out 05 all-837 values are historical context only and are not directly comparable to this [501,837] protocol.',
    }
    qfinal_leases = queue_final_status.get('leases', []) if queue_final_status else []
    our_leases = [lease for lease in qfinal_leases if lease.get('owner') == OWNER]
    tasks_now = {t['id']: t for t in (queue_final_status or {}).get('plan', {}).get('tasks', [])}
    our_tasks = [{'id': tid, 'state': tasks_now.get(tid, {}).get('state'), 'owner': tasks_now.get(tid, {}).get('owner'), 'assignee': tasks_now.get(tid, {}).get('assignee')} for tid in TASKS]
    queue_final = {
        'digest': (queue_final_status or {}).get('digest'),
        'revision': (queue_final_status or {}).get('plan', {}).get('revision'),
        'leases': qfinal_leases,
        'lease_count': len(qfinal_leases),
        'leases_empty': bool(len(qfinal_leases) == 0),
        'our_leases': our_leases,
        'leases_clear_of_owner': bool(len(our_leases) == 0),
        'our_tasks': our_tasks,
        'our_tasks_all_terminal': bool(all(t['state'] in TERMINAL_STATES for t in our_tasks)),
        'task_count': len((queue_final_status or {}).get('plan', {}).get('tasks', [])),
    }
    remote_final_ok = bool(remote_final and all(x.get('base_absent') is True for x in remote_final))
    queue_ok = bool(queue_initial.get('leases_empty') is True and queue_final['leases_empty'] and queue_final['leases_clear_of_owner'] and queue_final['our_tasks_all_terminal'])
    wave_ok = bool(integrity and remote_final_ok and queue_ok)
    runs_out = []
    for e in runs:
        tid = e['task_id']
        rr = e.get('runner_result') or {}
        runs_out.append({
            'task_id': tid,
            'resource': e.get('resource'),
            'role': e.get('role'),
            'owner': OWNER,
            'returncode': e.get('returncode'),
            'result_relative_path': f'{ARTIFACT_REL}/{tid}/result.json',
            'runner_result_relative_path': f'{ARTIFACT_REL}/{tid}/runner_result.json',
            'result_bytes': e.get('result_bytes'),
            'result_sha256': e.get('result_sha256'),
            'runner_result_sha256': e.get('runner_result_sha256'),
            'result_deterministic_sha256': deterministic_digest(payloads_by_tid[tid]) if tid in payloads_by_tid else None,
            'verification_summary': rr.get('verification', {}).get('summary'),
            'released': rr.get('released'),
        })
    checklist = []
    for item, ok in [
        ('initial_queue_leases_empty', queue_initial.get('leases_empty') is True),
        ('gpuhub_a_and_b_probed_ready', bool(probes.get('gpuhub-a', {}).get('probe_ok') and probes.get('gpuhub-b', {}).get('probe_ok'))),
        ('checkpoint_sha_and_bytes_provenance_all_match', checkpoint_prov_ok),
        ('source_and_public_evidence_hashes_match', bool(refs.get('agg_sha_match') and refs.get('ev_sha_match'))),
        ('both_runs_returncode_zero', evidence['all_runs_returncode_zero']),
        ('all_upload_sha_match', evidence['all_upload_sha_match']),
        ('all_checkpoint_uploads_match_expected_sha256', evidence['all_checkpoint_uploads_match_expected_sha256']),
        ('all_remote_local_result_sha_match', evidence['all_remote_local_result_sha_match']),
        ('no_new_checkpoints_saved_remote', evidence['all_no_new_checkpoints_saved_remote']),
        ('cross_host_results_identical', bool(cross.get('all_equal'))),
        ('per_sequence_consistency_ok', consistency_ok),
        ('gate_and_hypothesis_reverified', bool(integrity and evidence['all_ok'])),
        ('single_member_and_raw_reproduction_within_tolerance', bool(single_rep.get('all_within_tolerance'))),
        ('remote_tmp_final_cleanup_verified', remote_final_ok),
        ('final_queue_leases_empty_and_tasks_terminal', queue_ok),
    ]:
        checklist.append({'item': item, 'ok': bool(ok)})
    agg = {
        'schema': AGG_SCHEMA,
        'wave': WAVE,
        'owner': OWNER,
        'group': GROUP,
        'status': 'done' if wave_ok else 'failed',
        'wave_ok': bool(wave_ok),
        'mode': 'evaluation_only',
        'primary_object': 'ensemble4_mean_prob',
        'secondary_objects': ['ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob'],
        'advisory_conclusion': {
            'primary_object': 'ensemble4_mean_prob',
            'primary_gate_status': gate_source['objects'].get('ensemble4_mean_prob', {}).get('status'),
            'primary_admission_label': gate_source['objects'].get('ensemble4_mean_prob', {}).get('admission_label'),
            'primary_hypothesis_supported': agg_hyp.get('hypothesis_supported'),
            'primary_hypothesis_verdict': agg_hyp.get('verdict'),
            'primary_gate_failed_checks': gate_source['objects'].get('ensemble4_mean_prob', {}).get('failed_checks'),
            'primary_only_gate_b_failed': agg_hyp.get('primary', {}).get('only_gate_b_failed'),
            'primary_descriptive_pareto_bridge_holds': agg_hyp.get('descriptive_pareto_bridge_holds'),
            'pareto_bridge_note': agg_hyp.get('pareto_bridge_note'),
            'ensemble2_seed_mean_gate_status': gate_source['objects'].get('ensemble2_seed_mean', {}).get('status'),
            'ensemble2_seed_mean_admission_label': gate_source['objects'].get('ensemble2_seed_mean', {}).get('admission_label'),
            'ensemble2_seed_mean_failed_checks': gate_source['objects'].get('ensemble2_seed_mean', {}).get('failed_checks'),
            'note': 'Admission recommendation only if all predeclared gate checks (a)-(e) pass with integrity; hypothesis_supported is reported separately and does not override the gate. Descriptive single fixed split, two seeds, effect-free.',
        },
        'artifact_root': ARTIFACT_REL,
        'config': {
            'task_ids': list(TASKS),
            'resources': {tid: m['resource'] for tid, m in TASKS.items()},
            'roles': {tid: m['role'] for tid, m in TASKS.items()},
            'base_remote': BASE,
            'artifact_root': ARTIFACT_REL,
            'owner': OWNER,
            'group': GROUP,
            'threshold_rule': 'macro_f1_calib_5seq',
            'raw_threshold': 0.62,
            'threshold_grid': {'min': 0.05, 'max': 1.0, 'step': 0.01, 'points': 101},
            'member_definitions': [{
                'member_id': m['member_id'], 'seed': m['seed'], 'variant': m['variant'],
                'source_artifact': m['source_artifact_rel'], 'published_public_path': m['published_public_path'],
                'file': m['file'], 'sha256': m['sha256'], 'bytes': m['bytes'],
                'temperature': m['temperature'], 'threshold': m['threshold'], 'raw_threshold': m['raw_threshold'],
            } for m in MEMBERS],
            'member_probability_formula': 'p_m = sigmoid(logit_m / T_m), T_m = stored checkpoint temperature; no member temperature refit and no ensemble temperature fit',
            'ensemble_objects': ENSEMBLE_MEMBERS,
            'ensemble_combination': 'equal-weight arithmetic mean of member probabilities',
            'calib_split': {seq: list(CALIB_SPLITS[seq]) for seq in CALIB_SEQUENCES},
            'holdout_split': {seq: list(HOLDOUT_SPLITS[seq]) for seq in SEQUENCES},
            'target_05_calib_frames': list(CALIB_SPLITS[TARGET_SEQUENCE]),
            'target_05_holdout_frames': list(HOLDOUT_SPLITS[TARGET_SEQUENCE]),
            'dual_host_mode': 'gpuhub-a and gpuhub-b each run the identical full four-member evaluation; cross-host equality verified',
            'no_training': True, 'no_new_checkpoint': True, 'no_manifest_mutation': True, 'no_github_action': True,
        },
        'predeclared_design': canonical.get('predeclared_design') if canonical else None,
        'normalization': canonical.get('normalization') if canonical else None,
        'proposal_matching': canonical.get('proposal_matching') if canonical else None,
        'data_provenance': canonical.get('data_provenance') if canonical else None,
        'checkpoint_provenance': prov,
        'checkpoints': canonical.get('checkpoints') if canonical else None,
        'checkpoint_validation': canonical.get('checkpoint_validation') if canonical else None,
        'member_temperature_and_threshold_summary': canonical.get('member_temperature_and_threshold_summary') if canonical else None,
        'raw_baseline': canonical.get('raw_baseline') if canonical else None,
        'members': canonical.get('members') if canonical else None,
        'ensembles': canonical.get('ensembles') if canonical else None,
        'ensemble2_summary': canonical.get('ensemble2_summary') if canonical else None,
        'gate': gate_source,
        'hypothesis': agg_hyp,
        'quoted_references': quoted_references_agg,
        'quoted_comparison': quoted_comparison,
        'single_member_reproduction': single_rep,
        'consistency': canonical.get('consistency') if canonical else None,
        'cross_host_consistency': cross,
        'evidence_verification': evidence,
        'initial_queue': queue_initial,
        'queue': queue_final,
        'remote_tmp_final_cleanup': remote_final,
        'probes': probes,
        'probes_note': 'Read-only SSH readiness probes (host key, torch/CUDA availability, remote base absent) were run before claim; no hostname or username is recorded.',
        'runs': runs_out,
        'artifact_sha256': artifact_meta,
        'scripts_sha256': {
            'mot17_proposal_calibration_adapt_ensemble_eval.py': sha256_file(EVAL_SCRIPT),
            'run_mot17_proposal_calibration_adapt_ensemble_eval.py': sha256_file(RUNNER_SCRIPT),
        },
        'checklist': checklist,
        'limitations': [
            'Evaluation-only wave: no training, no temperature refit, no new checkpoint, no manifest mutation, no GitHub action. Member temperatures are stored checkpoint values used as p_m = sigmoid(logit_m / T_m).',
            'Probability ensembles are fixed predeclared objects: primary ensemble4_mean_prob (unweighted mean of four member probabilities: seed437/438 x adapt150/adapt350) and secondary ensemble2_seed437_mean_prob / ensemble2_seed438_mean_prob (within-seed equal-weight mean). No member cherry-picking, no arbitrary subset selection, no holdout-based selection.',
            'One common threshold per ensemble object was selected on the merged five-sequence calib split (02 [301,400], 04 [701,900], 09 [351,450], 10 [401,500], 05 [351,500]) by the unchanged macro-F1 rule; holdout frames, including 05 [501,837], were never used for selection. Member single-member references reuse stored thresholds.',
            'MOT17-05 is target-adapted in the source checkpoints (adapt150 train [1,150], adapt350 train [1,350], common calib [351,500]); it is not completely unseen. Only 05 holdout [501,837] (337 frames) is untouched by training/selection. Old four-seed completely held-out 05 all-837 values are historical context only and are not directly comparable; quoted values were SHA-verified, not recomputed from old checkpoints.',
            'Single fixed split, two seeds, one deterministic evaluation; gate and hypothesis are transparent post-hoc descriptive rules predeclared before running, not statistical tests; no confidence intervals or significance claims.',
            'Raw detector baseline uses raw confidence with predeclared five-sequence macro-F1 threshold 0.62; it is a per-proposal confidence baseline, not a tracking/association baseline, and its 05 metrics cover [501,837] only. Raw values were recomputed and matched the SHA-verified published adapt aggregate.',
            'AUROC is threshold-independent for each scoring object, but for probability ensembles the AUROC depends on the fixed stored member temperatures because averaging is nonlinear; temperatures were not refit. Single-member AUROC equals the temperature-unscaled logit AUROC by monotonic invariance.',
            'Private MOT17 gt/det/seqinfo were uploaded only to remote /tmp for this evaluation and removed; artifacts contain only relative paths, SHA-256 digests, counts and metrics. No remote ls listing, local absolute path or remote username is included.',
            'Both GPUHub hosts ran the identical full evaluation as a cross-host replica; cross-host equality is asserted over deterministic result fields (timing/device metadata excluded). Even an advisory-comparison candidate remains descriptive, single-split, two-seed, effect-free evidence, not a release or execution authorization.',
        ],
        'timing': {'started_unix': started_unix, 'finished_unix': time.time(), 'wall_seconds': float(wall_seconds)},
    }
    hits = find_local_abs_paths(agg)
    if hits:
        raise RuntimeError('aggregate contains local absolute paths at: ' + ','.join(hits[:10]))
    user_hits = [u for u in REMOTE_HOST_USERS if u and u in json.dumps(agg, ensure_ascii=False)]
    if user_hits:
        raise RuntimeError('aggregate contains remote username')
    return agg


def write_summary_files(agg):
    agg_json = json.dumps(agg, ensure_ascii=False, indent=2) + chr(10)
    agg_path = ARTIFACT_ROOT / 'aggregate.json'
    agg_path.write_text(agg_json, encoding='utf-8')
    agg_sha = sha256_file(agg_path)
    (ARTIFACT_ROOT / 'aggregate.sha256').write_text(agg_sha + '  aggregate.json' + chr(10), encoding='utf-8')
    e4 = agg['ensembles']['ensemble4_mean_prob']
    e2s = agg['ensemble2_summary']
    raw = agg['raw_baseline']
    lines = []
    lines.append('# MOT17 proposal-calibration adapt ensemble evaluation (evaluation-only)')
    lines.append('')
    lines.append('Wave: ' + agg['wave'])
    lines.append('Status: ' + str(agg['status']) + ' (wave_ok=' + str(agg['wave_ok']) + ')')
    lines.append('Mode: evaluation-only; no training, no new checkpoint, no manifest mutation')
    lines.append('Artifact: ' + agg['artifact_root'])
    lines.append('')
    lines.append('## Ensemble results (05 holdout [501,837] and seen holdouts)')
    lines.append('')
    lines.append('| object | threshold | 05 F1 | 05 AUROC | seen10 F1 | gate | hypothesis | admission |')
    lines.append('| --- | ---: | ---: | ---: | ---: | --- | --- | --- |')
    for obj_key in ['ensemble4_mean_prob', 'ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob']:
        ens = agg['ensembles'][obj_key]
        g = agg['gate']['objects'][obj_key]
        h = agg['hypothesis']['primary'] if obj_key == 'ensemble4_mean_prob' else agg['hypothesis']['secondary_descriptive'][obj_key]
        gate_txt = 'pass' if g['all_checks_pass'] else 'FAIL: ' + ','.join(g['failed_checks'])
        lines.append('| ' + ' | '.join([
            obj_key,
            format(ens['threshold'], '.2f'),
            format(ens['target_05']['f1'], '.6f'),
            format(ens['target_05']['auroc'], '.6f'),
            format(ens['seen']['MOT17-10-FRCNN']['f1'], '.6f'),
            gate_txt,
            'supported' if h['hypothesis_supported'] else 'not_supported',
            g['admission_label'],
        ]) + ' |')
    e2m = e2s['seed_mean']
    g2m = agg['gate']['objects']['ensemble2_seed_mean']
    h2m = agg['hypothesis']['secondary_descriptive']['ensemble2_seed_mean']
    gate2 = 'pass' if g2m['all_checks_pass'] else 'FAIL: ' + ','.join(g2m['failed_checks'])
    lines.append('| ' + ' | '.join([
        'ensemble2_seed_mean (descriptive)',
        format(e2s['thresholds']['mean'], '.4f') + ' (range ' + format(e2s['thresholds']['range'], '.2f') + ')',
        format(e2m['target_05']['f1'], '.6f'),
        format(e2m['target_05']['auroc'], '.6f'),
        format(e2m['seen']['MOT17-10-FRCNN']['f1'], '.6f'),
        gate2,
        'supported' if h2m['hypothesis_supported'] else 'not_supported',
        g2m['admission_label'],
    ]) + ' |')
    lines.append('')
    lines.append('## Per-sequence holdout metrics (F1 / AUROC / TP / FP / FN / TN)')
    lines.append('')
    lines.append('| sequence | raw @0.62 | ensemble4 | ensemble2 seed437 | ensemble2 seed438 |')
    lines.append('| --- | --- | --- | --- | --- |')
    for seq in SEQUENCES:
        cells = [seq]
        r = raw['holdout'][seq]['metrics']
        cells.append('F1 ' + format(r['f1'], '.6f') + ' / AUROC ' + format(r['auroc'], '.6f') + ' / ' + str(r['tp']) + '/' + str(r['fp']) + '/' + str(r['fn']) + '/' + str(r['tn']))
        for obj_key in ['ensemble4_mean_prob', 'ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob']:
            m = agg['ensembles'][obj_key]['holdout'][seq]['metrics']
            cells.append('F1 ' + format(m['f1'], '.6f') + ' / AUROC ' + format(m['auroc'], '.6f') + ' / ' + str(m['tp']) + '/' + str(m['fp']) + '/' + str(m['fn']) + '/' + str(m['tn']))
        lines.append('| ' + ' | '.join(cells) + ' |')
    lines.append('')
    lines.append('## Gate and hypothesis')
    lines.append('')
    lines.append('- Primary object ensemble4_mean_prob; threshold ' + format(e4['threshold'], '.2f') + ' (single shared threshold; e recorded true/single-threshold).')
    lines.append('- ensemble2 thresholds: seed437 ' + format(e2s['thresholds']['per_seed']['437'], '.2f') + ', seed438 ' + format(e2s['thresholds']['per_seed']['438'], '.2f') + ', range ' + format(e2s['thresholds']['range'], '.2f') + '.')
    hp = agg['hypothesis']
    g4 = agg['gate']['objects']['ensemble4_mean_prob']
    lines.append('- Gate status (primary): ' + str(g4['status']) + ', failed checks: ' + ','.join(g4['failed_checks'] or ['none']) + '.')
    lines.append('- Hypothesis adapt_ensemble_pareto_bridge: ' + str(hp['verdict']) + '; only_gate_b_failed=' + str(hp['only_gate_b_failed']) + '; descriptive Pareto bridge holds: ' + str(hp['descriptive_pareto_bridge_holds']) + '.')
    lines.append('- ' + str(hp['pareto_bridge_note']))
    lines.append('')
    lines.append('## Integrity')
    lines.append('')
    lines.append('- Four member checkpoint SHA-256/bytes verified against source artifacts, published public files, public manifest entries, source aggregate entries and public evidence entries: ' + str(agg['checkpoint_provenance']['all_match']) + '.')
    lines.append('- Single-member reproduction and raw baseline recomputation within 1e-12 of SHA-verified published adapt aggregate: ' + str(agg['single_member_reproduction'].get('all_within_tolerance')) + '.')
    lines.append('- Cross-host gpuhub-a/b deterministic result equality: ' + str(agg['cross_host_consistency'].get('all_equal')) + ' (max abs diff ' + str(agg['cross_host_consistency'].get('stats', {}).get('max_abs_diff')) + ').')
    lines.append('- Per-sequence consistency assertions ok: ' + str((agg['consistency'] or {}).get('ok')) + '; no new checkpoints saved on either host: ' + str(agg['evidence_verification']['all_no_new_checkpoints_saved_remote']) + '.')
    lines.append('- Remote /tmp base absent after cleanup on both hosts: ' + str(all(x.get('base_absent') for x in agg['remote_tmp_final_cleanup'])) + '; final queue leases count ' + str(agg['queue']['lease_count']) + ' (leases=[]: ' + str(agg['queue']['leases_empty']) + '), our task states ' + json.dumps({t['id']: t['state'] for t in agg['queue']['our_tasks']}, sort_keys=True) + '.')
    lines.append('- Queue initial digest ' + str(agg['initial_queue'].get('digest')) + ' revision ' + str(agg['initial_queue'].get('revision')) + '; final digest ' + str(agg['queue'].get('digest')) + ' revision ' + str(agg['queue'].get('revision')) + '.')
    lines.append('')
    lines.append('## Artifacts')
    lines.append('')
    for tid in TASKS:
        lines.append('- ' + ARTIFACT_REL + '/' + tid + '/result.json (full per-run result; SHA-256 in aggregate artifact_sha256)')
        lines.append('- ' + ARTIFACT_REL + '/' + tid + '/runner_result.json (upload/returncode/SHA/cleanup/release evidence)')
    lines.append('- ' + ARTIFACT_REL + '/aggregate.json SHA-256 ' + agg_sha)
    lines.append('')
    lines.append('Limitations: single fixed split; two seeds; 05 is target-adapted (train + calib used) so only [501,837] holdout is untouched; quoted old all-837 05 values are not comparable; gate/hypothesis are descriptive and no rule was changed; see aggregate.json limitations for the complete list.')
    (ARTIFACT_ROOT / 'README.md').write_text(chr(10).join(lines) + chr(10), encoding='utf-8')
    return agg_sha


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
    log(f'starting wave={WAVE} owner={OWNER} tasks={list(TASKS)} base={BASE} artifact_root={ARTIFACT_REL}')
    checks_pre, detail_pre, refs, initial_queue = validate_preconditions(include_private=True, do_probe=True)
    if not checks_pre or not all(checks_pre.values()):
        failed = [k for k, v in checks_pre.items() if not v]
        log('precondition failure: ' + json.dumps({'failed_checks': failed, 'errors': detail_pre.get('errors', [])}, ensure_ascii=False))
        raise SystemExit('preconditions failed; refusing to claim queue tasks: ' + ','.join(failed))
    if not checks_pre.get('queue_leases_empty_before', False):
        raise SystemExit('queue leases are not empty before start; refusing to claim')
    refs['agg_sha'] = detail_pre.get('source_aggregate_sha256')
    refs['ev_sha'] = detail_pre.get('public_evidence_sha256')
    refs['agg_sha_match'] = bool(refs['agg_sha'] == EXPECTED_SOURCE_AGG_SHA256)
    refs['ev_sha_match'] = bool(refs['ev_sha'] == EXPECTED_PUBLIC_EVIDENCE_SHA256)
    log('preconditions ok; queue leases=[]; probes ready on gpuhub-a/b')
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        futures = [pool.submit(safe_run, tid, m) for tid, m in TASKS.items()]
        res = [fut.result() for fut in futures]
    res_by_tid = {x.get('task_id'): x for x in res}
    res = [res_by_tid.get(tid, {'task_id': tid, 'resource': m['resource'], 'role': m['role'], 'returncode': -1, 'error': 'runner result missing'}) for tid, m in TASKS.items()]
    runs = []
    payloads_by_tid = {}
    for x in res:
        tid = x['task_id']
        m = TASKS[tid]
        local = ARTIFACT_ROOT / tid
        result_path = local / 'result.json'
        runner_path = local / 'runner_result.json'
        entry = {
            'task_id': tid,
            'resource': m['resource'],
            'role': m['role'],
            'returncode': x.get('returncode'),
            'runner_result': x,
            'result_relative_path': f'{ARTIFACT_REL}/{tid}/result.json',
            'runner_result_relative_path': f'{ARTIFACT_REL}/{tid}/runner_result.json',
        }
        if result_path.exists():
            try:
                payload = load_json(result_path)
                payloads_by_tid[tid] = payload
                entry['result_sha256'] = sha256_file(result_path)
                entry['result_bytes'] = int(result_path.stat().st_size)
            except Exception as exc:
                entry['result_parse_error'] = sanitize_text(repr(exc))
        else:
            entry['error'] = 'result.json missing'
        if runner_path.exists():
            entry['runner_result_sha256'] = sha256_file(runner_path)
        runs.append(entry)
    remote_final = [remote_final_tmp_check(r) for r in dict.fromkeys(m['resource'] for m in TASKS.values())]
    try:
        queue_final_status = QueueStore(QUEUE).status()
    except Exception as exc:
        queue_final_status = {'plan': {'tasks': [], 'revision': None}, 'leases': [], 'digest': None}
        log('final queue status error: ' + sanitize_text(repr(exc)))
    artifact_meta = {}
    for tid in TASKS:
        for name in ('result.json', 'runner_result.json'):
            p = ARTIFACT_ROOT / tid / name
            if p.exists():
                artifact_meta[f'{ARTIFACT_REL}/{tid}/{name}'] = sha256_file(p)
    agg = build_aggregate(payloads_by_tid, runs, refs, refs.get('probes', {}), initial_queue, queue_final_status, remote_final, time.perf_counter() - started, started_unix, artifact_meta)
    agg = sanitize_obj(agg)
    hits = find_local_abs_paths(agg)
    if hits:
        raise SystemExit('aggregate sanitization failure: local abs paths remain')
    agg_sha = write_summary_files(agg)
    log(f"wave aggregate status={agg['status']} wave_ok={agg['wave_ok']} sha256={agg_sha}")
    log('conclusion=' + json.dumps(agg['advisory_conclusion'], ensure_ascii=False, sort_keys=True))
    log('queue_final=' + json.dumps({'leases_empty': agg['queue']['leases_empty'], 'lease_count': agg['queue']['lease_count'], 'our_tasks': agg['queue']['our_tasks'], 'digest': agg['queue']['digest'], 'revision': agg['queue']['revision']}, ensure_ascii=False))
    log('remote_tmp_final=' + json.dumps(agg['remote_tmp_final_cleanup'], ensure_ascii=False))
    if not agg['wave_ok']:
        log('checklist=' + json.dumps(agg['checklist'], ensure_ascii=False))
        raise SystemExit('wave integrity/cleanup failed; see aggregate.json')


if __name__ == '__main__':
    main()
