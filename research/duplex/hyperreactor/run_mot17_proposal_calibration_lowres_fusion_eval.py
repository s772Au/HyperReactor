"""Local orchestrator for the MOT17 low-resolution raw+head fusion evaluation wave.

Evaluation-only: claims two reused terminal MOT17 GPUHub slots (gpuhub-a and gpuhub-b),
uploads the four SHA-verified published adapt checkpoints plus private five-sequence MOT17
gt/det/seqinfo data to remote temporary storage, runs the identical full low-res fusion
evaluation on both hosts, downloads only result.json, cross-validates a/b, hard-asserts
every sequence against directly loaded SHA-verified prior sources (prior ensemble
aggregate/result, adapt aggregate, public evidence), writes aggregate.json, cleans remote
temporary storage, releases queue slots and confirms leases=[] and task state=done.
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
SOURCE_ENSEMBLE_AGG = ROOT / 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102/aggregate.json'
SOURCE_ENSEMBLE_AGG_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102/aggregate.json'
EXPECTED_SOURCE_ENSEMBLE_AGG_SHA256 = '6fd37ecbcd83c4b2b385533588514cdddcf5f474f5a32d7979a8a2cd7672bf00'
PRIOR_ENSEMBLE_WAVE = 'MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102'
PRIOR_ENSEMBLE_RESULT_REL = {
    'gpuhub-a': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result.json',
    'gpuhub-b': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102/mot17-target-presence-wide-gpuhub-b-20270101/result.json',
}
EXPECTED_PRIOR_ENSEMBLE_RESULT_SHA256 = {
    'gpuhub-a': '6d8d42eced1703581933f7fbcd55230db91f3d003a09fd00e6a94daf59d1a492',
    'gpuhub-b': 'a49747a3ba5c5be52c77c782d6c63f021d2c12368a4cdbef6b2b2e1e4a74adf7',
}
EVAL_SCRIPT = ROOT / 'mot17_proposal_calibration_lowres_fusion_eval.py'
RUNNER_SCRIPT = ROOT / 'run_mot17_proposal_calibration_lowres_fusion_eval.py'
OWNER = 'codex-mot17-lowres-fusion-20270102'
GROUP = 'model-training'
BASE = '/tmp/hr-mot17-lowres-fusion-20270102'
WAVE = 'MOT17-PROPOSAL-CALIBRATION-LOWRES-FUSION-EVAL-WAVE-20270102'
ARTIFACT_REL = 'artifacts/MOT17-PROPOSAL-CALIBRATION-LOWRES-FUSION-EVAL-WAVE-20270102'
ARTIFACT_ROOT = ROOT / ARTIFACT_REL
LEASE_US = 3 * 60 * 60 * 1_000_000
TERMINAL_STATES = {'done', 'failed', 'expired', 'cancelled'}
MAX_TASKS = 256
SCHEMA_RESULT = 'hyperreactor.mot17.proposal-calibration-lowres-fusion-eval.result/1'
AGG_SCHEMA = 'hyperreactor.mot17.proposal-calibration-lowres-fusion-eval.aggregate/1'
OBJECT_KEY = 'lowres_raw_head_fusion_bridge_strategy_primary_w0.5'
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
THRESHOLD_GRID_MERGED_VALUES = [round(0.05 + 0.01 * i, 4) for i in range(96)]
THRESHOLD_GRID_05_VALUES = [round(0.05 + 0.01 * i, 4) for i in range(95)]
FUSION_WEIGHTS = [0.25, 0.5, 0.75]
PRIMARY_WEIGHT = 0.5
PRIMARY_WEIGHT_KEY = 'w0.50'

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

QUOTED_EXPECTED = {
    'raw_05_baseline': {'f1': 0.9579560155239328, 'auroc': 0.9399726430976431, 'threshold': 0.62},
    'raw_seen10_f1': 0.883756345177665,
    'ensemble4_05_baseline': {'f1': 0.9774718397997496, 'auroc': 0.8914667508417509, 'threshold': 0.28},
    'adapt150_05_head_seed_mean': {'f1': 0.977572024827905, 'auroc': 0.7893443362193362},
    'adapt350_05_head_seed_mean': {'f1': 0.9770672496640933, 'auroc': 0.8918087121212122},
    'hypothesis_constants': {
        'i_05_auroc_floor_raw': 0.9399726430976431,
        'ii_05_f1_floor_raw': 0.9579560155239328,
        'iii_seen10_f1_floor_raw': 0.883756345177665,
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
    (BASE, '<remote-workdir>'),
    ('/tmp/', '<remote-tmp>/'),
] + [
    (str(CFG[r]['user']), '<remote-user>') for r in ('gpuhub-a', 'gpuhub-b') if CFG.get(r, {}).get('user')
] + [
    (str(CFG[r]['host']), '<remote-host>') for r in ('gpuhub-a', 'gpuhub-b') if CFG.get(r, {}).get('host')
], key=lambda item: len(item[0]), reverse=True)
LOCAL_PATH_RE = re.compile(r'(?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s"\x27]*')
REMOTE_HOST_USERS = [str(CFG[r]['user']) for r in ('gpuhub-a', 'gpuhub-b') if CFG.get(r, {}).get('user')]
REMOTE_TMP_RE = re.compile(r'/tmp/')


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


def find_forbidden_paths(obj, where='$'):
    hits = []
    if isinstance(obj, dict):
        for k, v in obj.items():
            hits.extend(find_forbidden_paths(v, where + '.' + str(k)))
    elif isinstance(obj, (list, tuple)):
        for i, v in enumerate(obj):
            hits.extend(find_forbidden_paths(v, where + '[' + str(i) + ']'))
    elif isinstance(obj, str):
        text = obj
        for src, _dst in SANITIZE_PAIRS[:4]:
            if src and src in text:
                hits.append(where)
                break
        else:
            if LOCAL_PATH_RE.search(text) or REMOTE_TMP_RE.search(text):
                hits.append(where)
        for u in REMOTE_HOST_USERS:
            if u and u in text:
                hits.append(where)
                break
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
        'purpose': 'MOT17 low-resolution raw+head fusion evaluation-only dual-host cross-check (no training, no new checkpoint)',
        'priority': 40,
        'state': 'queued',
        'required': {'resource_id': m['resource'], 'cpu_threads': 8, 'ram_gib': 24, 'gpu_vram_gib': 4, 'gpu_indices': [0], 'subscription_concurrency': 0},
        'allocation': None,
        'queued_at_us': 1,
        'deadline_us': None,
        'lease_expires_at_us': None,
        'context': {
            'resume_ref': f'experiment://mot17-proposal-calibration-lowres-fusion-eval/{tid}',
            'owner_label': GROUP,
            'notes': 'evaluation-only low-res raw+head fusion on four SHA-verified published adapt checkpoints; advisory-only effect-free',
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
        'source_prior_ensemble_aggregate': {
            'path': SOURCE_ENSEMBLE_AGG_REL,
            'sha256': sha256_file(SOURCE_ENSEMBLE_AGG) if SOURCE_ENSEMBLE_AGG.exists() else None,
            'expected_sha256': EXPECTED_SOURCE_ENSEMBLE_AGG_SHA256,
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
        'note': 'Checkpoint SHA-256 and bytes verified against source artifacts, published public files, public manifest entries, adapt source aggregate entries and public evidence entries; evaluation never mutates these files.',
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
        ('torch.save(' not in eval_src) and ('.backward()' not in eval_src) and ('optimizer.' not in eval_src)
        and ('torch.optim' not in eval_src) and ('train_variant' not in eval_src)
        and ('fusion_model_fit_performed' in eval_src)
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

    ens_agg = None
    ens_sha = None
    try:
        ens_sha = sha256_file(SOURCE_ENSEMBLE_AGG)
        checks['prior_ensemble_aggregate_exists'] = True
        checks['prior_ensemble_aggregate_sha_matches_expected'] = bool(ens_sha == EXPECTED_SOURCE_ENSEMBLE_AGG_SHA256)
        ens_agg = load_json(SOURCE_ENSEMBLE_AGG)
    except Exception as exc:
        checks['prior_ensemble_aggregate_exists'] = False
        checks['prior_ensemble_aggregate_sha_matches_expected'] = False
        errors.append(f'prior ensemble aggregate: {exc!r}')

    prior_results = {}
    for res_key, rel in PRIOR_ENSEMBLE_RESULT_REL.items():
        pth = ROOT / rel
        try:
            sha = sha256_file(pth)
            expected_sha = EXPECTED_PRIOR_ENSEMBLE_RESULT_SHA256[res_key]
            agg_sha_for_rel = (ens_agg or {}).get('artifact_sha256', {}).get(rel)
            checks['prior_ensemble_result_' + res_key + '_exists'] = True
            checks['prior_ensemble_result_' + res_key + '_sha_matches_expected'] = bool(sha == expected_sha and agg_sha_for_rel == expected_sha)
            prior_results[res_key] = load_json(pth)
        except Exception as exc:
            checks['prior_ensemble_result_' + res_key + '_exists'] = False
            checks['prior_ensemble_result_' + res_key + '_sha_matches_expected'] = False
            errors.append(f'prior ensemble result {res_key}: {exc!r}')
    if len(prior_results) == 2:
        prior_cross = compare_results(prior_results['gpuhub-a'], prior_results['gpuhub-b'])
        checks['prior_ensemble_results_a_b_deterministic_equal'] = bool(prior_cross.get('all_equal'))
    else:
        prior_cross = {'all_equal': False, 'error': 'prior results missing'}
        checks['prior_ensemble_results_a_b_deterministic_equal'] = False
    detail['prior_cross_host_consistency'] = prior_cross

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
    expected_e4_metrics = {}
    source_agreement = {'all_sources': ['prior_ensemble_aggregate', 'prior_ensemble_result_gpuhub-a', 'prior_ensemble_result_gpuhub-b', 'adapt_aggregate', 'public_evidence'], 'per_sequence': {}, 'errors': []}
    quoted_agreement_errors = []
    seen_quoted = None
    if ens_agg is not None:
        try:
            e4_thr = float(ens_agg['ensembles']['ensemble4_mean_prob']['threshold'])
            raw_thr = float(ens_agg['raw_baseline']['threshold'])
            checks['prior_ensemble_thresholds_match_predeclared'] = bool(abs(e4_thr - 0.28) <= 1e-12 and abs(raw_thr - 0.62) <= 1e-12)
            for seq in SEQUENCES:
                expected_raw_metrics[seq] = {k: ens_agg['raw_baseline']['holdout'][seq]['metrics'][k] for k in CORE_METRIC_KEYS}
                expected_e4_metrics[seq] = {k: ens_agg['ensembles']['ensemble4_mean_prob']['holdout'][seq]['metrics'][k] for k in CORE_METRIC_KEYS}
                for spec in MEMBERS:
                    mid = spec['member_id']
                    expected_members_metrics.setdefault(mid, {})[seq] = {k: ens_agg['members'][mid]['holdout'][seq]['metrics'][k] for k in CORE_METRIC_KEYS}
            for seq in SEQUENCES:
                seq_src = {'raw': {}, 'ensemble4': {}, 'members': {mid: {} for mid in MEMBER_IDS}}
                for res_key, payload in prior_results.items():
                    label = 'prior_ensemble_result_' + res_key
                    exp_raw = expected_raw_metrics[seq]
                    exp_e4 = expected_e4_metrics[seq]
                    act_raw = {k: payload['raw_baseline']['holdout'][seq]['metrics'][k] for k in CORE_METRIC_KEYS}
                    act_e4 = {k: payload['ensembles']['ensemble4_mean_prob']['holdout'][seq]['metrics'][k] for k in CORE_METRIC_KEYS}
                    errs_raw = compare_expected_actual(exp_raw, act_raw, f'{label}.raw.{seq}')
                    seq_src['raw'][label] = {'match': len(errs_raw) == 0, 'errors': errs_raw}
                    source_agreement['errors'].extend(errs_raw)
                    errs_e4 = compare_expected_actual(exp_e4, act_e4, f'{label}.ensemble4.{seq}')
                    seq_src['ensemble4'][label] = {'match': len(errs_e4) == 0, 'errors': errs_e4}
                    source_agreement['errors'].extend(errs_e4)
                for spec in MEMBERS:
                    mid = spec['member_id']
                    exp_m = expected_members_metrics[mid][seq]
                    for res_key, payload in prior_results.items():
                        label = 'prior_ensemble_result_' + res_key
                        act_m = {k: payload['members'][mid]['holdout'][seq]['metrics'][k] for k in CORE_METRIC_KEYS}
                        errs = compare_expected_actual(exp_m, act_m, f'{label}.members.{mid}.{seq}')
                        seq_src['members'][mid][label] = {'match': len(errs) == 0, 'errors': errs}
                        source_agreement['errors'].extend(errs)
                    if agg is not None and ev is not None:
                        a_m = agg['seed_mean'][spec['variant']]['per_sequence'][seq]['head_per_seed'][str(spec['seed'])]
                        e_m = ev['seed_mean'][spec['variant']]['per_sequence'][seq]['head_per_seed'][str(spec['seed'])]
                        for label, actual in (('adapt_aggregate', {k: a_m[k] for k in CORE_METRIC_KEYS}), ('public_evidence', {k: e_m[k] for k in CORE_METRIC_KEYS})):
                            errs = compare_expected_actual(exp_m, actual, f'{label}.members.{mid}.{seq}')
                            seq_src['members'][mid][label] = {'match': len(errs) == 0, 'errors': errs}
                            source_agreement['errors'].extend(errs)
                source_agreement['per_sequence'][seq] = seq_src
            if agg is not None and ev is not None:
                for seq in SEQUENCES:
                    exp_raw = expected_raw_metrics[seq]
                    a_raw = {k: agg['raw_new_baseline']['per_sequence'][seq][k] for k in CORE_METRIC_KEYS}
                    e_raw = {k: ev['raw_new_baseline']['per_sequence'][seq][k] for k in CORE_METRIC_KEYS}
                    for label, actual in (('adapt_aggregate', a_raw), ('public_evidence', e_raw)):
                        errs = compare_expected_actual(exp_raw, actual, f'{label}.raw.{seq}')
                        source_agreement['per_sequence'][seq]['raw'][label] = {'match': len(errs) == 0, 'errors': errs}
                        source_agreement['errors'].extend(errs)
            qrefs = ens_agg.get('quoted_references', {})
            quoted_agreement_errors += compare_expected_actual(QUOTED_EXPECTED['raw_05_baseline'], qrefs.get('raw_05_baseline', {}), 'prior_quoted.raw_05_baseline')
            if abs(float(qrefs.get('raw_seen10_f1', -1.0)) - QUOTED_EXPECTED['raw_seen10_f1']) > 1e-12:
                quoted_agreement_errors.append('prior_quoted.raw_seen10_f1 mismatch')
            quoted_agreement_errors += compare_expected_actual(QUOTED_EXPECTED['adapt150_05_head_seed_mean'], qrefs.get('adapt150_05_head_seed_mean', {}), 'prior_quoted.adapt150_05')
            quoted_agreement_errors += compare_expected_actual(QUOTED_EXPECTED['adapt350_05_head_seed_mean'], qrefs.get('adapt350_05_head_seed_mean', {}), 'prior_quoted.adapt350_05')
            seen_quoted = qrefs.get('seen_holdout_head_seed_mean_by_variant')
            if seen_quoted is None and ev is not None:
                seen_quoted = ev.get('budget_comparison', {}).get('seen_holdout_head_seed_mean_by_variant')
            if agg is not None and ev is not None and seen_quoted is not None:
                ev_seen = ev.get('budget_comparison', {}).get('seen_holdout_head_seed_mean_by_variant')
                for v in ('adapt150', 'adapt350'):
                    for seq in SEEN_SEQUENCES:
                        quoted_agreement_errors += compare_expected_actual(seen_quoted.get(v, {}).get(seq, {}), ev_seen.get(v, {}).get(seq, {}), f'prior_seen_quoted.{v}.{seq}')
            refs['seen_head_seed_mean_by_variant'] = seen_quoted
            refs['adapt_quotes'] = {
                'adapt150_05_head_seed_mean': QUOTED_EXPECTED['adapt150_05_head_seed_mean'],
                'adapt350_05_head_seed_mean': QUOTED_EXPECTED['adapt350_05_head_seed_mean'],
                'raw_05_baseline': QUOTED_EXPECTED['raw_05_baseline'],
                'raw_seen10_f1': QUOTED_EXPECTED['raw_seen10_f1'],
                'ensemble4_05_baseline': QUOTED_EXPECTED['ensemble4_05_baseline'],
                'hypothesis_constants': QUOTED_EXPECTED['hypothesis_constants'],
            }
            checks['prior_quoted_constants_match_predeclared'] = bool(len(quoted_agreement_errors) == 0)
        except Exception as exc:
            checks['prior_ensemble_thresholds_match_predeclared'] = False
            checks['prior_quoted_constants_match_predeclared'] = False
            source_agreement['errors'].append(f'prior source extraction: {exc!r}')
            errors.append(f'prior source extraction: {exc!r}')
    else:
        checks['prior_ensemble_thresholds_match_predeclared'] = False
        checks['prior_quoted_constants_match_predeclared'] = False

    checks['direct_sources_agree_all_sequences'] = bool(len(source_agreement['errors']) == 0 and len(source_agreement['per_sequence']) == len(SEQUENCES))
    refs['expected_raw_metrics'] = expected_raw_metrics
    refs['expected_ensemble4_metrics'] = expected_e4_metrics
    refs['expected_members_metrics'] = expected_members_metrics
    refs['expected_thresholds'] = {'ensemble4_fixed': 0.28, 'raw': 0.62}
    refs['source_agreement'] = source_agreement
    refs['quoted_agreement_errors'] = quoted_agreement_errors
    detail['source_agreement'] = source_agreement
    detail['quoted_agreement_errors'] = quoted_agreement_errors
    detail['expected_thresholds'] = refs['expected_thresholds']

    prov = build_checkpoint_provenance(agg or {}, ev or {}, manifest_doc, manifest_sha, commit_observed)
    checks['checkpoint_provenance_all_match'] = bool(prov['all_match'])
    refs['checkpoint_provenance'] = prov
    detail['checkpoint_provenance'] = prov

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
        detail['private_inputs_note'] = 'Private MOT17 gt/det/seqinfo local paths omitted; files are uploaded to remote temporary storage only during evaluation and removed afterwards.'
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
    detail['source_prior_ensemble_aggregate_sha256'] = ens_sha
    detail['public_evidence_sha256'] = ev_sha
    detail['public_manifest_sha256'] = manifest_sha
    detail['public_commit_observed'] = commit_observed
    refs['source_hashes'] = {
        'prior_ensemble_aggregate_sha256': ens_sha,
        'prior_ensemble_aggregate_expected_sha256': EXPECTED_SOURCE_ENSEMBLE_AGG_SHA256,
        'prior_ensemble_results_expected_sha256': EXPECTED_PRIOR_ENSEMBLE_RESULT_SHA256,
        'adapt_aggregate_sha256': agg_sha,
        'adapt_aggregate_expected_sha256': EXPECTED_SOURCE_AGG_SHA256,
        'public_evidence_sha256': ev_sha,
        'public_evidence_expected_sha256': EXPECTED_PUBLIC_EVIDENCE_SHA256,
        'public_manifest_sha256': manifest_sha,
        'public_commit_observed': commit_observed,
        'public_commit_expected': EXPECTED_PUBLIC_COMMIT,
    }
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
        'base_remote': '<remote-workdir>',
        'checks': checks,
        'detail': detail,
        'queue': queue_state,
        'dry_run_ok': bool(checks and all(checks.values())),
    }
    safe = sanitize_obj(dry)
    hits = find_forbidden_paths(safe)
    if hits:
        raise SystemExit('dry-run output contains forbidden paths at: ' + ','.join(hits[:10]))
    safe['path_scan'] = {'ok': True, 'hit_count': 0, 'hits': []}
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    dry_path = ARTIFACT_ROOT / 'dry_run.json'
    dry_path.write_text(json.dumps(safe, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')
    print(json.dumps(safe, ensure_ascii=False, indent=2), flush=True)
    if not dry['dry_run_ok']:
        raise SystemExit('dry-run validation failed: ' + ','.join(k for k, v in checks.items() if not v))


def recompute_gate_for_payload(payload):
    raw = payload['raw_baseline']
    strat = payload['unified_strategy']
    e4 = payload['ensemble4_reference']
    wc_primary = payload['weight_curve']['w0.50']
    t05 = strat['target_05']
    r05 = raw['target_05']
    seen = strat['seen']
    rseen = raw['seen']
    th = strat['thresholds']
    e_ok = bool(
        abs(float(th.get('seen_1920_branch', -1.0)) - 0.28) <= 1e-12
        and abs(float(th.get('seen_1920_branch_recomputed_on_merged_calib', -1.0)) - 0.28) <= 1e-12
        and abs(float(e4.get('threshold', -1.0)) - 0.28) <= 1e-12
        and abs(float(e4.get('calibration_selection', {}).get('recomputed_threshold', -1.0)) - 0.28) <= 1e-12
        and e4.get('calibration_selection', {}).get('matches_fixed_threshold_0_28') is True
        and abs(float(th.get('lowres_05_branch', -1.0)) - float(wc_primary.get('selected_threshold_on_05_calib', -2.0))) <= 1e-12
        and abs(float(wc_primary.get('holdout_metrics', {}).get('threshold', -1.0)) - float(th.get('lowres_05_branch', -2.0))) <= 1e-12
        and th.get('lowres_threshold_selected_on_05_calib_only') is True
        and th.get('score_threshold_single_value_heldout') is True
    )
    checks = {
        'a_target_05_holdout_f1_ge_raw': bool(float(t05['f1']) >= float(r05['f1']) - 1e-12),
        'b_target_05_holdout_auroc_ge_raw': bool(float(t05['auroc']) >= float(r05['auroc']) - 1e-12),
        'c_seen_holdout_f1_ge_raw_all_seqs': bool(all(float(seen[s]['f1']) >= float(rseen[s]['f1']) - 1e-12 for s in SEEN_SEQUENCES)),
        'd_seen_holdout_auroc_gt_raw_all_seqs': bool(all(float(seen[s]['auroc']) > float(rseen[s]['auroc']) for s in SEEN_SEQUENCES)),
        'e_threshold_consistency_single_threshold_per_branch': bool(e_ok),
    }
    failed = [k for k, v in checks.items() if not v]
    all_pass = len(failed) == 0
    return {
        'checks': checks,
        'failed_checks': failed,
        'all_checks_pass': bool(all_pass),
        'status': 'advisory_candidate_comparison' if all_pass else 'diagnostic_only',
        'admission_label': 'advisory-comparison-candidate' if all_pass else 'diagnostic_only',
        'recommend_advisory_comparison': bool(all_pass),
    }


def recompute_hyp_for_payload(payload, gate_re):
    raw = payload['raw_baseline']
    strat = payload['unified_strategy']
    t05 = strat['target_05']
    seen = strat['seen']
    rseen = raw['seen']
    c = QUOTED_EXPECTED['hypothesis_constants']
    checks = {
        'a_target_05_holdout_f1_ge_raw': bool(float(t05['f1']) >= c['ii_05_f1_floor_raw'] - 1e-12),
        'b_target_05_holdout_auroc_ge_raw': bool(float(t05['auroc']) >= c['i_05_auroc_floor_raw'] - 1e-12),
        'c_seen_holdout_f1_ge_raw_all_seqs': bool(all(float(seen[s]['f1']) >= float(rseen[s]['f1']) - 1e-12 for s in SEEN_SEQUENCES)),
        'd_seen_holdout_auroc_gt_raw_all_seqs': bool(all(float(seen[s]['auroc']) > float(rseen[s]['auroc']) for s in SEEN_SEQUENCES)),
        'e_threshold_consistency_single_threshold_per_branch': bool(gate_re['checks']['e_threshold_consistency_single_threshold_per_branch']),
        'f_seen10_f1_ge_raw': bool(float(seen['MOT17-10-FRCNN']['f1']) >= c['iii_seen10_f1_floor_raw'] - 1e-12),
    }
    failed = [k for k, v in checks.items() if not v]
    supported = len(failed) == 0
    return {'checks': checks, 'failed_checks': failed, 'hypothesis_supported': bool(supported), 'verdict': 'hypothesis_supported' if supported else 'hypothesis_not_supported'}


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
    if evonly.get('training_performed') is not False or evonly.get('new_checkpoints_saved') is not False or evonly.get('temperature_refit_performed') is not False or evonly.get('fusion_model_fit_performed') is not False or evonly.get('manifest_mutated') is not False or evonly.get('member_selection_performed') is not False or evonly.get('holdout_used_for_selection') is not False or evonly.get('checkpoint_writes') != []:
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
        if mem.get('published_reproduction_all_match') is not True:
            err(f'{mid}: published reproduction flag not true')
        for seq in SEQUENCES:
            m = mem.get('holdout', {}).get(seq, {}).get('metrics', {})
            if any(k not in m for k in CORE_METRIC_KEYS):
                err(f'{mid}/{seq}: missing metrics keys')
                continue
            repro = (mem.get('published_reproduction') or {}).get(seq, {})
            exp = repro.get('expected_from_prior_ensemble_aggregate')
            if not isinstance(exp, dict):
                err(f'{mid}/{seq}: missing expected published reproduction')
            else:
                for k in CORE_METRIC_KEYS:
                    if k not in exp or abs(float(m[k]) - float(exp[k])) > 1e-12:
                        err(f'{mid}/{seq}: recomputed {k} != embedded published expected')
    raw = payload.get('raw_baseline', {})
    if abs(float(raw.get('threshold', -1.0)) - 0.62) > 1e-12:
        err('raw baseline threshold != 0.62')
    if raw.get('calibration_selection', {}).get('matches_predeclared_threshold_0_62') is not True:
        err('raw calibration selection does not confirm 0.62')
    if raw.get('calibration_selection', {}).get('recomputed_threshold') is None or abs(float(raw['calibration_selection']['recomputed_threshold']) - 0.62) > 1e-12:
        err('raw recomputed threshold != 0.62')
    if raw.get('published_reproduction_all_match') is not True:
        err('raw published reproduction flag not true')
    for seq in SEQUENCES:
        m = raw.get('holdout', {}).get(seq, {}).get('metrics', {})
        if any(k not in m for k in CORE_METRIC_KEYS):
            err(f'raw/{seq}: missing metrics keys')
            continue
        repro = (raw.get('published_reproduction') or {}).get(seq, {})
        exp = repro.get('expected_from_prior_ensemble_aggregate')
        if not isinstance(exp, dict):
            err(f'raw/{seq}: missing expected published reproduction')
        else:
            for k in CORE_METRIC_KEYS:
                if k not in exp or abs(float(m[k]) - float(exp[k])) > 1e-12:
                    err(f'raw/{seq}: recomputed {k} != embedded published expected')
    e4 = payload.get('ensemble4_reference', {})
    if abs(float(e4.get('threshold', -1.0)) - 0.28) > 1e-12:
        err('ensemble4 reference threshold != 0.28')
    if abs(float(e4.get('calibration_selection', {}).get('recomputed_threshold', -1.0)) - 0.28) > 1e-12 or e4.get('calibration_selection', {}).get('matches_fixed_threshold_0_28') is not True:
        err('ensemble4 merged-calib recompute does not confirm 0.28')
    if e4.get('published_reproduction_all_match') is not True:
        err('ensemble4 published reproduction flag not true')
    for seq in SEQUENCES:
        m = e4.get('holdout', {}).get(seq, {}).get('metrics', {})
        if any(k not in m for k in CORE_METRIC_KEYS):
            err(f'ensemble4/{seq}: missing metrics keys')
            continue
        repro = (e4.get('published_reproduction') or {}).get(seq, {})
        exp = repro.get('expected_from_prior_ensemble_aggregate')
        if not isinstance(exp, dict):
            err(f'ensemble4/{seq}: missing expected published reproduction')
        else:
            for k in CORE_METRIC_KEYS:
                if k not in exp or abs(float(m[k]) - float(exp[k])) > 1e-12:
                    err(f'ensemble4/{seq}: recomputed {k} != embedded published expected')
        if abs(float(m.get('threshold', -1.0)) - 0.28) > 1e-12:
            err(f'ensemble4/{seq}: metrics threshold != 0.28')
    ph05 = e4.get('target_05_at_05_calib_f1_threshold', {})
    if not isinstance(ph05.get('holdout_metrics'), dict) or any(k not in ph05['holdout_metrics'] for k in CORE_METRIC_KEYS):
        err('ensemble4 p_H 05-calib reference metrics missing')

    wc = payload.get('weight_curve', {})
    expected_wks = ['w' + format(float(w), '.2f') for w in FUSION_WEIGHTS]
    if set(wc.keys()) != set(expected_wks):
        err(f'weight_curve keys mismatch: {sorted(wc.keys())}')
    calib_sel = payload.get('calibration_threshold_selection_05', {})
    grid = calib_sel.get('grid', {})
    if not (grid.get('min') == 0.05 and grid.get('max') == 0.99 and abs(float(grid.get('step', -1.0)) - 0.01) <= 1e-12 and int(grid.get('points', -1)) == 95):
        err('05 calibration grid metadata mismatch')
    calib_objs = calib_sel.get('objects', {})
    if calib_sel.get('holdout_used_for_selection') is not False:
        err('05 calibration holdout_used_for_selection not false')
    for wk in expected_wks:
        rec = wc.get(wk)
        if not isinstance(rec, dict):
            err(f'weight_curve missing {wk}')
            continue
        is_primary = (wk == PRIMARY_WEIGHT_KEY)
        if is_primary and (rec.get('role') != 'primary' or rec.get('enters_gate') is not True or rec.get('enters_hypothesis') is not True):
            err('primary w0.50 flags mismatch')
        if not is_primary and (rec.get('role') != 'descriptive_secondary' or rec.get('enters_gate') is not False or rec.get('enters_hypothesis') is not False):
            err(f'{wk}: descriptive secondary flags mismatch')
        if abs(float(rec.get('weight', -1.0)) - float(wk[1:])) > 1e-12:
            err(f'{wk}: weight value mismatch')
        tau = float(rec.get('selected_threshold_on_05_calib', -1.0))
        if not any(abs(tau - g) <= 1e-12 for g in THRESHOLD_GRID_05_VALUES):
            err(f'{wk}: threshold {tau} not in 05 grid')
        hm = rec.get('holdout_metrics', {})
        if any(k not in hm for k in CORE_METRIC_KEYS):
            err(f'{wk}: missing holdout metrics keys')
        elif abs(float(hm.get('threshold', -2.0)) - tau) > 1e-12:
            err(f'{wk}: holdout metric threshold != selected threshold')
        if rec.get('holdout_frame_count') != 337 or rec.get('holdout_frames') != HOLDOUT_SPLITS[TARGET_SEQUENCE]:
            err(f'{wk}: holdout scope mismatch')
        if rec.get('calib_frames') != CALIB_SPLITS[TARGET_SEQUENCE]:
            err(f'{wk}: calib scope mismatch')
        obj_key = 'fusion_' + wk
        sel = calib_objs.get(obj_key)
        if not isinstance(sel, dict):
            err(f'{wk}: missing calibration selection object {obj_key}')
        else:
            if abs(float(sel.get('selected_threshold', -2.0)) - tau) > 1e-12:
                err(f'{wk}: calibration selected threshold != record threshold')
            if sel.get('holdout_used_for_selection') is not False:
                err(f'{wk}: calibration holdout_used_for_selection not false')
            grs = sel.get('grid_records', [])
            if len(grs) != 95:
                err(f'{wk}: grid records length != 95')
            else:
                best = None
                best_thr = None
                for g in grs:
                    key = (float(g['f1']), float(g['precision']), float(g['recall']), -float(g['threshold']))
                    if best is None or key > best:
                        best = key
                        best_thr = float(g['threshold'])
                if best_thr is None or abs(float(best_thr) - tau) > 1e-12:
                    err(f'{wk}: grid argmax threshold != selected threshold')
                if [round(float(g['threshold']), 4) for g in grs] != THRESHOLD_GRID_05_VALUES:
                    err(f'{wk}: grid thresholds mismatch 0.05..0.99 step 0.01')
    if set(calib_objs.keys()) != {'fusion_w0.25', 'fusion_w0.50', 'fusion_w0.75', 'p_H_05calib_reference'}:
        err(f'05 calibration object keys mismatch: {sorted(calib_objs.keys())}')
    for obj_key, sel in calib_objs.items():
        grs = sel.get('grid_records', [])
        if len(grs) != 95:
            err(f'{obj_key}: grid records length != 95')
            continue
        best = None
        best_thr = None
        for g in grs:
            key = (float(g['f1']), float(g['precision']), float(g['recall']), -float(g['threshold']))
            if best is None or key > best:
                best = key
                best_thr = float(g['threshold'])
        if abs(float(best_thr) - float(sel.get('selected_threshold', -2.0))) > 1e-12:
            err(f'{obj_key}: calibration selected threshold != grid argmax')

    strat = payload.get('unified_strategy', {})
    th = strat.get('thresholds', {})
    wc_primary = wc.get(PRIMARY_WEIGHT_KEY, {}) if isinstance(wc, dict) else {}
    primary_tau = float(wc_primary.get('selected_threshold_on_05_calib', -1.0))
    if abs(float(th.get('seen_1920_branch', -1.0)) - 0.28) > 1e-12:
        err('strategy seen 1920 branch threshold != 0.28')
    if abs(float(th.get('seen_1920_branch_recomputed_on_merged_calib', -1.0)) - 0.28) > 1e-12:
        err('strategy 1920 recomputed threshold != 0.28')
    if abs(float(th.get('lowres_05_branch', -2.0)) - primary_tau) > 1e-12:
        err('strategy 05 branch threshold != primary w0.50 threshold')
    if th.get('lowres_threshold_selected_on_05_calib_only') is not True:
        err('strategy 05 threshold selected-on-05-calib-only flag not true')
    hold = strat.get('holdout', {})
    if set(hold.keys()) != set(SEQUENCES):
        err('strategy holdout sequence keys mismatch')
    for seq in SEQUENCES:
        ent = hold.get(seq, {})
        m = ent.get('metrics', {})
        if any(k not in m for k in CORE_METRIC_KEYS):
            err(f'strategy/{seq}: missing metrics keys')
            continue
        if ent.get('evaluated_frames') != HOLDOUT_SPLITS[seq]:
            err(f'strategy/{seq}: evaluated_frames mismatch')
        if seq == TARGET_SEQUENCE:
            if abs(float(m.get('threshold', -2.0)) - primary_tau) > 1e-12:
                err('strategy/05 threshold != primary w0.50 threshold')
            for k in CORE_METRIC_KEYS:
                if k not in wc_primary.get('holdout_metrics', {}) or abs(float(m[k]) - float(wc_primary['holdout_metrics'][k])) > 1e-12:
                    err(f'strategy/05 metric {k} != weight_curve w0.50 holdout metric')
        else:
            e4m = e4.get('holdout', {}).get(seq, {}).get('metrics', {})
            if abs(float(m.get('threshold', -2.0)) - 0.28) > 1e-12:
                err(f'strategy/{seq}: threshold != 0.28')
            for k in CORE_METRIC_KEYS:
                if k not in e4m or abs(float(m[k]) - float(e4m[k])) > 1e-12:
                    err(f'strategy/{seq}: metric {k} != ensemble4 reference')
    for seq in SEEN_SEQUENCES:
        good = strat.get('seen', {}).get(seq, {})
        held = hold.get(seq, {}).get('metrics', {})
        if any(k not in good or k not in held or abs(float(good[k]) - float(held[k])) > 1e-12 for k in CORE_METRIC_KEYS):
            err(f'strategy seen[{seq}] != strategy holdout[{seq}] metrics')
    if not (isinstance(strat.get('target_05'), dict) and all(k in strat['target_05'] for k in CORE_METRIC_KEYS)):
        err('strategy target_05 missing metrics')

    gate_re = recompute_gate_for_payload(payload)
    gate = payload.get('gate', {})
    gate_match = True
    for field in ('checks', 'failed_checks', 'all_checks_pass', 'status', 'admission_label', 'recommend_advisory_comparison'):
        if gate.get(field) != gate_re[field]:
            gate_match = False
            err(f'gate.{field} mismatch with runner recomputation')
    hyp_re = recompute_hyp_for_payload(payload, gate_re)
    hyp = payload.get('hypothesis', {})
    hyp_match = True
    if hyp.get('hypothesis') != 'lowres_raw_head_fusion_bridge':
        hyp_match = False
        err('hypothesis name mismatch')
    if hyp.get('object') != OBJECT_KEY:
        hyp_match = False
        err('hypothesis object mismatch')
    for field in ('checks', 'failed_checks', 'hypothesis_supported', 'verdict'):
        if hyp.get(field) != hyp_re[field]:
            hyp_match = False
            err(f'hypothesis.{field} mismatch with runner recomputation')
    if hyp.get('gate_all_checks_pass') != gate_re['all_checks_pass'] or hyp.get('gate_failed_checks') != gate_re['failed_checks']:
        hyp_match = False
        err('hypothesis gate fields mismatch with recomputed gate')
    fc = payload.get('fusion_computation', {})
    if fc.get('primary_weight') != 0.5 or fc.get('weights_evaluated') != FUSION_WEIGHTS:
        err('fusion_computation weights mismatch')
    idc = fc.get('identity_checks', {})
    if not idc or any(idc.get(wk, {}).get('all_ok') is not True for wk in expected_wks):
        err('fusion identity checks not all ok')
    rcc = fc.get('raw_conf_source_checks', {})
    if not rcc or any(v.get('all_ok') is not True for v in rcc.values()):
        err('raw confidence source checks not all ok')
    consistency = payload.get('consistency', {})
    if consistency.get('ok') is not True or consistency.get('all_assertions_ok') is not True or consistency.get('all_per_sequence_ok') is not True:
        err('consistency not ok')
    if set((consistency.get('per_sequence') or {}).keys()) != set(SEQUENCES):
        err('consistency per_sequence keys mismatch')
    else:
        for seq in SEQUENCES:
            if consistency['per_sequence'][seq].get('all_ok') is not True:
                err(f'consistency per_sequence[{seq}] not ok')
    summary = {
        'primary_object': OBJECT_KEY,
        'primary_weight': 0.5,
        'primary_threshold_05': primary_tau,
        'primary_05_f1': float(wc_primary.get('holdout_metrics', {}).get('f1', -1.0)) if isinstance(wc_primary, dict) else -1.0,
        'primary_05_auroc': float(wc_primary.get('holdout_metrics', {}).get('auroc', -1.0)) if isinstance(wc_primary, dict) else -1.0,
        'weight_curve_summary': {wk: {'role': wc[wk].get('role'), 'selected_threshold_on_05_calib': wc[wk].get('selected_threshold_on_05_calib'), 'holdout_f1': wc[wk].get('holdout_metrics', {}).get('f1'), 'holdout_auroc': wc[wk].get('holdout_metrics', {}).get('auroc')} for wk in expected_wks if wk in wc and isinstance(wc[wk], dict)},
        'strategy_05_f1': float(strat.get('target_05', {}).get('f1', -1.0)),
        'strategy_05_auroc': float(strat.get('target_05', {}).get('auroc', -1.0)),
        'ensemble4_05_f1': float(e4.get('target_05', {}).get('f1', -1.0)),
        'ensemble4_05_auroc': float(e4.get('target_05', {}).get('auroc', -1.0)),
        'raw_05_f1': float(raw.get('target_05', {}).get('f1', -1.0)),
        'raw_05_auroc': float(raw.get('target_05', {}).get('auroc', -1.0)),
        'gate_status': gate.get('status'),
        'gate_admission_label': gate.get('admission_label'),
        'gate_failed_checks': gate.get('failed_checks'),
        'gate_all_checks_pass': gate.get('all_checks_pass'),
        'hypothesis_verdict': hyp.get('verdict'),
        'hypothesis_supported': hyp.get('hypothesis_supported'),
        'hypothesis_failed_checks': hyp.get('failed_checks'),
        'consistency_ok': bool(consistency.get('ok')),
        'gate_hypothesis_reverified': bool(gate_match and hyp_match),
        'gate_match': bool(gate_match),
        'hypothesis_match': bool(hyp_match),
    }
    return {'ok': bool(len(errors) == 0), 'errors': errors, 'summary': summary}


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
            st.requeue(tid, OWNER, detail='reused terminal MOT17 slot for lowres fusion evaluation wave')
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
    stale_result = local / 'result.json'
    if stale_result.exists():
        stale_result.unlink()
    rr = {
        'task_id': tid,
        'resource': m['resource'],
        'role': m['role'],
        'owner': OWNER,
        'group': GROUP,
        'base_remote': BASE,
        'lease': {'fence_epoch': claim.get('fence_epoch'), 'lease_expires_at_us': claim.get('lease_expires_at_us')},
        'evaluation': 'identical full low-resolution raw+head fusion evaluation on this host; cross-host replica',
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
        upload_plan = [('scripts/' + EVAL_SCRIPT.name, EVAL_SCRIPT)]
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
            f'python3 -u scripts/{EVAL_SCRIPT.name} '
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
        if 'result.json' in remote_out_names:
            try:
                rsha = remote_sha256(client, [remote + '/out/result.json'])
                rr['remote_artifact_sha256'] = {'result.json': rsha.get(remote + '/out/result.json')}
            except Exception as exc:
                rr['remote_artifact_sha256'] = {}
                rr.setdefault('remote_hash_errors', []).append(sanitize_text(repr(exc)))
        else:
            rr['remote_artifact_sha256'] = {}
        if sftp is None:
            sftp = client.open_sftp()
        if 'result.json' in remote_out_names:
            try:
                sftp.get(remote + '/out/result.json', str(local / 'result.json'))
            except IOError:
                rr.setdefault('missing', []).append('result.json')
        else:
            rr.setdefault('missing', []).append('result.json (remote out has no result.json)')
        sftp.close()
        sftp = None
        local_out_shas = {}
        local_result_path = local / 'result.json'
        local_result_valid = bool(local_result_path.exists() and local_result_path.stat().st_size > 0)
        if local_result_valid:
            local_out_shas['result.json'] = sha256_file(local_result_path)
        rr['local_artifact_sha256'] = local_out_shas
        dl = {
            'remote_sha256': (rr.get('remote_artifact_sha256') or {}).get('result.json'),
            'local_sha256': local_out_shas.get('result.json'),
            'match': bool((rr.get('remote_artifact_sha256') or {}).get('result.json') and (rr.get('remote_artifact_sha256') or {}).get('result.json') == local_out_shas.get('result.json')),
            'relative_path': f'{ARTIFACT_REL}/{tid}/result.json',
        }
        rr['download_sha_check'] = {'result.json': dl}
        if local_result_valid:
            try:
                payload = load_json(local_result_path)
                verification = verify_local_result(local, payload, tid)
            except Exception as parse_exc:
                rr['result_parse_error'] = sanitize_text(repr(parse_exc))
                verification = {'ok': False, 'errors': ['result.json invalid after download: ' + sanitize_text(repr(parse_exc))[:300]], 'summary': {}}
        else:
            verification = {'ok': False, 'errors': ['result.json missing or empty after download'], 'summary': {}}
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
        hits = find_forbidden_paths(rr_safe)
        rr_safe['forbidden_path_scan'] = {'ok': len(hits) == 0, 'hit_count': len(hits), 'hits': hits}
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
        cmd = f'rm -rf {BASE} 2>/dev/null || true; if [ ! -e {BASE} ]; then echo BASE_ABSENT; else echo BASE_REMAINS; fi'
        out = client.exec_command(cmd, timeout=30)[1].read().decode('utf-8', 'replace').strip()
        return {
            'resource': resource,
            'base_remote': '<remote-workdir>',
            'output': sanitize_text(out),
            'base_absent': bool('BASE_ABSENT' in out),
        }
    except Exception as exc:
        return {'resource': resource, 'base_remote': '<remote-workdir>', 'base_absent': False, 'error': sanitize_text(repr(exc))}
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
        runner_scan_ok = bool((rr.get('forbidden_path_scan') or {}).get('ok') is True)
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
            'forbidden_path_scan_ok': runner_scan_ok,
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
    all_runner_scan_ok = all(x['forbidden_path_scan_ok'] for x in per_run)
    all_ok = bool(
        len(per_run) == len(TASKS) and all_returncodes_zero and all_remote_local_sha_match and all_upload_sha_match
        and all_checkpoint_uploads_match and all_no_new_ckpts and all_cleanup_ok and all_release_ok and all_runner_scan_ok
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
        'all_runner_forbidden_path_scans_ok': all_runner_scan_ok,
        'all_ok': all_ok,
        'per_run': per_run,
    }


def build_direct_source_assertions(canonical, refs):
    tol = 1e-12
    per_seq = {}
    all_ok = True
    raw_source_labels = ['prior_ensemble_result_gpuhub-a', 'prior_ensemble_result_gpuhub-b', 'adapt_aggregate', 'public_evidence']
    e4_source_labels = ['prior_ensemble_result_gpuhub-a', 'prior_ensemble_result_gpuhub-b']
    mem_source_labels = ['prior_ensemble_result_gpuhub-a', 'prior_ensemble_result_gpuhub-b', 'adapt_aggregate', 'public_evidence']
    src_ag = refs['source_agreement']['per_sequence']
    for seq in SEQUENCES:
        rec = {}
        raw_act = canonical['raw_baseline']['holdout'][seq]['metrics']
        raw_exp = refs['expected_raw_metrics'][seq]
        raw_diffs = {k: abs(float(raw_act[k]) - float(raw_exp[k])) for k in CORE_METRIC_KEYS}
        raw_src_ok = all(src_ag.get(seq, {}).get('raw', {}).get(lbl, {}).get('match') is True for lbl in raw_source_labels)
        raw_ok = bool(max(raw_diffs.values()) <= tol and raw_src_ok and abs(float(raw_act['threshold']) - 0.62) <= tol)
        rec['raw'] = {
            'expected_from_prior_ensemble_aggregate': raw_exp,
            'recomputed': {k: raw_act[k] for k in CORE_METRIC_KEYS},
            'abs_diffs': raw_diffs,
            'max_abs_diff': float(max(raw_diffs.values())),
            'all_direct_sources_match': bool(raw_src_ok),
            'match': raw_ok,
        }
        e4_act = canonical['ensemble4_reference']['holdout'][seq]['metrics']
        e4_exp = refs['expected_ensemble4_metrics'][seq]
        e4_diffs = {k: abs(float(e4_act[k]) - float(e4_exp[k])) for k in CORE_METRIC_KEYS}
        e4_src_ok = all(src_ag.get(seq, {}).get('ensemble4', {}).get(lbl, {}).get('match') is True for lbl in e4_source_labels)
        e4_ok = bool(max(e4_diffs.values()) <= tol and e4_src_ok and abs(float(e4_act['threshold']) - 0.28) <= tol)
        rec['ensemble4'] = {
            'expected_from_prior_ensemble_aggregate': e4_exp,
            'recomputed': {k: e4_act[k] for k in CORE_METRIC_KEYS},
            'abs_diffs': e4_diffs,
            'max_abs_diff': float(max(e4_diffs.values())),
            'all_direct_sources_match': bool(e4_src_ok),
            'match': e4_ok,
        }
        mems = {}
        mem_ok_all = True
        for spec in MEMBERS:
            mid = spec['member_id']
            m_act = canonical['members'][mid]['holdout'][seq]['metrics']
            m_exp = refs['expected_members_metrics'][mid][seq]
            m_diffs = {k: abs(float(m_act[k]) - float(m_exp[k])) for k in CORE_METRIC_KEYS}
            m_src_ok = all(src_ag.get(seq, {}).get('members', {}).get(mid, {}).get(lbl, {}).get('match') is True for lbl in mem_source_labels)
            m_ok = bool(max(m_diffs.values()) <= tol and m_src_ok and abs(float(m_act['threshold']) - float(spec['threshold'])) <= tol)
            mems[mid] = {
                'expected_from_prior_ensemble_aggregate': m_exp,
                'recomputed': {k: m_act[k] for k in CORE_METRIC_KEYS},
                'abs_diffs': m_diffs,
                'max_abs_diff': float(max(m_diffs.values())),
                'all_direct_sources_match': bool(m_src_ok),
                'match': m_ok,
            }
            mem_ok_all = mem_ok_all and m_ok
        rec['members'] = mems
        strat_entry = canonical['unified_strategy']['holdout'][seq]
        strat_m = strat_entry['metrics']
        if seq in SEEN_SEQUENCES:
            b_exp = refs['expected_ensemble4_metrics'][seq]
            b_diffs = {k: abs(float(strat_m[k]) - float(b_exp[k])) for k in CORE_METRIC_KEYS}
            b_ok = bool(max(b_diffs.values()) <= tol and max(abs(float(strat_m[k]) - float(e4_act[k])) for k in CORE_METRIC_KEYS) <= tol and abs(float(strat_m['threshold']) - 0.28) <= tol and strat_entry.get('branch') == 'seen_1920_pH_fixed_threshold_0.28')
            b_source = 'seen 1920 branch uses p_H at fixed ensemble4 threshold 0.28; direct assertion against ensemble4 published expected and canonical ensemble4 reference'
        else:
            wc0 = canonical['weight_curve']['w0.50']
            b_exp = {k: wc0['holdout_metrics'][k] for k in CORE_METRIC_KEYS}
            b_diffs = {k: abs(float(strat_m[k]) - float(b_exp[k])) for k in CORE_METRIC_KEYS}
            strat_t05 = canonical['unified_strategy']['target_05']
            b_ok = bool(
                max(b_diffs.values()) <= tol
                and max(abs(float(strat_t05[k]) - float(wc0['holdout_metrics'][k])) for k in CORE_METRIC_KEYS) <= tol
                and abs(float(strat_m['threshold']) - float(wc0['selected_threshold_on_05_calib'])) <= tol
                and strat_entry.get('branch') == 'lowres_05_raw_head_fusion_w0.50_single_threshold_from_05_calib'
            )
            b_source = '05 branch uses primary w=0.50 fusion at single 05-calib-selected threshold; direct assertion against canonical weight_curve w0.50 holdout and unified strategy target_05'
        rec['strategy_branch'] = {
            'branch': strat_entry.get('branch'),
            'expected': b_exp,
            'recomputed': {k: strat_m[k] for k in CORE_METRIC_KEYS},
            'abs_diffs': b_diffs,
            'match': b_ok,
            'source': b_source,
        }
        rec['thresholds'] = {
            'raw': float(raw_act['threshold']),
            'raw_expected': 0.62,
            'ensemble4': float(e4_act['threshold']),
            'ensemble4_expected': 0.28,
            'strategy_seen_1920_branch': float(canonical['unified_strategy']['thresholds']['seen_1920_branch']),
            'strategy_lowres_05_branch': float(canonical['unified_strategy']['thresholds']['lowres_05_branch']),
            'member_thresholds': {mid: float(mems[mid]['recomputed']['threshold']) for mid in MEMBER_IDS},
        }
        rec['all_ok'] = bool(raw_ok and e4_ok and mem_ok_all and b_ok)
        per_seq[seq] = rec
        all_ok = all_ok and rec['all_ok']
    signatures = {}
    for seq in SEQUENCES:
        sig = (
            round(float(canonical['raw_baseline']['holdout'][seq]['metrics']['f1']), 12),
            round(float(canonical['raw_baseline']['holdout'][seq]['metrics']['auroc']), 12),
            round(float(canonical['ensemble4_reference']['holdout'][seq]['metrics']['f1']), 12),
            round(float(canonical['ensemble4_reference']['holdout'][seq]['metrics']['auroc']), 12),
            tuple(round(float(canonical['members'][mid]['holdout'][seq]['metrics']['f1']), 12) for mid in MEMBER_IDS),
            tuple(round(float(canonical['members'][mid]['holdout'][seq]['metrics']['auroc']), 12) for mid in MEMBER_IDS),
        )
        signatures[seq] = sig
    unique_rows = bool(len(set(signatures.values())) == len(SEQUENCES))
    row_keys = {seq: list(signatures[seq][:2]) + list(signatures[seq][2:4]) + list(signatures[seq][4]) + list(signatures[seq][5]) for seq in SEQUENCES}
    return {
        'tolerance': tol,
        'per_sequence': per_seq,
        'per_sequence_row_uniqueness': {
            'unique_across_sequences': unique_rows,
            'signature_components': 'raw f1/auroc, ensemble4 f1/auroc, four member f1s, four member aurocs for the same sequence row',
            'values': row_keys,
        },
        'unique_rows_ok': unique_rows,
        'all_ok': bool(all_ok and unique_rows),
        'note': 'Each sequence row is directly compared against its own keyed entry from every individually loaded direct source (prior ensemble aggregate, prior a/b result.json, adapt aggregate, public evidence), never copied across sequences. Row signatures are also verified unique across sequences.',
    }


def build_reproduction(canonical, refs):
    tol = 1e-12
    diffs_all = []
    per_member = {}
    all_match = True
    for spec in MEMBERS:
        mid = spec['member_id']
        seqs_out = {}
        member_match = True
        for seq in SEQUENCES:
            exp = refs['expected_members_metrics'][mid][seq]
            rec = canonical['members'][mid]['holdout'][seq]['metrics']
            abs_diffs = {k: float(abs(float(rec[k]) - float(exp[k]))) for k in CORE_METRIC_KEYS if k in exp and k in rec}
            seq_match = bool(len(abs_diffs) == len(CORE_METRIC_KEYS) and all(v <= tol for v in abs_diffs.values()))
            if not seq_match:
                member_match = False
                bad = {k: {'aggregate': exp.get(k), 'recomputed': rec.get(k), 'abs_diff': abs_diffs.get(k)} for k in CORE_METRIC_KEYS if abs_diffs.get(k) is None or abs_diffs[k] > tol}
                diffs_all.append({'scope': 'single_member', 'member': mid, 'sequence': seq, 'diffs': bad})
            seqs_out[seq] = {
                'expected_from_prior_ensemble_aggregate': exp,
                'recomputed': {k: rec[k] for k in CORE_METRIC_KEYS},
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
        exp = refs['expected_raw_metrics'][seq]
        rec = canonical['raw_baseline']['holdout'][seq]['metrics']
        abs_diffs = {k: float(abs(float(rec[k]) - float(exp[k]))) for k in CORE_METRIC_KEYS if k in exp and k in rec}
        seq_match = bool(len(abs_diffs) == len(CORE_METRIC_KEYS) and all(v <= tol for v in abs_diffs.values()))
        if not seq_match:
            raw_all = False
            bad = {k: {'aggregate': exp.get(k), 'recomputed': rec.get(k), 'abs_diff': abs_diffs.get(k)} for k in CORE_METRIC_KEYS if abs_diffs.get(k) is None or abs_diffs[k] > tol}
            diffs_all.append({'scope': 'raw_baseline', 'sequence': seq, 'diffs': bad})
        raw_out[seq] = {'expected_from_prior_ensemble_aggregate': exp, 'recomputed': {k: rec[k] for k in CORE_METRIC_KEYS}, 'abs_diffs': abs_diffs, 'match': seq_match}
    e4_out = {}
    e4_all = True
    for seq in SEQUENCES:
        exp = refs['expected_ensemble4_metrics'][seq]
        rec = canonical['ensemble4_reference']['holdout'][seq]['metrics']
        abs_diffs = {k: float(abs(float(rec[k]) - float(exp[k]))) for k in CORE_METRIC_KEYS if k in exp and k in rec}
        seq_match = bool(len(abs_diffs) == len(CORE_METRIC_KEYS) and all(v <= tol for v in abs_diffs.values()))
        if not seq_match:
            e4_all = False
            bad = {k: {'aggregate': exp.get(k), 'recomputed': rec.get(k), 'abs_diff': abs_diffs.get(k)} for k in CORE_METRIC_KEYS if abs_diffs.get(k) is None or abs_diffs[k] > tol}
            diffs_all.append({'scope': 'ensemble4_reference', 'sequence': seq, 'diffs': bad})
        e4_out[seq] = {'expected_from_prior_ensemble_aggregate': exp, 'recomputed': {k: rec[k] for k in CORE_METRIC_KEYS}, 'abs_diffs': abs_diffs, 'match': seq_match}
    quoted_seed_mean = {}
    quoted_mean_all = True
    seen_quoted = refs.get('seen_head_seed_mean_by_variant') or {}
    for variant in ('adapt150', 'adapt350'):
        vout = {}
        for seq in SEQUENCES:
            mids = [m['member_id'] for m in MEMBERS if m['variant'] == variant]
            recs = [canonical['members'][mid]['holdout'][seq]['metrics'] for mid in mids]
            means = {k: float(sum(float(m[k]) for m in recs) / len(recs)) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold')}
            exp_means = {k: float(sum(float(refs['expected_members_metrics'][mid][seq][k]) for mid in mids) / len(mids)) for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc')}
            diffs = {k: float(abs(means[k] - exp_means[k])) for k in exp_means}
            quoted = None
            if seq == TARGET_SEQUENCE:
                quoted = QUOTED_EXPECTED[variant + '_05_head_seed_mean']
            elif seq in SEEN_SEQUENCES:
                quoted = seen_quoted.get(variant, {}).get(seq)
            qdiffs = {}
            if isinstance(quoted, dict):
                for k in ('f1', 'auroc'):
                    if k in quoted:
                        qdiffs[k] = float(abs(means[k] - float(quoted[k])))
            seq_match = bool(len(diffs) == 5 and all(v <= tol for v in diffs.values()) and all(v <= tol for v in qdiffs.values()) and (isinstance(quoted, dict) and len(qdiffs) >= 1))
            quoted_mean_all = quoted_mean_all and seq_match
            if not seq_match:
                diffs_all.append({'scope': 'single_member_seed_mean', 'variant': variant, 'sequence': seq, 'diffs': diffs, 'quoted_diffs': qdiffs, 'recomputed_mean': means, 'quoted': quoted})
            vout[seq] = {
                'recomputed_mean_f1': means['f1'],
                'expected_mean_f1_from_prior_aggregate': exp_means['f1'],
                'quoted_f1': None if not isinstance(quoted, dict) else quoted.get('f1'),
                'delta_f1_minus_quoted': None if not isinstance(quoted, dict) or quoted.get('f1') is None else float(means['f1'] - float(quoted['f1'])),
                'recomputed_mean_auroc': means['auroc'],
                'expected_mean_auroc_from_prior_aggregate': exp_means['auroc'],
                'quoted_auroc': None if not isinstance(quoted, dict) else quoted.get('auroc'),
                'delta_auroc_minus_quoted': None if not isinstance(quoted, dict) or quoted.get('auroc') is None else float(means['auroc'] - float(quoted['auroc'])),
                'abs_diffs_vs_prior_aggregate': diffs,
                'abs_diffs_vs_quoted': qdiffs,
                'match': seq_match,
            }
        quoted_seed_mean[variant] = vout
    return {
        'note': 'Single-member, raw baseline and ensemble4 metrics recomputed in this same run and compared per sequence to the SHA-256-verified prior ensemble aggregate (identical to prior result.json a/b); quoted adapt150/adapt350 seed means also reproduced from same-run members and checked against the prior source.',
        'tolerance': tol,
        'per_member': per_member,
        'raw_baseline_reproduction': {'per_sequence': raw_out, 'all_sequences_match': bool(raw_all)},
        'ensemble4_reference_reproduction': {'per_sequence': e4_out, 'all_sequences_match': bool(e4_all)},
        'quoted_adapt_seed_mean_reproduction': {'per_variant': quoted_seed_mean, 'all_match': bool(quoted_mean_all)},
        'all_within_tolerance': bool(all_match and raw_all and e4_all and quoted_mean_all),
        'differences': diffs_all,
    }


def build_quoted_comparison(canonical, refs):
    q = refs['adapt_quotes']
    raw = canonical['raw_baseline']
    e4 = canonical['ensemble4_reference']
    strat = canonical['unified_strategy']
    wc = canonical['weight_curve']
    raw05 = raw['target_05']
    e4_05 = e4['target_05']
    wc_primary = wc[PRIMARY_WEIGHT_KEY]
    t05 = wc_primary['holdout_metrics']
    ph05ref = e4['target_05_at_05_calib_f1_threshold']
    ph05m = ph05ref['holdout_metrics']
    a150 = q['adapt150_05_head_seed_mean']
    a350 = q['adapt350_05_head_seed_mean']
    seen_q = refs.get('seen_head_seed_mean_by_variant') or {}
    out = {
        'target_05': {
            'primary_w0.50': {
                'threshold': float(wc_primary['selected_threshold_on_05_calib']),
                'f1': float(t05['f1']),
                'precision': float(t05['precision']),
                'recall': float(t05['recall']),
                'auroc': float(t05['auroc']),
                'tp': int(t05['tp']), 'fp': int(t05['fp']), 'fn': int(t05['fn']), 'tn': int(t05['tn']),
            },
            'raw_detector_at_0.62': {
                'threshold': float(raw05['threshold']),
                'f1': float(raw05['f1']),
                'precision': float(raw05['precision']),
                'recall': float(raw05['recall']),
                'auroc': float(raw05['auroc']),
                'tp': int(raw05['tp']), 'fp': int(raw05['fp']), 'fn': int(raw05['fn']), 'tn': int(raw05['tn']),
            },
            'ensemble4_pH_at_fixed_0.28': {
                'threshold': float(e4['threshold']),
                'f1': float(e4_05['f1']),
                'precision': float(e4_05['precision']),
                'recall': float(e4_05['recall']),
                'auroc': float(e4_05['auroc']),
                'tp': int(e4_05['tp']), 'fp': int(e4_05['fp']), 'fn': int(e4_05['fn']), 'tn': int(e4_05['tn']),
            },
            'ensemble4_pH_at_05_calib_f1_threshold': {
                'threshold': float(ph05ref['selected_threshold']),
                'f1': float(ph05m['f1']),
                'precision': float(ph05m['precision']),
                'recall': float(ph05m['recall']),
                'auroc': float(ph05m['auroc']),
                'tp': int(ph05m['tp']), 'fp': int(ph05m['fp']), 'fn': int(ph05m['fn']), 'tn': int(ph05m['tn']),
            },
            'quoted_adapt150_05_head_seed_mean': {'f1': a150['f1'], 'auroc': a150['auroc']},
            'quoted_adapt350_05_head_seed_mean': {'f1': a350['f1'], 'auroc': a350['auroc']},
            'deltas_primary_minus_raw': {
                'f1': float(t05['f1'] - raw05['f1']),
                'auroc': float(t05['auroc'] - raw05['auroc']),
                'precision': float(t05['precision'] - raw05['precision']),
                'recall': float(t05['recall'] - raw05['recall']),
            },
            'deltas_primary_minus_ensemble4': {
                'f1': float(t05['f1'] - e4_05['f1']),
                'auroc': float(t05['auroc'] - e4_05['auroc']),
            },
            'deltas_primary_minus_quoted_adapt150': {
                'f1': float(t05['f1'] - a150['f1']),
                'auroc': float(t05['auroc'] - a150['auroc']),
            },
            'deltas_primary_minus_quoted_adapt350': {
                'f1': float(t05['f1'] - a350['f1']),
                'auroc': float(t05['auroc'] - a350['auroc']),
            },
            'deltas_ensemble4_minus_raw': {
                'f1': float(e4_05['f1'] - raw05['f1']),
                'auroc': float(e4_05['auroc'] - raw05['auroc']),
            },
            'deltas_primary_minus_pH_at_05_calib_threshold': {
                'f1': float(t05['f1'] - ph05m['f1']),
                'auroc': float(t05['auroc'] - ph05m['auroc']),
            },
        },
        'seen_per_sequence': {},
        'weight_curve_summary': {},
    }
    for s in SEEN_SEQUENCES:
        ms = strat['seen'][s]
        rs = raw['seen'][s]
        es = e4['seen'][s]
        q150 = seen_q.get('adapt150', {}).get(s, {}).get('f1')
        q350 = seen_q.get('adapt350', {}).get(s, {}).get('f1')
        out['seen_per_sequence'][s] = {
            'strategy_pH_at_0.28_f1': float(ms['f1']),
            'raw_f1': float(rs['f1']),
            'delta_f1_minus_raw': float(ms['f1'] - rs['f1']),
            'strategy_pH_at_0.28_auroc': float(ms['auroc']),
            'raw_auroc': float(rs['auroc']),
            'delta_auroc_minus_raw': float(ms['auroc'] - rs['auroc']),
            'ensemble4_f1': float(es['f1']),
            'ensemble4_auroc': float(es['auroc']),
            'matches_ensemble4_exactly': bool(abs(float(ms['f1']) - float(es['f1'])) <= 1e-15 and abs(float(ms['auroc']) - float(es['auroc'])) <= 1e-15),
            'quoted_adapt150_seed_mean_f1': q150,
            'delta_f1_minus_quoted_adapt150': None if q150 is None else float(ms['f1'] - float(q150)),
            'quoted_adapt350_seed_mean_f1': q350,
            'delta_f1_minus_quoted_adapt350': None if q350 is None else float(ms['f1'] - float(q350)),
        }
    for wk in wc:
        rec = wc[wk]
        hm = rec['holdout_metrics']
        out['weight_curve_summary'][wk] = {
            'weight': float(rec['weight']),
            'role': rec['role'],
            'enters_gate': bool(rec['enters_gate']),
            'enters_hypothesis': bool(rec['enters_hypothesis']),
            'selected_threshold_on_05_calib': float(rec['selected_threshold_on_05_calib']),
            'calib_selected_f1': float(rec['calib_selected_metrics']['f1']),
            'calib_selected_precision': float(rec['calib_selected_metrics']['precision']),
            'calib_selected_recall': float(rec['calib_selected_metrics']['recall']),
            'holdout_f1': float(hm['f1']),
            'holdout_precision': float(hm['precision']),
            'holdout_recall': float(hm['recall']),
            'holdout_auroc': float(hm['auroc']),
            'holdout_tp': int(hm['tp']), 'holdout_fp': int(hm['fp']), 'holdout_fn': int(hm['fn']), 'holdout_tn': int(hm['tn']),
            'delta_f1_minus_raw': float(hm['f1'] - raw05['f1']),
            'delta_auroc_minus_raw': float(hm['auroc'] - raw05['auroc']),
            'delta_f1_minus_ensemble4': float(hm['f1'] - e4_05['f1']),
            'delta_auroc_minus_ensemble4': float(hm['auroc'] - e4_05['auroc']),
            'check_05_f1_ge_raw': bool(float(hm['f1']) >= float(raw05['f1']) - 1e-12),
            'check_05_auroc_ge_raw': bool(float(hm['auroc']) >= float(raw05['auroc']) - 1e-12),
        }
    return out


def sync_hypothesis_gate_fields(hyp, gate_effective):
    hyp['gate_all_checks_pass'] = bool(gate_effective['all_checks_pass'])
    hyp['gate_status'] = gate_effective['status']
    hyp['gate_admission_label'] = gate_effective['admission_label']
    hyp['gate_failed_checks'] = list(gate_effective['failed_checks'])
    return hyp


def build_aggregate(payloads_by_tid, runs, refs, probes, queue_initial, queue_final_status, remote_final, wall_seconds, started_unix, artifact_meta):
    canonical_tid = list(TASKS.keys())[0]
    canonical = payloads_by_tid.get(canonical_tid)
    payload_pair = [payloads_by_tid[tid] for tid in TASKS if tid in payloads_by_tid]
    evidence = build_evidence_verification(runs)
    cross = compare_results(payload_pair[0], payload_pair[1]) if len(payload_pair) == 2 else {'all_equal': False, 'digests_match': False, 'error': 'fewer than two payloads', 'stats': {}, 'diff_samples': []}
    prov = refs['checkpoint_provenance']
    checkpoint_prov_ok = bool(prov.get('all_match'))
    direct_assertions = build_direct_source_assertions(canonical, refs) if canonical else {'all_ok': False, 'per_sequence': {}, 'unique_rows_ok': False}
    reproduction = build_reproduction(canonical, refs) if canonical else {'all_within_tolerance': False}
    quoted_comparison = build_quoted_comparison(canonical, refs) if canonical else {}
    consistency_ok = bool(canonical and canonical.get('consistency', {}).get('ok') is True)
    checkpoint_validation_ok = bool(canonical and canonical.get('checkpoint_validation', {}).get('all_sha256_match') is True and canonical.get('checkpoint_validation', {}).get('all_metadata_match') is True)
    path_scan_ok = bool(canonical and canonical.get('path_scan', {}).get('ok') is True)
    source_hashes = refs.get('source_hashes', {})
    source_hashes_ok = bool(
        source_hashes.get('prior_ensemble_aggregate_sha256') == EXPECTED_SOURCE_ENSEMBLE_AGG_SHA256
        and source_hashes.get('adapt_aggregate_sha256') == EXPECTED_SOURCE_AGG_SHA256
        and source_hashes.get('public_evidence_sha256') == EXPECTED_PUBLIC_EVIDENCE_SHA256
    )
    source_agreement = refs.get('source_agreement', {'errors': [], 'per_sequence': {}})
    sources_agree_ok = bool(len(source_agreement.get('errors', [])) == 0 and set(source_agreement.get('per_sequence', {}).keys()) == set(SEQUENCES))
    quoted_positive = bool(len(refs.get('quoted_agreement_errors', [])) == 0)
    integrity = bool(
        canonical is not None and len(payload_pair) == 2 and evidence['all_ok'] and cross.get('all_equal')
        and consistency_ok and checkpoint_prov_ok and checkpoint_validation_ok and path_scan_ok
        and direct_assertions.get('all_ok') and reproduction.get('all_within_tolerance') and source_hashes_ok and sources_agree_ok and quoted_positive
    )
    gate_original = canonical['gate'] if canonical else {'object': OBJECT_KEY, 'checks': {}, 'failed_checks': ['missing_result'], 'all_checks_pass': False, 'status': 'diagnostic_only', 'admission_label': 'diagnostic_only', 'recommend_advisory_comparison': False}
    gate_source = json.loads(json.dumps(gate_original))
    gate_source['integrity_precondition_verified'] = integrity
    gate_source['metric_checks_original'] = dict(gate_source.get('checks', {}))
    gate_source['status_before_integrity'] = gate_source.get('status')
    gate_source['admission_label_before_integrity'] = gate_source.get('admission_label')
    if integrity:
        gate_source['failed_checks_with_integrity'] = list(gate_source.get('failed_checks', []))
        gate_source['status_effective'] = gate_source.get('status')
        gate_source['admission_label_effective'] = gate_source.get('admission_label')
        gate_source['recommend_advisory_comparison_effective'] = bool(gate_source.get('recommend_advisory_comparison'))
        gate_source['all_checks_pass_with_integrity'] = bool(gate_source.get('all_checks_pass'))
    else:
        gate_source['failed_checks_with_integrity'] = list(gate_source.get('failed_checks', [])) + ['integrity_precondition']
        gate_source['status_effective'] = 'diagnostic_only'
        gate_source['admission_label_effective'] = 'diagnostic_only'
        gate_source['recommend_advisory_comparison_effective'] = False
        gate_source['all_checks_pass_with_integrity'] = False
    gate_source['status'] = gate_source['status_effective']
    gate_source['admission_label'] = gate_source['admission_label_effective']
    gate_source['recommend_advisory_comparison'] = gate_source['recommend_advisory_comparison_effective']
    gate_source['failed_checks'] = list(gate_source['failed_checks_with_integrity'])
    gate_source['all_checks_pass'] = bool(gate_source['all_checks_pass_with_integrity'])
    gate_source['raw_baseline_note'] = 'Raw baseline threshold 0.62 selected on merged five-sequence calib and recomputed equal in this run; 05 metrics cover [501,837] only; raw values reproduced against prior ensemble aggregate/result and adapt aggregate/public evidence.'
    gate_summary = {
        'object': gate_source.get('object'),
        'status': gate_source.get('status'),
        'admission_label': gate_source.get('admission_label'),
        'failed_checks': gate_source.get('failed_checks'),
        'all_checks_pass': gate_source.get('all_checks_pass'),
        'recommend_advisory_comparison': gate_source.get('recommend_advisory_comparison'),
        'threshold_used_1920_branch': gate_source.get('threshold_used_1920_branch'),
        'threshold_used_05_branch': gate_source.get('threshold_used_05_branch'),
    }
    agg_hyp = json.loads(json.dumps(canonical['hypothesis'])) if canonical else {'hypothesis': 'lowres_raw_head_fusion_bridge', 'hypothesis_supported': False, 'verdict': 'hypothesis_not_supported', 'checks': {}, 'failed_checks': ['missing_result']}
    agg_hyp['integrity_precondition_verified'] = integrity
    agg_hyp = sync_hypothesis_gate_fields(agg_hyp, gate_source)
    if not integrity:
        agg_hyp['note'] = sanitize_text(str(agg_hyp.get('note', '')) + ' Integrity precondition failed; status forced to diagnostic_only.')
    qfinal_leases = queue_final_status.get('leases', []) if queue_final_status else []
    our_leases = [lease for lease in qfinal_leases if lease.get('owner') == OWNER]
    tasks_now = {t['id']: t for t in (queue_final_status or {}).get('plan', {}).get('tasks', [])}
    our_tasks = [{'id': tid, 'state': tasks_now.get(tid, {}).get('state'), 'owner': tasks_now.get(tid, {}).get('owner'), 'assignee': tasks_now.get(tid, {}).get('assignee')} for tid in TASKS]
    our_tasks_all_terminal = bool(all(t['state'] in TERMINAL_STATES for t in our_tasks))
    our_tasks_all_done = bool(all(t['state'] == 'done' for t in our_tasks) and len(our_tasks) == len(TASKS))
    queue_final = {
        'digest': (queue_final_status or {}).get('digest'),
        'revision': (queue_final_status or {}).get('plan', {}).get('revision'),
        'leases': qfinal_leases,
        'lease_count': len(qfinal_leases),
        'leases_empty': bool(len(qfinal_leases) == 0),
        'our_leases': our_leases,
        'leases_clear_of_owner': bool(len(our_leases) == 0),
        'our_tasks': our_tasks,
        'our_tasks_all_terminal': our_tasks_all_terminal,
        'our_tasks_all_done': our_tasks_all_done,
        'task_count': len((queue_final_status or {}).get('plan', {}).get('tasks', [])),
        'owner': OWNER,
    }
    remote_final_ok = bool(remote_final and all(x.get('base_absent') is True for x in remote_final))
    queue_ok = bool(queue_initial.get('leases_empty') is True and queue_final['leases_empty'] and queue_final['leases_clear_of_owner'] and queue_final['our_tasks_all_done'])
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
        ('source_prior_ensemble_aggregate_sha_matches', source_hashes.get('prior_ensemble_aggregate_sha256') == EXPECTED_SOURCE_ENSEMBLE_AGG_SHA256),
        ('source_prior_ensemble_results_sha_match', bool(all((source_hashes.get('prior_ensemble_results_expected_sha256') or {}).get(k) == v for k, v in EXPECTED_PRIOR_ENSEMBLE_RESULT_SHA256.items()))),
        ('source_adapt_aggregate_sha_matches', source_hashes.get('adapt_aggregate_sha256') == EXPECTED_SOURCE_AGG_SHA256),
        ('source_public_evidence_sha_matches', source_hashes.get('public_evidence_sha256') == EXPECTED_PUBLIC_EVIDENCE_SHA256),
        ('direct_sources_agree_all_sequences', sources_agree_ok and quoted_positive),
        ('both_runs_returncode_zero', evidence['all_runs_returncode_zero']),
        ('all_upload_sha_match', evidence['all_upload_sha_match']),
        ('all_checkpoint_and_data_uploads_match', evidence['all_checkpoint_uploads_match_expected_sha256'] and evidence['all_upload_sha_match']),
        ('all_remote_local_result_sha_match', evidence['all_remote_local_result_sha_match']),
        ('no_new_checkpoints_saved_remote', evidence['all_no_new_checkpoints_saved_remote']),
        ('cross_host_results_identical', bool(cross.get('all_equal'))),
        ('per_sequence_consistency_ok', consistency_ok),
        ('direct_source_assertions_per_sequence_all_ok', bool(direct_assertions.get('all_ok'))),
        ('per_sequence_rows_unique_across_sequences', bool(direct_assertions.get('unique_rows_ok'))),
        ('published_reproduction_within_tolerance', bool(reproduction.get('all_within_tolerance'))),
        ('gate_and_hypothesis_reverified', bool(evidence['all_ok'])),
        ('runner_forbidden_path_scans_ok', bool(evidence.get('all_runner_forbidden_path_scans_ok'))),
        ('remote_tmp_final_cleanup_verified', remote_final_ok),
        ('final_queue_leases_empty_and_tasks_done', queue_ok),
    ]:
        checklist.append({'item': item, 'ok': bool(ok)})
    advisory_conclusion = {
        'primary_object': OBJECT_KEY,
        'hypothesis': 'lowres_raw_head_fusion_bridge',
        'gate_status': gate_source['status'],
        'gate_admission_label': gate_source['admission_label'],
        'gate_failed_checks': list(gate_source['failed_checks']),
        'gate_all_checks_pass': bool(gate_source['all_checks_pass']),
        'gate_checks_effective': dict(gate_source.get('metric_checks_original', {})),
        'hypothesis_verdict': agg_hyp.get('verdict'),
        'hypothesis_supported': agg_hyp.get('hypothesis_supported'),
        'hypothesis_failed_checks': agg_hyp.get('failed_checks'),
        'gate_integrity_precondition_verified': integrity,
        'candidate': bool(gate_source['status'] == 'advisory_candidate_comparison' and integrity),
        'primary_weight': 0.5,
        'note': 'Admission recommendation only if all predeclared gate checks (a)-(e) pass with integrity; hypothesis_supported is the primary w=0.50 metric verdict and does not override the gate. Descriptive w=0.25/0.75 never affect the verdict. Single fixed split, descriptive, effect-free.',
    }
    if canonical:
        wc = canonical['weight_curve']
        advisory_conclusion['weight_curve_05'] = {wk: {
            'weight': float(wc[wk]['weight']),
            'role': wc[wk]['role'],
            'selected_threshold_on_05_calib': float(wc[wk]['selected_threshold_on_05_calib']),
            'calib_selected_f1': float(wc[wk]['calib_selected_metrics']['f1']),
            'holdout_f1': float(wc[wk]['holdout_metrics']['f1']),
            'holdout_auroc': float(wc[wk]['holdout_metrics']['auroc']),
            'holdout_precision': float(wc[wk]['holdout_metrics']['precision']),
            'holdout_recall': float(wc[wk]['holdout_metrics']['recall']),
            'holdout_tp': int(wc[wk]['holdout_metrics']['tp']), 'holdout_fp': int(wc[wk]['holdout_metrics']['fp']),
            'holdout_fn': int(wc[wk]['holdout_metrics']['fn']), 'holdout_tn': int(wc[wk]['holdout_metrics']['tn']),
            'enters_gate': bool(wc[wk]['enters_gate']),
            'enters_hypothesis': bool(wc[wk]['enters_hypothesis']),
        } for wk in wc}
        advisory_conclusion['strategy_seen'] = {s: {
            'f1': float(canonical['unified_strategy']['seen'][s]['f1']),
            'auroc': float(canonical['unified_strategy']['seen'][s]['auroc']),
            'raw_f1': float(canonical['raw_baseline']['seen'][s]['f1']),
            'raw_auroc': float(canonical['raw_baseline']['seen'][s]['auroc']),
        } for s in SEEN_SEQUENCES}
        advisory_conclusion['raw_05'] = {k: float(canonical['raw_baseline']['target_05'][k]) for k in ('f1', 'auroc', 'threshold', 'precision', 'recall')}
        advisory_conclusion['ensemble4_05_at_fixed_0.28'] = {k: float(canonical['ensemble4_reference']['target_05'][k]) for k in ('f1', 'auroc', 'threshold', 'precision', 'recall')}

    agg = {
        'schema': AGG_SCHEMA,
        'wave': WAVE,
        'owner': OWNER,
        'group': GROUP,
        'status': 'done' if wave_ok else 'failed',
        'wave_ok': bool(wave_ok),
        'mode': 'evaluation_only',
        'primary_object': OBJECT_KEY,
        'hypothesis_name': 'lowres_raw_head_fusion_bridge',
        'advisory_conclusion': advisory_conclusion,
        'artifact_root': ARTIFACT_REL,
        'config': {
            'task_ids': list(TASKS),
            'resources': {tid: m['resource'] for tid, m in TASKS.items()},
            'roles': {tid: m['role'] for tid, m in TASKS.items()},
            'base_remote': '<remote-workdir>',
            'artifact_root': ARTIFACT_REL,
            'owner': OWNER,
            'group': GROUP,
            'queue_task_reuse': 'terminal MOT17 GPUHub slots reused (requeued then claimed); no new task enqueued',
            'raw_threshold_fixed': 0.62,
            'ensemble4_threshold_fixed': 0.28,
            'primary_fusion_weight': 0.5,
            'descriptive_secondary_weights': [0.25, 0.75],
            'lowres_threshold_rule': 'per_proposal_f1_05_calib_grid_0.05_to_0.99',
            'lowres_threshold_grid': {'min': 0.05, 'max': 0.99, 'step': 0.01, 'points': 95},
            'merged_threshold_rule': 'macro_f1_calib_5seq',
            'merged_threshold_grid': {'min': 0.05, 'max': 1.0, 'step': 0.01, 'points': 96},
            'member_definitions': [{
                'member_id': m['member_id'], 'seed': m['seed'], 'variant': m['variant'],
                'source_artifact': m['source_artifact_rel'], 'published_public_path': m['published_public_path'],
                'file': m['file'], 'sha256': m['sha256'], 'bytes': m['bytes'],
                'temperature': m['temperature'], 'threshold': m['threshold'], 'raw_threshold': m['raw_threshold'],
            } for m in MEMBERS],
            'member_probability_formula': 'p_m = sigmoid(logit_m / T_m), T_m = stored checkpoint temperature; no member temperature refit and no ensemble temperature fit',
            'pH_formula': 'p_H = (1/4) * sum_m p_m; identical to published ensemble4_mean_prob',
            'fusion_formula': 's_w = w * p_H + (1 - w) * raw_conf; raw_conf = fixed1920 feature column 0',
            'seen_1920_branch': 'p_H at fixed threshold 0.28',
            'lowres_640x480_branch': 'MOT17-05 primary w=0.50 fusion at single 05-calib-selected threshold',
            'calib_split': {seq: list(CALIB_SPLITS[seq]) for seq in CALIB_SEQUENCES},
            'holdout_split': {seq: list(HOLDOUT_SPLITS[seq]) for seq in SEQUENCES},
            'dual_host_mode': 'gpuhub-a and gpuhub-b each run the identical full evaluation; cross-host deterministic equality verified',
            'no_training': True, 'no_new_checkpoint': True, 'no_manifest_mutation': True, 'no_github_action': True,
            'fusion_model_fit': False,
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
        'ensemble4_reference': canonical.get('ensemble4_reference') if canonical else None,
        'fusion_computation': canonical.get('fusion_computation') if canonical else None,
        'weight_curve': canonical.get('weight_curve') if canonical else None,
        'calibration_threshold_selection_05': canonical.get('calibration_threshold_selection_05') if canonical else None,
        'unified_strategy': canonical.get('unified_strategy') if canonical else None,
        'comparisons': canonical.get('comparisons') if canonical else None,
        'quoted_comparison': quoted_comparison,
        'gate': gate_source,
        'gate_summary': gate_summary,
        'hypothesis': agg_hyp,
        'quoted_references': {
            'source_prior_ensemble_aggregate': SOURCE_ENSEMBLE_AGG_REL,
            'source_prior_ensemble_aggregate_sha256': source_hashes.get('prior_ensemble_aggregate_sha256'),
            'source_prior_ensemble_aggregate_sha256_expected': EXPECTED_SOURCE_ENSEMBLE_AGG_SHA256,
            'prior_ensemble_result_paths': PRIOR_ENSEMBLE_RESULT_REL,
            'prior_ensemble_result_sha256_expected': EXPECTED_PRIOR_ENSEMBLE_RESULT_SHA256,
            'source_adapt_aggregate': SOURCE_AGG_REL,
            'source_adapt_aggregate_sha256': source_hashes.get('adapt_aggregate_sha256'),
            'source_adapt_aggregate_sha256_expected': EXPECTED_SOURCE_AGG_SHA256,
            'public_evidence_path': PUBLIC_EVIDENCE_REL,
            'public_evidence_sha256': source_hashes.get('public_evidence_sha256'),
            'public_evidence_sha256_expected': EXPECTED_PUBLIC_EVIDENCE_SHA256,
            'public_checkpoint_manifest_path': PUBLIC_MANIFEST_REL,
            'public_checkpoint_manifest_sha256': source_hashes.get('public_manifest_sha256'),
            'public_commit_expected': EXPECTED_PUBLIC_COMMIT,
            'public_commit_observed': source_hashes.get('public_commit_observed'),
            'adapt150_05_head_seed_mean': QUOTED_EXPECTED['adapt150_05_head_seed_mean'],
            'adapt350_05_head_seed_mean': QUOTED_EXPECTED['adapt350_05_head_seed_mean'],
            'seen_holdout_head_seed_mean_by_variant': refs.get('seen_head_seed_mean_by_variant'),
            'raw_05_baseline': QUOTED_EXPECTED['raw_05_baseline'],
            'raw_seen10_f1': QUOTED_EXPECTED['raw_seen10_f1'],
            'ensemble4_05_baseline': QUOTED_EXPECTED['ensemble4_05_baseline'],
            'hypothesis_constants': QUOTED_EXPECTED['hypothesis_constants'],
            'remote_quoted_constants_verified_in_run': quoted_positive,
            'remote_quoted_constants_errors': refs.get('quoted_agreement_errors', []),
            'scope_caveat': 'Quoted adapt150/adapt350 seed means come from the SHA-256-verified prior ensemble aggregate/public evidence and were reproduced from same-run single-member recomputation; MOT17-05 is target-adapted so only [501,837] holdout is untouched by training/selection.',
        },
        'sources': {
            'source_hashes': source_hashes,
            'source_agreement': source_agreement,
            'direct_sources_agree_all_sequences': sources_agree_ok,
            'quoted_agreement_errors': refs.get('quoted_agreement_errors', []),
            'prior_ensemble_results_cross_host_consistency_rechecked': refs.get('source_agreement', {}).get('note', 'prior ensemble result a/b deterministic equality rechecked'),
        },
        'direct_source_assertions': direct_assertions,
        'published_reproduction': reproduction,
        'consistency': canonical.get('consistency') if canonical else None,
        'cross_host_consistency': cross,
        'evidence_verification': evidence,
        'initial_queue': queue_initial,
        'queue': queue_final,
        'remote_tmp_final_cleanup': remote_final,
        'probes': probes,
        'probes_note': 'Read-only SSH readiness probes (host key, torch/CUDA availability, remote work base absent) were run before claim; no hostname or username is recorded.',
        'runs': runs_out,
        'artifact_sha256': artifact_meta,
        'scripts_sha256': {
            'mot17_proposal_calibration_lowres_fusion_eval.py': sha256_file(EVAL_SCRIPT),
            'run_mot17_proposal_calibration_lowres_fusion_eval.py': sha256_file(RUNNER_SCRIPT),
        },
        'checklist': checklist,
        'limitations': [
            'Evaluation-only wave: no training, no temperature refit, no fusion-model fit, no new checkpoint, no manifest mutation, no GitHub action. Member temperatures are stored checkpoint values used as p_m = sigmoid(logit_m / T_m).',
            'p_H is the fixed predeclared equal-weight mean probability of the four published adapt checkpoints, identical to published ensemble4_mean_prob; no member cherry-picking or subset selection.',
            'The 1920x1080 seen sequences 02/04/09/10 always use p_H at the fixed ensemble4 threshold 0.28 (merged five-sequence calib selection recomputed equal in this run). Only MOT17-05 (640x480) uses fusion s_w = w*p_H + (1-w)*raw_conf.',
            'Primary fusion weight w=0.50 and its single threshold tau are predeclared; tau is selected only on MOT17-05 calib [351,500] over grid 0.05..0.99 step 0.01 maximizing per-proposal F1 (ties: higher precision, higher recall, lower threshold), then frozen on holdout [501,837]. Holdout and seen sequences are never used for selection.',
            'Descriptive w=0.25 and w=0.75 are not admission objects, share identical seen-branch metrics, and never enter the gate or hypothesis; no cherry-picking of w is performed. Optional 2-score logistic fusion was not implemented, so no post-hoc learned fusion parameter is reported.',
            'MOT17-05 is target-adapted in the source checkpoints (adapt150 train [1,150], adapt350 train [1,350], common calib [351,500] used in original selection); it is not completely unseen. Only 05 holdout [501,837] (337 frames) is untouched by training/selection. Old all-837 05 values are historical context only and not directly comparable.',
            'Raw detector baseline uses raw confidence = fixed1920 feature column 0 (det.txt column 6, float32 feature cast to float64; same rows/order as MLP input and proposal matching) with predeclared merged-calib macro-F1 threshold 0.62 recomputed equal in this run; it is a per-proposal confidence baseline, not a tracking/association baseline.',
            'The gate and hypothesis are transparent post-hoc descriptive rules predeclared before running, applied to the whole two-branch strategy as a single evaluation object; not statistical tests; single fixed split, two seeds, no confidence intervals or significance claims. Even an advisory-comparison candidate remains descriptive, effect-free evidence, not a release or execution authorization.',
            'Private MOT17 gt/det/seqinfo were uploaded only to remote temporary storage for this evaluation and removed afterwards; artifacts contain only relative paths, SHA-256 digests, counts and metrics. No remote directory listing, local absolute path, remote username, or explicit remote temporary path is included.',
            'Both GPUHub hosts ran the identical full evaluation as a cross-host replica; cross-host equality is asserted over deterministic result fields (timing/device metadata excluded). Queue tasks were reused terminal MOT17 slots; no new queue task was enqueued.',
        ],
        'timing': {'started_unix': started_unix, 'finished_unix': time.time(), 'wall_seconds': float(wall_seconds)},
    }
    hits = find_forbidden_paths(agg)
    if hits:
        raise RuntimeError('aggregate contains forbidden local/remote user/tmp paths at: ' + ','.join(hits[:10]))
    return agg


def write_summary_files(agg):
    agg_json = json.dumps(agg, ensure_ascii=False, indent=2) + chr(10)
    agg_path = ARTIFACT_ROOT / 'aggregate.json'
    agg_path.write_text(agg_json, encoding='utf-8')
    agg_sha = sha256_file(agg_path)
    (ARTIFACT_ROOT / 'aggregate.sha256').write_text(agg_sha + '  aggregate.json' + chr(10), encoding='utf-8')
    if not (agg.get('weight_curve') and agg.get('ensemble4_reference') and agg.get('raw_baseline') and agg.get('unified_strategy') and agg.get('gate') and agg.get('hypothesis')):
        (ARTIFACT_ROOT / 'README.md').write_text('# MOT17 low-resolution raw+head fusion evaluation\n\nWave: ' + str(agg.get('wave')) + '\nStatus: ' + str(agg.get('status')) + ' (wave_ok=' + str(agg.get('wave_ok')) + ')\n\nRun failed before a complete result was available; see aggregate.json checklist and runs for diagnostics.\n', encoding='utf-8')
        return agg_sha
    e4 = agg['ensemble4_reference']
    raw = agg['raw_baseline']
    wc = agg['weight_curve']
    strat = agg['unified_strategy']
    gate = agg['gate']
    hyp = agg['hypothesis']
    lines = []
    lines.append('# MOT17 proposal-calibration low-resolution raw+head fusion evaluation (evaluation-only)')
    lines.append('')
    lines.append('Wave: ' + agg['wave'])
    lines.append('Status: ' + str(agg['status']) + ' (wave_ok=' + str(agg['wave_ok']) + ')')
    lines.append('Mode: evaluation-only; no training, no temperature/fusion-model fit, no new checkpoint, no manifest mutation, no GitHub action')
    lines.append('Artifact: ' + agg['artifact_root'])
    lines.append('Owner: ' + agg['owner'])
    lines.append('')
    lines.append('## Primary conclusion (whole two-branch strategy; primary w=0.50)')
    lines.append('')
    p05 = wc[PRIMARY_WEIGHT_KEY]['holdout_metrics']
    lines.append('- 05 (640x480) primary fusion w=0.50: threshold ' + format(wc[PRIMARY_WEIGHT_KEY]['selected_threshold_on_05_calib'], '.2f') + ', holdout F1 ' + format(p05['f1'], '.6f') + ', AUROC ' + format(p05['auroc'], '.6f') + ', precision ' + format(p05['precision'], '.6f') + ', recall ' + format(p05['recall'], '.6f') + ', TP/FP/FN/TN ' + str(p05['tp']) + '/' + str(p05['fp']) + '/' + str(p05['fn']) + '/' + str(p05['tn']) + '.')
    lines.append('- 05 raw detector @0.62: F1 ' + format(raw['target_05']['f1'], '.6f') + ', AUROC ' + format(raw['target_05']['auroc'], '.6f') + '; 05 p_H (ensemble4) @0.28: F1 ' + format(e4['target_05']['f1'], '.6f') + ', AUROC ' + format(e4['target_05']['auroc'], '.6f') + '; 05 p_H at 05-calib F1 threshold ' + format(e4['target_05_at_05_calib_f1_threshold']['selected_threshold'], '.2f') + ': F1 ' + format(e4['target_05_at_05_calib_f1_threshold']['holdout_metrics']['f1'], '.6f') + ', AUROC ' + format(e4['target_05_at_05_calib_f1_threshold']['holdout_metrics']['auroc'], '.6f') + '.')
    lines.append('- Seen 1920x1080 branch always p_H @0.28 (identical to published ensemble4): ' + ', '.join(s + ' F1 ' + format(strat['seen'][s]['f1'], '.6f') + '/AUROC ' + format(strat['seen'][s]['auroc'], '.6f') for s in SEEN_SEQUENCES) + '.')
    lines.append('- Gate status: `' + str(gate['status']) + '`; admission label: `' + str(gate['admission_label']) + '`; failed checks: ' + ','.join(gate['failed_checks'] or ['none']) + '; candidate: ' + str(agg['advisory_conclusion']['candidate']) + '.')
    lines.append('- Hypothesis `lowres_raw_head_fusion_bridge`: ' + str(hyp['verdict']) + ' (supported=' + str(hyp['hypothesis_supported']) + '); failed checks: ' + ','.join(hyp['failed_checks'] or ['none']) + '. Primary w=0.50 verdict is final regardless of descriptive w=0.25/0.75.')
    lines.append('')
    lines.append('## MOT17-05 low-resolution fusion weight curve (05 calib [351,500] threshold selection; 05 holdout [501,837])')
    lines.append('')
    lines.append('| weight | role | tau (05 calib) | calib F1 | holdout F1 | holdout AUROC | precision | recall | TP/FP/FN/TN | dF1 vs raw | dAUROC vs raw | dF1 vs e4 | dAUROC vs e4 |')
    lines.append('| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: |')
    for wk in wc:
        r = wc[wk]
        hm = r['holdout_metrics']
        lines.append('| ' + ' | '.join([
            wk + ' (w=' + format(r['weight'], '.2f') + ')',
            r['role'],
            format(r['selected_threshold_on_05_calib'], '.2f'),
            format(r['calib_selected_metrics']['f1'], '.6f'),
            format(hm['f1'], '.6f'),
            format(hm['auroc'], '.6f'),
            format(hm['precision'], '.6f'),
            format(hm['recall'], '.6f'),
            str(hm['tp']) + '/' + str(hm['fp']) + '/' + str(hm['fn']) + '/' + str(hm['tn']),
            format(r['vs_raw_05']['f1_delta'], '+.6f'),
            format(r['vs_raw_05']['auroc_delta'], '+.6f'),
            format(r['vs_ensemble4_05']['f1_delta'], '+.6f'),
            format(r['vs_ensemble4_05']['auroc_delta'], '+.6f'),
        ]) + ' |')
    lines.append('')
    lines.append('Descriptive w=0.25 and w=0.75 are not admission objects and do not enter the gate or hypothesis; full 95-point threshold grid records for each weight and p_H reference are in aggregate.json (`calibration_threshold_selection_05`).')
    lines.append('')
    lines.append('## Seen 1920x1080 holdouts (strategy branch p_H @0.28; identical to published ensemble4)')
    lines.append('')
    lines.append('| sequence | strategy F1 / AUROC | raw F1 / AUROC | ensemble4 F1 / AUROC | dF1 vs raw | dAUROC vs raw |')
    lines.append('| --- | --- | --- | --- | ---: | ---: |')
    for s in SEEN_SEQUENCES:
        ms = strat['seen'][s]
        rs = raw['seen'][s]
        es = e4['seen'][s]
        lines.append('| ' + ' | '.join([
            s,
            format(ms['f1'], '.6f') + ' / ' + format(ms['auroc'], '.6f'),
            format(rs['f1'], '.6f') + ' / ' + format(rs['auroc'], '.6f'),
            format(es['f1'], '.6f') + ' / ' + format(es['auroc'], '.6f'),
            format(ms['f1'] - rs['f1'], '+.6f'),
            format(ms['auroc'] - rs['auroc'], '+.6f'),
        ]) + ' |')
    lines.append('')
    lines.append('## Gate checks (a)-(e)')
    lines.append('')
    for k, v in gate['checks'].items():
        lines.append('- ' + str(k) + ': ' + ('PASS' if v else 'FAIL'))
    lines.append('- Thresholds: 1920 branch ' + format(gate['threshold_used_1920_branch'], '.2f') + ' (recomputed equal from merged calib); 05 branch ' + format(gate['threshold_used_05_branch'], '.2f') + ' (single primary threshold from 05 calib only); seed-level range not-applicable/single-threshold.')
    lines.append('- Evidence 05: F1 ' + format(gate['evidence']['target_05']['f1'], '.6f') + ' vs raw ' + format(gate['evidence']['target_05']['raw_f1'], '.6f') + ' (delta ' + format(gate['evidence']['target_05']['f1_delta'], '+.6f') + '); AUROC ' + format(gate['evidence']['target_05']['auroc'], '.6f') + ' vs raw ' + format(gate['evidence']['target_05']['raw_auroc'], '.6f') + ' (delta ' + format(gate['evidence']['target_05']['auroc_delta'], '+.6f') + ').')
    lines.append('')
    lines.append('## Hypothesis checks (primary w=0.50)')
    lines.append('')
    for k, v in hyp['checks'].items():
        lines.append('- ' + str(k) + ': ' + ('PASS' if v else 'FAIL'))
    lines.append('- ' + str(hyp.get('note', '')))
    lines.append('')
    lines.append('## Integrity, queue and cleanup')
    lines.append('')
    direct_ok = agg['direct_source_assertions'].get('all_ok')
    repro_ok = agg['published_reproduction'].get('all_within_tolerance')
    lines.append('- Direct source hard assertions per sequence (raw baseline, ensemble4, all four single members, strategy branch; directly loaded prior ensemble aggregate/a/b results, adapt aggregate, public evidence): ' + str(direct_ok) + '; row signatures unique across sequences: ' + str(agg['direct_source_assertions'].get('unique_rows_ok')) + '.')
    lines.append('- Published reproduction (single members, raw baseline, ensemble4, quoted adapt150/adapt350 seed means) within 1e-12: ' + str(repro_ok) + '.')
    lines.append('- Checkpoint SHA-256/bytes provenance (source artifacts, published public files, manifest, adapt aggregate, public evidence): ' + str(agg['checkpoint_provenance']['all_match']) + '.')
    lines.append('- Source hashes verified: prior ensemble aggregate ' + str(agg['sources']['source_hashes'].get('prior_ensemble_aggregate_sha256')) + ', adapt aggregate ' + str(agg['sources']['source_hashes'].get('adapt_aggregate_sha256')) + ', public evidence ' + str(agg['sources']['source_hashes'].get('public_evidence_sha256')) + '.')
    lines.append('- Cross-host gpuhub-a/b deterministic result equality: ' + str(agg['cross_host_consistency'].get('all_equal')) + ' (max abs diff ' + str(agg['cross_host_consistency'].get('stats', {}).get('max_abs_diff')) + '); both returncodes zero: ' + str(agg['evidence_verification']['all_runs_returncode_zero']) + '.')
    lines.append('- Per-sequence consistency assertions ok: ' + str((agg['consistency'] or {}).get('ok')) + '; no new checkpoints saved on either host: ' + str(agg['evidence_verification']['all_no_new_checkpoints_saved_remote']) + '; remote output dirs only result.json.')
    lines.append('- Remote temporary work base absent after final cleanup on both hosts: ' + str(all(x.get('base_absent') for x in agg['remote_tmp_final_cleanup'])) + '; final queue leases count ' + str(agg['queue']['lease_count']) + ' (leases=[]: ' + str(agg['queue']['leases_empty']) + '), our task states ' + json.dumps({t['id']: t['state'] for t in agg['queue']['our_tasks']}, sort_keys=True) + ', all done: ' + str(agg['queue']['our_tasks_all_done']) + '.')
    lines.append('- Queue initial digest ' + str(agg['initial_queue'].get('digest')) + ' revision ' + str(agg['initial_queue'].get('revision')) + '; final digest ' + str(agg['queue'].get('digest')) + ' revision ' + str(agg['queue'].get('revision')) + '.')
    lines.append('')
    lines.append('## Artifacts and SHA-256')
    lines.append('')
    for tid in TASKS:
        lines.append('- ' + ARTIFACT_REL + '/' + tid + '/result.json (full per-run result)')
        lines.append('- ' + ARTIFACT_REL + '/' + tid + '/runner_result.json (upload/returncode/SHA/cleanup/release evidence)')
    for rel_path, sha in agg.get('artifact_sha256', {}).items():
        lines.append('- ' + rel_path + ' SHA-256 ' + sha)
    lines.append('- ' + ARTIFACT_REL + '/aggregate.json SHA-256 ' + agg_sha)
    lines.append('- ' + ARTIFACT_REL + '/aggregate.sha256 SHA-256 ' + agg_sha + '  aggregate.json')
    for name, sha in agg['scripts_sha256'].items():
        lines.append('- scripts/' + name + ' SHA-256 ' + sha)
    lines.append('')
    lines.append('Limitations: single fixed split; two seeds; 05 is target-adapted (train + calib used) so only [501,837] holdout is untouched; raw baseline covers [501,837] only; w=0.5 primary predeclared and descriptive w=0.25/0.75 never affect the gate/hypothesis verdict; optional logistic fusion not implemented; no rule was changed; gate/hypothesis are descriptive post-hoc rules, not statistical tests. See aggregate.json limitations for the complete list.')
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
    log(f'starting wave={WAVE} owner={OWNER} tasks={list(TASKS)} artifact_root={ARTIFACT_REL}')
    checks_pre, detail_pre, refs, initial_queue = validate_preconditions(include_private=True, do_probe=True)
    if not checks_pre or not all(checks_pre.values()):
        failed = [k for k, v in checks_pre.items() if not v]
        log('precondition failure: ' + json.dumps({'failed_checks': failed, 'errors': detail_pre.get('errors', [])}, ensure_ascii=False))
        raise SystemExit('preconditions failed; refusing to claim queue tasks: ' + ','.join(failed))
    if not checks_pre.get('queue_leases_empty_before', False):
        raise SystemExit('queue leases are not empty before start; refusing to claim')
    log('preconditions ok; queue leases=[]; probes ready on gpuhub-a/b; prior direct sources and checkpoints verified')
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
            pth = ARTIFACT_ROOT / tid / name
            if pth.exists():
                artifact_meta[f'{ARTIFACT_REL}/{tid}/{name}'] = sha256_file(pth)
    dry_path = ARTIFACT_ROOT / 'dry_run.json'
    if dry_path.exists():
        artifact_meta[f'{ARTIFACT_REL}/dry_run.json'] = sha256_file(dry_path)
    agg = build_aggregate(payloads_by_tid, runs, refs, refs.get('probes', {}), initial_queue, queue_final_status, remote_final, time.perf_counter() - started, started_unix, artifact_meta)
    agg = sanitize_obj(agg)
    hits = find_forbidden_paths(agg)
    if hits:
        raise SystemExit('aggregate sanitization failure: forbidden paths remain')
    agg_sha = write_summary_files(agg)
    readback = load_json(ARTIFACT_ROOT / 'aggregate.json')
    if sha256_file(ARTIFACT_ROOT / 'aggregate.json') != agg_sha:
        raise SystemExit('aggregate readback SHA mismatch')
    log(f"wave aggregate status={agg['status']} wave_ok={agg['wave_ok']} sha256={agg_sha}")
    log('conclusion=' + json.dumps(agg['advisory_conclusion'], ensure_ascii=False, sort_keys=True))
    log('queue_final=' + json.dumps({'leases_empty': agg['queue']['leases_empty'], 'lease_count': agg['queue']['lease_count'], 'our_tasks': agg['queue']['our_tasks'], 'our_tasks_all_done': agg['queue']['our_tasks_all_done'], 'digest': agg['queue']['digest'], 'revision': agg['queue']['revision']}, ensure_ascii=False))
    log('remote_tmp_final=' + json.dumps(agg['remote_tmp_final_cleanup'], ensure_ascii=False))
    if not agg['wave_ok']:
        log('checklist=' + json.dumps(agg['checklist'], ensure_ascii=False))
        raise SystemExit('wave integrity/cleanup failed; see aggregate.json')


if __name__ == '__main__':
    main()

