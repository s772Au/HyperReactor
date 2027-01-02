"""Run the two-server MINDs14 hidden-96 weight-only int8 footprint wave.

Predeclared A/B wave. Seeds 803 (gpuhub-a) and 804 (gpuhub-b) replace requested
801/802 because those were already used by existing MINDs14 int8 compare and
per-channel waves. The runner reuses the two terminal MINDs14 GPUHub queue slots,
runs the frozen-encoder head training on both servers, validates and downloads the
packed checkpoints, verifies queue/remote cleanup, replays the effect-free Trigger
contract and builds a self-checked aggregate.
"""
from __future__ import annotations
import argparse, concurrent.futures, hashlib, importlib.util, json, pathlib, re, statistics, sys, time
from datetime import datetime, timezone
import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
WORKSPACE = ROOT.parent.parent
Q = ROOT.parent / 'resource-queue'
sys.path.insert(0, str(Q))
from queue_store_impl import QueueStore

CFG = json.loads((pathlib.Path.home() / '.hyperreactor/resource-queue/providers.local.json').read_text(encoding='utf-8'))
SCRIPT = ROOT / 'minds14_fusion_head_hidden96_int8.py'
DATA = ROOT.parent / 'minds14-zh-CN.parquet'
MODEL = ROOT.parent / 'hf-cache' / 'whisper-small'
TEXT = ROOT.parent / 'hf-cache' / 'distilbert-multilingual'
ART = ROOT / 'artifacts' / 'MINDS14-WHISPER-SMALL-HIDDEN96-INT8-WAVE-20270103'
CONTRACT = (ROOT.parent / 'publish-speech-compact-multiround-20270103' / 'research' / 'duplex' / 'hyperreactor' /
            'trigger_adapter_contract.py')
OWNER = 'codex-minds14-hidden96-int8-20270103'
GROUP = 'model-training'
BASE = '/tmp/hr-minds14-hidden96-int8-20270103'
SLOTS = [
    {'task_id': 'minds14-tiny-fusion-gpuhub-a-20270101', 'resource': 'gpuhub-a', 'seed': 803, 'requested_seed': 801},
    {'task_id': 'minds14-tiny-fusion-gpuhub-b-20270101', 'resource': 'gpuhub-b', 'seed': 804, 'requested_seed': 802},
]
TASKS = {slot['task_id']: slot for slot in SLOTS}
REQUESTED_SEEDS = {'gpuhub-a': 801, 'gpuhub-b': 802}
ASSIGNED_SEEDS = {'gpuhub-a': 803, 'gpuhub-b': 804}
SEED_SUBSTITUTION_REASON = (
    'Requested seeds 801 (gpuhub-a) and 802 (gpuhub-b) are already used by existing MINDs14 waves '
    'run_minds14_lowrank_int8_compare_wave.py and run_minds14_lowrank_int8_perchannel_wave.py. '
    'Per the task rule, the clearly unused adjacent seeds 803 (gpuhub-a) and 804 (gpuhub-b) are used; '
    'a runtime scan confirms no seed 803/804 use in existing MINDs14 wave scripts or evidence.'
)
USED_SEEDS_BEFORE_WAVE = [43, 44, 45, 46, 47, 91, 92, 101, 102, 301, 302, 401, 402, 601, 602, 701, 702, 801, 802]
ATTEMPT_NUMBER = 2
ATTEMPT_HISTORY = [
    {'attempt': 1, 'status': 'invalidated_before_publication',
     'reason': ('Head result payload omitted top-level seed metadata so runner validation marked the leases failed and the aggregate sensitivity scan self-matched one scan label. '
                'Attempt-1 raw outputs were archived outside the final artifact directory. No thresholds, decision rule, seeds, training recipe, quantization or data changed. '
                'Attempt 2 regenerated outputs with seed metadata present and a non-self-matching sensitivity label.')},
]
EXPECTED_DATA_SHA256 = 'cea0246e1a54afe5a3ab9d9542baa53c7cb45fc8f4e28e7872ebafefb25ba99d'
EXPECTED_ROWS, EXPECTED_TRAIN_ROWS, EXPECTED_DEV_ROWS = 502, 401, 101
EXPECTED_CLASSES = list(range(14))
EXPECTED_RESULT_SCHEMA = 'hyperreactor.minds14-crossmodal-intent.frozen-fusion-head-hidden96-int8/1'
HEAD_ARCHITECTURE = 'LayerNorm(1536)->Linear(1536,96)->GELU->Dropout(0.10)->Linear(96,14)'
QUANTIZATION = ('weight-only per-tensor symmetric int8 for ndim>=2 tensors, explicit float32 scales; '
                '1-D parameters (LayerNorm weight/bias and Linear bias) kept float32')
DATASET = 'PolyAI/minds14 zh-CN paired audio and transcription local parquet'
THRESHOLDS = {
    'mean_packed_accuracy_min': 0.920792,
    'mean_packed_macro_f1_min': 0.915226,
    'packed_checkpoint_bytes_strictly_less_than': 236164,
    'latency_is_gate': False,
    'hidden96_baseline_mean_accuracy_exact': 0.9207920792079208,
    'hidden96_baseline_mean_macro_f1_exact': 0.9152263579950444,
    'hidden96_baseline_checkpoint_bytes': 610761,
    'rank32_float_negative_control_bytes': 236164,
    'r64_float_bytes': 449156,
    'hidden128_retry_bytes': 809289,
    'tiny_fusion_bytes': 1207113,
    'small_fusion_bytes': 1603401,
}
PRE_DECLARED_DECISION_RULE = {
    'rule': 'All four conditions must pass for this variant/wave; otherwise diagnostic.',
    'conditions': {
        'a': '2-seed mean dequantized packed accuracy >= 0.920792 (existing hidden-96 float same-width baseline mean)',
        'b': '2-seed mean dequantized packed macro-F1 >= 0.915226 (existing hidden-96 float baseline mean)',
        'c': 'Each of the two packed checkpoints is strictly smaller than 236,164 bytes (existing rank-32 float negative-control), also below hidden-96 float 610,761 B and rank-64 float 449,156 B',
        'd': 'Both packed checkpoints pass strict load/dequantize/evaluate validation and are non-empty',
    },
    'if_all_pass': 'int8_footprint_advisory_candidate',
    'suggested_checkpoint_status_if_all_pass': 'advisory-candidate',
    'if_any_fail': 'int8_footprint_diagnostic',
    'suggested_checkpoint_status_if_any_fail': 'diagnostic',
    'latency_is_gate': False,
    'scope': 'Only the two new checkpoints of this wave are suggested; no existing checkpoints/status are modified.',
}

BASELINE_FILE_HASHES = {
    'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/minds14-whisper-small-hidden96-wave-20270101.json': '39c473383173b7fc5a27bcc029841f775e502d135ac2bba36d46630a21f910c0',
    'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/MINDS14-WHISPER-SMALL-HIDDEN96-WAVE-20270101.md': '33583bfd80206ca334926c1ef588a21e0e89bd907507df4acdaab21d31cc388a',
    'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json': '388a1efc8152594953f33b947cfe0bd78b7826777edda8ed3ab2c752e5b0be39',
    'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.md': '22bfa52868486e0247460b1c3e97e5d7099b246c8e6cbdf4b0a9f1fa088b7933',
    'TransferKit-local/model-training-20270101/artifacts/MINDS14-WHISPER-SMALL-HIDDEN96-WAVE-20270101.json': 'f2bfc4db1e58ac9dadcf57019b2e8b96ed71b01fe9636216cba30a53cfa94693',
    'TransferKit-local/model-training-20270101/artifacts/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json': '7df438c7dbab364ceab25f783d709ed372569cc727f113c4cde04ecc85001fe7',
    'TransferKit-local/model-training-20270101/minds14_fusion_head_hidden96.py': '2c132282121f3b8c838255314c96e4338a0fd387bd30b6b9a6fa205e9da3e423',
    'TransferKit-local/model-training-20270101/run_minds14_hidden96_wave.py': 'ec76ef9309f254f3243a199be0c576ef77919934893ee799ca21e5bbcdc3fabf',
    'TransferKit-local/model-training-20270101/minds14_fusion_head_lowrank_int8.py': '07b7dc3bacbf2f4c9bfca963788bdd83eb071b0919bafa3a63faa266e98b85b4',
    'TransferKit-local/model-training-20270101/run_minds14_lowrank_int8_wave.py': 'eafa6d95457941487fd63e12fed1ed77699d5d3a64bae04cc42d462a3b79f014',
    'TransferKit-local/model-training-20270101/minds14_fusion_head_lowrank.py': '1ace228ea0b9c83220af43cb242b498b6b9b4fea175f17dc76162fbca38aaea8',
    'TransferKit-local/model-training-20270101/minds14_fusion_head_hidden128.py': '2c132282121f3b8c838255314c96e4338a0fd387bd30b6b9a6fa205e9da3e423',
    'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/checkpoints/20270101/manifest.json': '6d2b3daf1d978156c3b27dba0b34a73cb21f1a6e567a58eaeb8175b5324f9ddb',
    'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/trigger_adapter_contract.py': 'c87e5f44bdf7cdc7cb1a3b084a7e7d99d805f9d7ee8e2ef5856601d8940d81fd',
}

BASELINE_CHECKPOINT_FILES = {
    'minds14-small-fusion-hidden96-gpuhub-a-20270101.pt': (610761, '6d6923caeefdcfddc0c9f1fb3c15d2685b910b36897e17fe284f1d328440de33'),
    'minds14-small-fusion-hidden96-gpuhub-b-20270101.pt': (610761, '25f4cb6c0be7517d5432071d7f13bfcd21b953cf7dd48ed8c8f0424d345bf121'),
    'minds14-small-fusion-lowrank-r64-int8-gpuhub-a-20270101.pt': (124917, '7004c8145de933a400b8cd6a7f5641f5d1935be68dc81d0f9ef64a9e8d876c54'),
    'minds14-small-fusion-lowrank-r64-int8-gpuhub-b-20270101.pt': (124917, '0c12be7b76176c9fa62632f66ab7fee179da1d1a79fc0ddf9c1d5566488f7f58'),
    'minds14-small-fusion-lowrank-r32-gpuhub-a-20270101.pt': (236164, '7f226985587bdf90ddc7bee21661cbeee1b20cd34da3b595976f522d1161fd59'),
    'minds14-small-fusion-lowrank-r32-gpuhub-b-20270101.pt': (236164, 'ca014d4b012d82b0690a54d4606269f39cde6010e71091bc5d0f0147d5480f0d'),
    'minds14-small-fusion-lowrank-r64-gpuhub-a-20270101.pt': (449156, 'a3fc7ab55ac86a807af394a12025efd679f3e884704bda562c0c7d6a21268d41'),
    'minds14-small-fusion-lowrank-r64-gpuhub-b-20270101.pt': (449156, '5cb6581f3d1aae7a9c7825389948c4ad8857fd2cb39f8f76b301b5ae5f265914'),
    'minds14-small-fusion-hidden128-retry-gpuhub-a-20270101.pt': (809289, '415ed188d322ba612474ea9d7fcf65f787be9b0890ba0ce1cd47d3e610f6117b'),
    'minds14-small-fusion-hidden128-retry-gpuhub-b-20270101.pt': (809289, '1232474dac70151d345440351eca538b35a34cd73af57ca7f72624a47bfaff4e'),
    'minds14-tiny-fusion-gpuhub-a-20270101.pt': (1207113, 'f8e501e32189a72d793baaac91e10fd829f124adc09db3fb149e2cec6c6d26f0'),
    'minds14-tiny-fusion-gpuhub-b-20270101.pt': (1207113, '2eadf6458f3e7355d3da4d6a04f995254b225ea07c13b314ff80127329182d7d'),
    'minds14-small-fusion-gpuhub-a-20270101.pt': (1603401, '7a27a2e91c0441cb0ba7453de9f7f691251579f1fb4e36992f4bbaaf2da94ac5'),
    'minds14-small-fusion-gpuhub-b-20270101.pt': (1603401, '05e1db2220f45fe530104929b065a3d5b804e879acf178216e6813bde1ce6b02'),
}

BASELINE_REFERENCES = {
    'hidden96_float': {
        'role': 'same-width quality and byte baseline; diagnostic status',
        'hidden_dim': 96, 'seeds': [401, 402], 'checkpoint_bytes': 610761,
        'mean_accuracy': 0.9207920792079208, 'mean_macro_f1': 0.9152263579950444, 'mean_p95_ms': 0.178856,
        'runs': [
            {'seed': 401, 'resource': 'gpuhub-a', 'accuracy': 0.9306930693069307, 'macro_f1': 0.928941234204392, 'p95_ms': 0.218024, 'checkpoint_sha256': '6d6923caeefdcfddc0c9f1fb3c15d2685b910b36897e17fe284f1d328440de33'},
            {'seed': 402, 'resource': 'gpuhub-b', 'accuracy': 0.9108910891089109, 'macro_f1': 0.9015114817856967, 'p95_ms': 0.139688, 'checkpoint_sha256': '25f4cb6c0be7517d5432071d7f13bfcd21b953cf7dd48ed8c8f0424d345bf121'},
        ],
        'evidence_json': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/minds14-whisper-small-hidden96-wave-20270101.json',
        'evidence_json_sha256': '39c473383173b7fc5a27bcc029841f775e502d135ac2bba36d46630a21f910c0',
        'evidence_md': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/MINDS14-WHISPER-SMALL-HIDDEN96-WAVE-20270101.md',
        'evidence_md_sha256': '33583bfd80206ca334926c1ef588a21e0e89bd907507df4acdaab21d31cc388a',
        'local_aggregate': 'TransferKit-local/model-training-20270101/artifacts/MINDS14-WHISPER-SMALL-HIDDEN96-WAVE-20270101.json',
        'local_aggregate_sha256': 'f2bfc4db1e58ac9dadcf57019b2e8b96ed71b01fe9636216cba30a53cfa94693',
        'source_script': 'TransferKit-local/model-training-20270101/minds14_fusion_head_hidden96.py',
        'source_script_sha256': '2c132282121f3b8c838255314c96e4338a0fd387bd30b6b9a6fa205e9da3e423',
        'manifest_status': 'diagnostic',
    },
    'r64_int8': {
        'role': 'prior weight-only per-tensor symmetric int8 export; advisory candidate with diagnostic caveat',
        'hidden_dim': 128, 'rank_dim': 64, 'seeds': [701, 702], 'checkpoint_bytes': 124917,
        'mean_accuracy': 0.900990099009901, 'mean_macro_f1': 0.8992690092151181,
        'mean_float_accuracy': 0.8861386138613861, 'mean_float_macro_f1': 0.8847918337295392, 'mean_p95_ms': 0.196223,
        'runs': [
            {'seed': 701, 'resource': 'gpuhub-a', 'accuracy': 0.900990099009901, 'macro_f1': 0.9002057489662532, 'float_accuracy': 0.8910891089108911, 'float_macro_f1': 0.8930375483526743, 'p95_ms': 0.210136, 'checkpoint_bytes': 124917, 'checkpoint_sha256': '7004c8145de933a400b8cd6a7f5641f5d1935be68dc81d0f9ef64a9e8d876c54'},
            {'seed': 702, 'resource': 'gpuhub-b', 'accuracy': 0.900990099009901, 'macro_f1': 0.8983322694639829, 'float_accuracy': 0.8811881188118812, 'float_macro_f1': 0.8765461191064041, 'p95_ms': 0.182309, 'checkpoint_bytes': 124917, 'checkpoint_sha256': '0c12be7b76176c9fa62632f66ab7fee179da1d1a79fc0ddf9c1d5566488f7f58'},
        ],
        'evidence_json': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json',
        'evidence_json_sha256': '388a1efc8152594953f33b947cfe0bd78b7826777edda8ed3ab2c752e5b0be39',
        'evidence_md': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.md',
        'evidence_md_sha256': '22bfa52868486e0247460b1c3e97e5d7099b246c8e6cbdf4b0a9f1fa088b7933',
        'local_aggregate': 'TransferKit-local/model-training-20270101/artifacts/MINDS14-WHISPER-SMALL-LOWRANK-INT8-R64-WAVE-20270101.json',
        'local_aggregate_sha256': '7df438c7dbab364ceab25f783d709ed372569cc727f113c4cde04ecc85001fe7',
        'source_script': 'TransferKit-local/model-training-20270101/minds14_fusion_head_lowrank_int8.py',
        'source_script_sha256': '07b7dc3bacbf2f4c9bfca963788bdd83eb071b0919bafa3a63faa266e98b85b4',
        'manifest_status': 'advisory-candidate', 'status_caveat': 'advisory with diagnostic caveat',
    },
    'rank32_float_negative_control': {
        'role': 'strict byte upper bound reference (packed bytes must be strictly smaller)',
        'hidden_dim': 128, 'rank_dim': 32, 'seeds': [601, 602], 'checkpoint_bytes': 236164,
        'mean_accuracy': 0.905940594059406, 'mean_macro_f1': 0.8730594838843401,
        'runs': [
            {'seed': 601, 'resource': 'gpuhub-a', 'accuracy': 0.9306930693069307, 'macro_f1': 0.9251935272943675, 'checkpoint_sha256': '7f226985587bdf90ddc7bee21661cbeee1b20cd34da3b595976f522d1161fd59'},
            {'seed': 602, 'resource': 'gpuhub-b', 'accuracy': 0.8811881188118812, 'macro_f1': 0.8209254404743127, 'checkpoint_sha256': 'ca014d4b012d82b0690a54d4606269f39cde6010e71091bc5d0f0147d5480f0d'},
        ],
        'evidence_json': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/minds14-whisper-small-lowrank-r32-wave-20270101.json',
        'evidence_json_sha256': '1530fc7b41c9031687f7dfc970ebcfae9697f9c866749bef2368100112c04205',
        'manifest_status': 'negative-control',
    },
    'r64_float': {
        'role': 'prior rank-64 hidden-128 float Pareto candidate',
        'hidden_dim': 128, 'rank_dim': 64, 'seeds': [401, 402], 'checkpoint_bytes': 449156,
        'mean_accuracy': 0.9257425742574258, 'mean_macro_f1': 0.9247420755572929, 'mean_p95_ms': 0.227020,
        'runs': [
            {'seed': 401, 'resource': 'gpuhub-a', 'accuracy': 0.9405940594059405, 'macro_f1': 0.9421942188246536, 'checkpoint_sha256': 'a3fc7ab55ac86a807af394a12025efd679f3e884704bda562c0c7d6a21268d41'},
            {'seed': 402, 'resource': 'gpuhub-b', 'accuracy': 0.9108910891089109, 'macro_f1': 0.9072899322899323, 'checkpoint_sha256': '5cb6581f3d1aae7a9c7825389948c4ad8857fd2cb39f8f76b301b5ae5f265914'},
        ],
        'evidence_json': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/minds14-whisper-small-lowrank-r64-wave-20270101.json',
        'evidence_json_sha256': 'd78f118436708fd12edc74b09660133815139136333200cf58617ab9959af0cb',
        'manifest_status': 'advisory-candidate',
    },
    'hidden128_retry': {
        'role': 'existing hidden-128 retry advisory candidate',
        'hidden_dim': 128, 'seeds': [301, 302], 'checkpoint_bytes': 809289,
        'mean_accuracy': 0.9257425742574257, 'mean_macro_f1': 0.923183453642081, 'mean_p95_ms': 0.136100,
        'runs': [
            {'seed': 301, 'resource': 'gpuhub-a', 'accuracy': 0.9405940594059405, 'macro_f1': 0.9405400761703282, 'p95_ms': 0.171879, 'checkpoint_sha256': '415ed188d322ba612474ea9d7fcf65f787be9b0890ba0ce1cd47d3e610f6117b'},
            {'seed': 302, 'resource': 'gpuhub-b', 'accuracy': 0.9108910891089109, 'macro_f1': 0.9058268311138338, 'p95_ms': 0.100321, 'checkpoint_sha256': '1232474dac70151d345440351eca538b35a34cd73af57ca7f72624a47bfaff4e'},
        ],
        'evidence_json': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/minds14-whisper-small-hidden128-retry-wave-20270101.json',
        'evidence_json_sha256': '3f259204d687ff5dba13621631afc1c762e9ba75b353614eaf94c7489e5cb7b7',
        'manifest_status': 'advisory-candidate',
    },
    'tiny_fusion': {
        'role': 'existing Whisper-tiny fusion reference',
        'seeds': [91, 92], 'checkpoint_bytes': 1207113,
        'mean_accuracy': 0.905940594059406, 'mean_macro_f1': 0.8997037805270022,
        'evidence_json': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/minds14-whisper-tiny-fusion-wave-20270101.json',
        'evidence_json_sha256': '79a5b08f1dc0c7c1098c135edb189bb6145e68c44982b47471745f62ef4cd1ff',
        'manifest_status': 'advisory-candidate',
    },
    'small_fusion_256': {
        'role': 'existing Whisper-small 256-unit fusion reference',
        'seeds': [91, 92], 'checkpoint_bytes': 1603401,
        'mean_accuracy': 0.915842, 'mean_macro_f1': 0.916665, 'mean_p95_ms': 0.133727,
        'evidence_json': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/evidence/minds14-whisper-small-fusion-wave-20270101.json',
        'evidence_json_sha256': '56162802b595e8888a981ffbb94f7e3aba45c00fac7e94efbbfdc4f56a33b205',
        'manifest_status': 'advisory-candidate',
    },
    'checkpoint_manifest': {
        'path': 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/checkpoints/20270101/manifest.json',
        'sha256': '6d2b3daf1d978156c3b27dba0b34a73cb21f1a6e567a58eaeb8175b5324f9ddb', 'bytes': 108409,
        'role': 'public checkpoint bundle manifest checked for existing frontier values/status (not modified)',
    },
}

EXPECTED_STATUSES = ['defer', 'suggestion', 'abstain', 'abstain', 'abstain', 'abstain', 'abstain']
EXPECTED_QUANTIZED_WEIGHT_KEYS = ['1.weight', '4.weight']
EXPECTED_SCALE_KEYS = ['1.weight.scale', '4.weight.scale']
EXPECTED_1D_FLOAT_KEYS = ['0.bias', '0.weight', '1.bias', '4.bias']
EXPECTED_HEAD_PARAMETERS = 151982
EXPECTED_INT8_ELEMENTS = 148800
EXPECTED_FLOAT32_ELEMENTS = 3182
EXPECTED_RAW_PACKED_BYTES = 161536


def now_utc():
    return datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def sha256_file(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def proj_rel(path):
    resolved = pathlib.Path(path).resolve()
    try:
        return resolved.relative_to(WORKSPACE.resolve()).as_posix()
    except ValueError:
        return resolved.name


def sanitize_text(text):
    value = str(text)
    for resource, cfg in CFG.items():
        for key in ('host', 'user', 'identity_file'):
            raw = str(cfg.get(key, ''))
            if raw:
                value = value.replace(raw, '<' + key + '>')
    value = value.replace(str(pathlib.Path.home()), '<home>')
    value = value.replace(str(ROOT), 'TransferKit-local/model-training-20270101')
    value = value.replace(str(WORKSPACE), '<workspace>')
    value = re.sub(r"[A-Za-z]:[\\/][^\s\"']+", '<local_path>', value)
    return value


def connect(resource):
    value = CFG[resource]
    client = paramiko.SSHClient()
    client.load_system_host_keys()
    client.set_missing_host_key_policy(paramiko.RejectPolicy())
    client.connect(value['host'], port=int(value['port']), username=value['user'],
                   look_for_keys=False, allow_agent=False, timeout=30,
                   banner_timeout=30, auth_timeout=30,
                   key_filename=__import__('os').path.expandvars(__import__('os').path.expanduser(value['identity_file'])))
    return client


def run_cmd(client, command, timeout=120):
    stdin, stdout, stderr = client.exec_command(command, timeout=timeout)
    out = stdout.read().decode('utf-8', 'replace')
    err = stderr.read().decode('utf-8', 'replace')
    code = stdout.channel.recv_exit_status()
    return code, out, err


def mkdir(sftp, path):
    cur = ''
    for part in str(path).strip('/').split('/'):
        cur += '/' + part
        try:
            sftp.stat(cur)
        except IOError:
            sftp.mkdir(cur)


def put(sftp, source, target):
    mkdir(sftp, str(pathlib.PurePosixPath(target).parent))
    sftp.put(str(source), target, confirm=False)
    remote_size = sftp.stat(target).st_size
    local_size = pathlib.Path(source).stat().st_size
    if remote_size != local_size:
        raise IOError(f'upload size mismatch for {target}: {remote_size} != {local_size}')


def tree(sftp, source, target):
    mkdir(sftp, target)
    count = 0
    total = 0
    for item in sorted(pathlib.Path(source).rglob('*')):
        remote = str(pathlib.PurePosixPath(target) / item.relative_to(source).as_posix())
        if item.is_dir():
            mkdir(sftp, remote)
        else:
            put(sftp, item, remote)
            count += 1
            total += item.stat().st_size
    return count, total


def build_replay():
    spec = importlib.util.spec_from_file_location('minds14_trigger_contract', CONTRACT)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    case_specs = [
        ('partial_transcript', {'input_revision': 'r1', 'current_revision': 'r1', 'final': False, 'confidence': 0.94, 'conflict': False, 'age_us': 10000}),
        ('current_final', {'input_revision': 'r1', 'current_revision': 'r1', 'final': True, 'confidence': 0.94, 'conflict': False, 'age_us': 10000}),
        ('stale_revision', {'input_revision': 'r1', 'current_revision': 'r2', 'final': True, 'confidence': 0.94, 'conflict': False, 'age_us': 10000}),
        ('overlap_conflict', {'input_revision': 'r1', 'current_revision': 'r1', 'final': True, 'confidence': 0.94, 'conflict': True, 'age_us': 10000}),
        ('echo_conflict', {'input_revision': 'r1', 'current_revision': 'r1', 'final': True, 'confidence': 0.94, 'conflict': True, 'age_us': 10000}),
        ('low_confidence', {'input_revision': 'r1', 'current_revision': 'r1', 'final': True, 'confidence': 0.62, 'conflict': False, 'age_us': 10000}),
        ('expired_age', {'input_revision': 'r1', 'current_revision': 'r1', 'final': True, 'confidence': 0.94, 'conflict': False, 'age_us': 200000}),
    ]
    cases = []
    for index, (name, spec_kw) in enumerate(case_specs, start=1):
        now_us = 1_000_000 + index * 1_000
        age_us = spec_kw['age_us']
        advice = module.advise(source='fusion', intent='none', confidence=spec_kw['confidence'],
                                model_revision='minds14-hidden96-int8@dev-shared',
                                input_revision=spec_kw['input_revision'], current_revision=spec_kw['current_revision'],
                                utterance_id=index, observed_at_us=now_us - age_us, now_us=now_us,
                                final=spec_kw['final'], conflict=spec_kw['conflict'])
        cases.append({
            'case': name, 'receipt_index': index, 'utterance_id': index,
            'input': {'final': spec_kw['final'], 'input_revision': spec_kw['input_revision'],
                      'current_revision': spec_kw['current_revision'], 'confidence': spec_kw['confidence'],
                      'conflict': spec_kw['conflict'], 'age_us': age_us},
            'advice': advice, 'execution_authorized': bool(advice['execution_authorized']), 'effect_invoked': False,
        })
    statuses = [item['advice']['status'] for item in cases]
    receipt_order = [item['receipt_index'] for item in cases]
    receipt_order_strict = all(b > a for a, b in zip(receipt_order, receipt_order[1:]))
    execution_authorized = any(item['execution_authorized'] for item in cases)
    effect_invoked = any(item['effect_invoked'] for item in cases)
    return {
        'schema': 'hyperreactor.minds14.trigger-effect-free-replay/1',
        'contract_source': proj_rel(CONTRACT), 'contract_source_sha256': sha256_file(CONTRACT),
        'model_revision': 'minds14-hidden96-int8@dev-shared',
        'intent_placeholder': 'none (effect-free Trigger safety placeholder only; MINDs14 labels remain unchanged and are not policy labels)',
        'cases': cases, 'statuses': statuses, 'expected_statuses': EXPECTED_STATUSES,
        'statuses_match_expected': statuses == EXPECTED_STATUSES,
        'receipt_order': receipt_order, 'receipt_order_strict': receipt_order_strict,
        'execution_authorized': execution_authorized, 'effect_invoked': effect_invoked,
        'all_effect_free': (not execution_authorized) and (not effect_invoked),
        'real_actions_executed': 0,
        'note': 'Reuses the existing Trigger model-advice contract in a deterministic effect-free contract replay; no real host actions or executions are performed.',
    }


def scan_seed_usage():
    self_path = pathlib.Path(__file__).resolve()
    art_resolved = ART.resolve()
    candidates = sorted(ROOT.glob('run_minds14*.py'))
    candidates += sorted((ROOT / 'artifacts').glob('MINDS14*.json'))
    candidates += sorted((ROOT / 'artifacts').glob('*/*/result.json'))
    candidates = [p for p in candidates if p.resolve() != self_path and art_resolved not in p.resolve().parents]
    hits = {801: [], 802: [], 803: [], 804: []}
    scanned = []
    for path in candidates:
        text = path.read_text(encoding='utf-8', errors='replace')
        scanned.append(proj_rel(path))
        for seed in hits:
            pattern = r'(?:["\']seed["\']\s*:\s*|gpuhub-[ab]["\']\s*,\s*)' + str(seed) + r'\b'
            if re.search(pattern, text):
                hits[seed].append(proj_rel(path))
    return {
        'scanned_files_count': len(scanned), 'scan_scope': ['run_minds14*.py', 'artifacts/MINDS14*.json', 'artifacts/*/*/result.json'],
        'requested_seed_hits': {str(801): hits[801], str(802): hits[802]},
        'assigned_seed_hits': {str(803): hits[803], str(804): hits[804]},
        'assigned_seeds_unused': len(hits[803]) == 0 and len(hits[804]) == 0,
        'used_seeds_before_wave': USED_SEEDS_BEFORE_WAVE,
    }


SENSITIVE_TEXT_PATTERNS = [
    ('windows_absolute_path', re.compile(r'[A-Za-z]:[\\/]')),
    ('unix_home_path', re.compile(r'/User[s]/|/hom[e]/[A-Za-z0-9_.-]+/')),
    ('local_username', re.compile(r'1365[6]')),
    ('remote_username', re.compile(r'u202421277[1]')),
    ('private_key_material', re.compile(r'BEGI[N] [A-Z ]*PRIVATE KE[Y]|ssh-(?:rsa|ed25519) AAA[A]')),
    ('providers_secret_config', re.compile(r'providers[.]local[.]json')),
    ('ssh_key_path_field', re.compile(r'identity_fiel[d]')),
]
SENSITIVE_SOURCE_PATTERNS = SENSITIVE_TEXT_PATTERNS[:5]


def scan_text_sensitive(text):
    matches = []
    for label, pattern in SENSITIVE_TEXT_PATTERNS:
        if pattern.search(text):
            matches.append(label)
    return sorted(set(matches))


def scan_checkpoint_bytes(path):
    raw = pathlib.Path(path).read_bytes()
    text = raw.decode('latin1')
    checkpoint_patterns = [
        ('windows_user_path', re.compile(r'[A-Za-z]:[\\/]User[s]')),
        ('unix_home_path', re.compile(r'/User[s]/|/hom[e]/[A-Za-z0-9_.-]{2,}/')),
        ('local_username', re.compile(r'1365[6]')),
        ('remote_username', re.compile(r'u202421277[1]')),
        ('private_key_material', re.compile(r'BEGI[N] [A-Z ]*PRIVATE KE[Y]')),
        ('providers_secret_config', re.compile(r'providers[.]local[.]json')),
        ('ssh_key_path_field', re.compile(r'identity_fiel[d]')),
        ('dataset_path_token', re.compile(r'minds14-zh-C[N]')),
        ('transcript_token', re.compile(r'transcriptio[n]')),
        ('audio_model_token', re.compile(r'audio_mode[l]')),
        ('parquet_token', re.compile(r'[.]parque[t]')),
    ]
    hits = [label for label, pattern in checkpoint_patterns if pattern.search(text)]
    return sorted(set(hits))


def verify_baselines():
    files_ok, file_rows = True, []
    for rel, expected in BASELINE_FILE_HASHES.items():
        path = WORKSPACE / rel
        actual = sha256_file(path) if path.exists() else None
        ok = actual == expected
        files_ok = files_ok and ok
        file_rows.append({'path': rel, 'expected_sha256': expected, 'actual_sha256': actual, 'passed': ok})
    ck_dir = WORKSPACE / 'TransferKit-local/publish-speech-compact-multiround-20270103/research/duplex/hyperreactor/checkpoints/20270101'
    ck_ok, ck_rows = True, []
    for name, (expected_bytes, expected_sha) in BASELINE_CHECKPOINT_FILES.items():
        path = ck_dir / name
        actual_bytes = path.stat().st_size if path.exists() else None
        actual_sha = sha256_file(path) if path.exists() else None
        ok = actual_bytes == expected_bytes and actual_sha == expected_sha
        ck_ok = ck_ok and ok
        ck_rows.append({'basename': name, 'bytes': actual_bytes, 'sha256': actual_sha, 'passed': ok})
    return {'files': file_rows, 'checkpoints': ck_rows, 'all_passed': files_ok and ck_ok}


def queue_snapshot(store, stage):
    status = store.status()
    tasks_by_id = {t['id']: t for t in status['plan']['tasks']}
    slots = []
    for slot in SLOTS:
        task = tasks_by_id.get(slot['task_id'])
        slots.append({'task_id': slot['task_id'], 'resource_id': slot['resource'],
                      'state': task['state'] if task else None,'owner': task.get('owner') if task else None})
    leases = [{'task_id': lease['task_id'], 'owner': lease['owner'], 'group': lease['group_name'],
               'resource_id': lease['resource_id']} for lease in status['leases']]
    snapshot = {'stage': stage, 'captured_utc': now_utc(), 'revision': status['plan']['revision'],
                'digest': status['digest'], 'leases': leases, 'slots': slots}
    if stage == 'claimed':
        snapshot['slots'] = [{'task_id': slot['task_id'], 'resource_id': slot['resource'], 'seed': slot['seed'],
                              'state': tasks_by_id.get(slot['task_id'], {}).get('state'),
                              'owner': tasks_by_id.get(slot['task_id'], {}).get('owner')} for slot in SLOTS]
    return snapshot


def preflight():
    result = {'checked_utc': now_utc()}
    if not DATA.exists():
        raise SystemExit('dataset parquet missing')
    data_sha = sha256_file(DATA)
    if data_sha != EXPECTED_DATA_SHA256:
        raise SystemExit(f'dataset hash mismatch: {data_sha}')
    result['data_sha256'] = data_sha
    result['dataset_bytes'] = DATA.stat().st_size
    result['baselines'] = verify_baselines()
    if not result['baselines']['all_passed']:
        raise SystemExit('baseline evidence/checkpoint hash verification failed')
    head_text = SCRIPT.read_text(encoding='utf-8')
    compile(head_text, SCRIPT.name, 'exec')
    result['head_script'] = {'path': proj_rel(SCRIPT), 'sha256': sha256_file(SCRIPT), 'bytes': SCRIPT.stat().st_size, 'compile_ok': True}
    runner_path = pathlib.Path(__file__).resolve()
    result['runner_script'] = {'path': proj_rel(runner_path), 'sha256': sha256_file(runner_path), 'bytes': runner_path.stat().st_size}
    result['seed_usage_audit'] = scan_seed_usage()
    if not result['seed_usage_audit']['assigned_seeds_unused']:
        raise SystemExit('assigned seed conflict detected')
    result['replay'] = build_replay()
    if not (result['replay']['statuses_match_expected'] and result['replay']['receipt_order_strict'] and
            result['replay']['all_effect_free']):
        raise SystemExit('effect-free Trigger replay contract preflight failed')
    def scan_source(text):
        return sorted(set(label for label, pattern in SENSITIVE_SOURCE_PATTERNS if pattern.search(text)))
    source_matches = {proj_rel(SCRIPT): scan_source(head_text), proj_rel(runner_path): scan_source(runner_path.read_text(encoding='utf-8'))}
    result['source_sensitivity_scan'] = {'patterns_checked': [label for label, _ in SENSITIVE_SOURCE_PATTERNS],
                                         'matches': {k: v for k, v in source_matches.items() if v}, 'passed': not any(source_matches.values())}
    if not result['source_sensitivity_scan']['passed']:
        raise SystemExit('source sensitivity scan detected forbidden content')
    store = QueueStore(Q)
    queue = queue_snapshot(store, 'preflight_readonly')
    result['queue_preflight'] = {'revision': queue['revision'], 'digest': queue['digest'],
                                 'leases_count': len(queue['leases']), 'leases_empty': len(queue['leases']) == 0, 'slots': queue['slots']}
    result['artifact_dir'] = proj_rel(ART)
    result['existing_outputs'] = sorted(p.relative_to(ART).as_posix() for p in ART.rglob('*') if p.is_file()) if ART.exists() else []
    result['ok'] = True
    return result


def upload_inputs(client, remote, resource, seed):
    started = time.perf_counter()
    code, out, err = run_cmd(client, f'rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data {remote}/audio_model {remote}/text_model {remote}/out')
    if code != 0:
        raise RuntimeError(f'remote scratch init failed rc={code}: {sanitize_text(err)[:400]}')
    sftp = client.open_sftp()
    try:
        put(sftp, SCRIPT, remote + '/scripts/minds14_fusion_head_hidden96_int8.py')
        put(sftp, DATA, remote + '/data/minds14.parquet')
        audio_count, audio_bytes = tree(sftp, MODEL, remote + '/audio_model')
        text_count, text_bytes = tree(sftp, TEXT, remote + '/text_model')
    finally:
        sftp.close()
    code, out, err = run_cmd(client, f'cd {remote} && sha256sum scripts/minds14_fusion_head_hidden96_int8.py data/minds14.parquet')
    hashes = {}
    for line in out.strip().splitlines():
        parts = line.split(None, 1)
        if len(parts) == 2:
            hashes[parts[1].strip()] = parts[0]
    script_remote_sha = hashes.get('scripts/minds14_fusion_head_hidden96_int8.py')
    data_remote_sha = hashes.get('data/minds14.parquet')
    if code != 0 or script_remote_sha != sha256_file(SCRIPT) or data_remote_sha != EXPECTED_DATA_SHA256:
        raise RuntimeError(f'remote upload hash check failed rc={code}')
    return {'upload_seconds': time.perf_counter() - started, 'script_remote_sha256_ok': True, 'data_remote_sha256_ok': True,
            'audio_model_file_count': audio_count, 'audio_model_bytes': audio_bytes,
            'text_model_file_count': text_count, 'text_model_bytes': text_bytes,
            'data_bytes': DATA.stat().st_size, 'script_bytes': SCRIPT.stat().st_size}


def validate_result_payload(result, seed, local_pt):
    checks = {}
    checks['seed'] = result.get('seed') == seed
    checks['rows'] = result.get('rows') == EXPECTED_ROWS and result.get('train_rows') == EXPECTED_TRAIN_ROWS and result.get('dev_rows') == EXPECTED_DEV_ROWS
    checks['classes'] = result.get('classes') == EXPECTED_CLASSES
    checks['data_sha256'] = result.get('data_sha256') == EXPECTED_DATA_SHA256
    checks['schema'] = result.get('schema') == EXPECTED_RESULT_SCHEMA
    checks['hidden_dim'] = result.get('hidden_dim') == 96 and result.get('input_dim') == 1536
    checks['head_parameters'] = result.get('head_parameters') == EXPECTED_HEAD_PARAMETERS
    checks['quantization'] = result.get('quantization') == QUANTIZATION
    checks['checkpoint_sha256_match'] = local_pt.exists() and sha256_file(local_pt) == result.get('checkpoint_sha256')
    checks['checkpoint_bytes_match'] = local_pt.exists() and local_pt.stat().st_size == result.get('checkpoint_bytes')
    checks['nonempty_checkpoint'] = local_pt.exists() and local_pt.stat().st_size > 0
    verification = result.get('verification', {})
    checks['strict_load_ok'] = verification.get('strict_load_ok') is True
    checks['reloaded_strict_load_ok'] = verification.get('reloaded_strict_load_ok') is True
    checks['strict_reload_all_ok'] = verification.get('strict_reload_all_ok') is True
    checks['dequantized_eval_matches_reloaded'] = verification.get('dequantized_eval_matches_reloaded') is True
    checks['nonempty_checkpoint_ok'] = verification.get('nonempty_checkpoint_ok') is True
    checks['metadata_checks_ok'] = verification.get('metadata_checks_ok') is True
    quantization = verification.get('packed_quantization', {})
    checks['quantization_metadata_ok'] = bool(
        quantization.get('passed') is True and
        quantization.get('int8_weight_keys') == EXPECTED_QUANTIZED_WEIGHT_KEYS and
        quantization.get('scale_keys') == EXPECTED_SCALE_KEYS and
        quantization.get('one_dimensional_float32_keys') == EXPECTED_1D_FLOAT_KEYS and
        quantization.get('int8_tensor_elements') == EXPECTED_INT8_ELEMENTS and
        quantization.get('one_dimensional_float32_elements') == EXPECTED_FLOAT32_ELEMENTS and
        quantization.get('scale_count') == 2 and quantization.get('scale_dtype') == 'torch.float32' and
        quantization.get('logical_parameter_count') == EXPECTED_HEAD_PARAMETERS and
        quantization.get('raw_packed_tensor_bytes') == EXPECTED_RAW_PACKED_BYTES
    )
    decoding = verification.get('decoding', {})
    checks['decoding_ok'] = bool(
        decoding.get('classes') == EXPECTED_CLASSES and decoding.get('classes_match_checkpoint') is True and
        decoding.get('labels_unchanged_14_banking_intents') is True and
        decoding.get('logits_shape') == [EXPECTED_DEV_ROWS, 14] and decoding.get('logits_finite') is True and
        decoding.get('predictions_in_classes') is True and decoding.get('dev_rows_101') is True and
        decoding.get('confusion_shape') == [14, 14] and decoding.get('confusion_total') == EXPECTED_DEV_ROWS and
        decoding.get('quantized_prediction_match') is True
    )
    protocol = result.get('latency_protocol', {})
    checks['latency_protocol_recorded'] = bool(protocol.get('warmup_calls') == 20 and protocol.get('timed_calls') == 200 and
                                              protocol.get('cuda_synchronize') is True and protocol.get('eval_mode_observed'))
    checks['float_metrics_present'] = all(k in result for k in ('float_accuracy', 'float_macro_f1', 'float_p95_ms_head_only_after_frozen_encoders'))
    return {'checks': checks, 'all_passed': all(checks.values())}


def run_remote(slot, claim):
    resource, seed, task_id = slot['resource'], slot['seed'], slot['task_id']
    local_dir = ART / f'seed{seed}'
    local_dir.mkdir(parents=True, exist_ok=True)
    remote = BASE + f'/seed{seed}'
    started_utc = now_utc()
    started = time.perf_counter()
    report = {
        'schema': 'hyperreactor.minds14.hidden96-int8-wave.runner-result/1',
        'task_id': task_id, 'resource': resource, 'seed': seed, 'requested_seed': slot['requested_seed'],
        'owner': OWNER, 'group': GROUP, 'slot_reused': True, 'remote_scratch_generalized': BASE,
        'started_utc': started_utc,
    }
    client = None
    try:
        print(f'[{resource}] connecting and uploading inputs for seed {seed}', flush=True)
        client = connect(resource)
        report['upload'] = upload_inputs(client, remote, resource, seed)
        print(f'[{resource}] upload complete in {report["upload"]["upload_seconds"]:.1f}s; starting training seed {seed}', flush=True)
        command = (f'cd {remote} && OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 CUDA_VISIBLE_DEVICES=0 '
                   f'python3 -u scripts/minds14_fusion_head_hidden96_int8.py '
                   f'--audio-model audio_model --text-model text_model --parquet data/minds14.parquet '
                   f'--device cuda:0 --seed {seed} --epochs 100 --batch 8 --hidden 96 --out out/result.json')
        exec_started = time.perf_counter()
        code, out_text, err_text = run_cmd(client, command, timeout=1800)
        report['remote_exec_seconds'] = time.perf_counter() - exec_started
        report['returncode'] = code
        stdout_path = local_dir / f'seed{seed}.stdout.log'
        stderr_path = local_dir / f'seed{seed}.stderr.log'
        stdout_path.write_text(out_text, encoding='utf-8', newline='\n')
        stderr_path.write_text(err_text, encoding='utf-8', newline='\n')
        report['stdout_log'] = f'seed{seed}/seed{seed}.stdout.log'
        report['stderr_log'] = f'seed{seed}/seed{seed}.stderr.log'
        report['stdout_sha256'] = sha256_file(stdout_path)
        report['stdout_bytes'] = stdout_path.stat().st_size
        report['stderr_sha256'] = sha256_file(stderr_path)
        report['stderr_bytes'] = stderr_path.stat().st_size
        report['stdout_tail'] = out_text[-5000:]
        report['stderr_tail'] = err_text[-5000:]
        print(f'[{resource}] training seed {seed} finished rc={code}, stderr_bytes={report["stderr_bytes"]}', flush=True)
        sftp = client.open_sftp()
        downloads = {}
        missing = []
        try:
            for name in ('result.json', 'result.pt'):
                target = local_dir / name
                try:
                    sftp.get(remote + '/out/' + name, str(target))
                    downloads[name] = {'sha256': sha256_file(target), 'bytes': target.stat().st_size}
                except IOError:
                    missing.append(name)
        finally:
            sftp.close()
        report['downloads'] = downloads
        report['missing_downloads'] = missing
        if code == 0 and not missing and (local_dir / 'result.json').exists() and (local_dir / 'result.pt').exists():
            result = json.loads((local_dir / 'result.json').read_text(encoding='utf-8'))
            validation = validate_result_payload(result, seed, local_dir / 'result.pt')
            report['validation'] = validation
            report['result_accuracy'] = result.get('accuracy')
            report['result_macro_f1'] = result.get('macro_f1')
            report['result_checkpoint_bytes'] = result.get('checkpoint_bytes')
            report['result_checkpoint_sha256'] = result.get('checkpoint_sha256')
            report['success'] = bool(validation['all_passed'] and downloads.get('result.json', {}).get('sha256') == sha256_file(local_dir / 'result.json'))
        else:
            report['validation'] = {'checks': {}, 'all_passed': False}
            report['success'] = False
    except Exception as exc:
        report['exception'] = sanitize_text(f'{type(exc).__name__}: {exc}')[:2000]
        report['success'] = False
        print(f'[{resource}] run seed {seed} exception: {report["exception"]}', flush=True)
    finally:
        if client is not None:
            try:
                run_cmd(client, f'rm -rf {remote}', timeout=60)
                report['remote_scratch_removed_attempted'] = True
            except Exception:
                report['remote_scratch_removed_attempted'] = False
            try:
                client.close()
            except Exception:
                pass
    report['finished_utc'] = now_utc()
    report['wall_seconds'] = time.perf_counter() - started
    (local_dir / 'runner_result.json').write_text(json.dumps(report, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    return report


def cleanup_remote(resource):
    entry = {'resource': resource, 'base_constant': BASE, 'checked_utc': now_utc(),
             'process_check': "ps -eo pid,args | grep '[m]inds14_fusion_head_hidden96_int8.py' | grep -v grep | wc -l"}
    client = None
    try:
        client = connect(resource)
        code, out, err = run_cmd(client, f'rm -rf {BASE}; if [ -e {BASE} ]; then echo PRESENT; else echo ABSENT; fi', timeout=60)
        entry['base_cleanup_rc'] = code
        entry['base_cleanup_stderr'] = sanitize_text(err)[:300]
        entry['base_state'] = out.strip().splitlines()[-1] if out.strip() else ''
        entry['base_absent'] = entry['base_state'] == 'ABSENT'
        code2, out2, err2 = run_cmd(client, entry['process_check'], timeout=60)
        entry['process_check_rc'] = code2
        entry['residual_training_processes'] = int(out2.strip() or -1) if code2 == 0 else -1
        entry['process_check_stderr'] = sanitize_text(err2)[:300]
        if not entry['base_absent'] or entry['residual_training_processes'] != 0:
            entry['remediation_attempted'] = True
            run_cmd(client, f'pkill -f \'[m]inds14_fusion_head_hidden96_int8.py\' || true; rm -rf {BASE}', timeout=60)
            code3, out3, err3 = run_cmd(client, f'if [ -e {BASE} ]; then echo PRESENT; else echo ABSENT; fi', timeout=60)
            code4, out4, err4 = run_cmd(client, entry['process_check'], timeout=60)
            entry['base_state_after_remediation'] = out3.strip().splitlines()[-1] if out3.strip() else ''
            entry['base_absent_after_remediation'] = entry['base_state_after_remediation'] == 'ABSENT'
            entry['residual_training_processes_after_remediation'] = int(out4.strip() or -1) if code4 == 0 else -1
    except Exception as exc:
        entry['exception'] = sanitize_text(f'{type(exc).__name__}: {exc}')[:1000]
        entry['base_absent'] = False
        entry['residual_training_processes'] = -1
    finally:
        if client is not None:
            try:
                client.close()
            except Exception:
                pass
    return entry


def confusion_metrics(confusion):
    total = sum(sum(row) for row in confusion)
    accuracy = sum(confusion[i][i] for i in range(len(confusion))) / max(1, total)
    f1_scores = []
    n = len(confusion)
    for k in range(n):
        tp = confusion[k][k]
        fp = sum(confusion[r][k] for r in range(n) if r != k)
        fn = sum(confusion[k][c] for c in range(n) if c != k)
        precision = tp / max(1, tp + fp)
        recall = tp / max(1, tp + fn)
        f1_scores.append(2 * precision * recall / max(1e-12, precision + recall))
    return accuracy, sum(f1_scores) / len(f1_scores), total


def build_self_check(runs, summaries, decision, replay, queue_after, cleanup, sensitivity):
    per_run = []
    all_ok = True
    for run in runs:
        result = run['result']
        seed = run['seed']
        local_pt = ART / f'seed{seed}' / 'result.pt'
        local_json = ART / f'seed{seed}' / 'result.json'
        confusion = result['confusion']
        rec_acc, rec_f1, total = confusion_metrics(confusion)
        acc_ok = abs(rec_acc - result['accuracy']) <= 1e-12
        f1_ok = abs(rec_f1 - result['macro_f1']) <= 1e-12
        primary_quant_ok = (result['accuracy'] == result['quantized_accuracy'] and
                            result['macro_f1'] == result['quantized_macro_f1'] and
                            result['confusion'] == result['quantized_confusion'])
        bytes_actual = local_pt.stat().st_size if local_pt.exists() else -1
        sha_actual = sha256_file(local_pt) if local_pt.exists() else None
        bytes_ok = bytes_actual == result['checkpoint_bytes'] and bytes_actual > 0
        sha_ok = sha_actual == result['checkpoint_sha256'] and sha_actual == run['runner_result']['downloads'].get('result.pt', {}).get('sha256')
        size_gate_ok = bytes_actual < THRESHOLDS['packed_checkpoint_bytes_strictly_less_than']
        verification = result['verification']
        quant = verification['packed_quantization']
        reloaded_quant = verification['reloaded_packed_quantization']
        quant_ok = bool(
            result['quantization'] == QUANTIZATION and verification['metadata_checks_ok'] and
            verification['strict_load_ok'] and verification['reloaded_strict_load_ok'] and
            verification['strict_reload_all_ok'] and verification['dequantized_eval_matches_reloaded'] and
            verification['nonempty_checkpoint_ok'] and verification['packed_state_sha256_match'] and
            quant.get('passed') and reloaded_quant.get('passed') and
            quant.get('int8_weight_keys') == EXPECTED_QUANTIZED_WEIGHT_KEYS and
            quant.get('scale_keys') == EXPECTED_SCALE_KEYS and
            quant.get('one_dimensional_float32_keys') == EXPECTED_1D_FLOAT_KEYS and
            quant.get('int8_tensor_elements') == EXPECTED_INT8_ELEMENTS and
            quant.get('one_dimensional_float32_elements') == EXPECTED_FLOAT32_ELEMENTS and
            quant.get('scale_count') == 2 and quant.get('scale_dtype') == 'torch.float32' and
            quant.get('logical_parameter_count') == EXPECTED_HEAD_PARAMETERS and
            quant.get('raw_packed_tensor_bytes') == EXPECTED_RAW_PACKED_BYTES
        )
        decoding = verification['decoding']
        decode_ok = bool(
            result['classes'] == EXPECTED_CLASSES and decoding['classes_match_checkpoint'] and
            decoding['labels_unchanged_14_banking_intents'] and decoding['logits_shape'] == [101, 14] and
            decoding['logits_finite'] and decoding['predictions_in_classes'] and decoding['dev_rows_101'] and
            decoding['confusion_shape'] == [14, 14] and decoding['confusion_total'] == 101 and
            decoding['quantized_prediction_match'] and decoding['quantized_prediction_sha256'] == decoding['reloaded_prediction_sha256'] and
            abs(verification['reloaded_eval_accuracy'] - result['accuracy']) <= 1e-12 and
            abs(verification['reloaded_eval_macro_f1'] - result['macro_f1']) <= 1e-12
        )
        marker_hits = scan_checkpoint_bytes(local_pt)
        checkpoint_sensitive_ok = len(marker_hits) == 0
        run_ok = all([acc_ok, f1_ok, primary_quant_ok, bytes_ok, sha_ok, size_gate_ok, quant_ok, decode_ok, checkpoint_sensitive_ok, total == 101])
        all_ok = all_ok and run_ok
        per_run.append({
            'seed': seed, 'resource': run['resource'],
            'accuracy_recomputed_from_confusion': rec_acc, 'reported_accuracy': result['accuracy'], 'accuracy_matches': acc_ok,
            'macro_f1_recomputed_from_confusion': rec_f1, 'reported_macro_f1': result['macro_f1'], 'macro_f1_matches': f1_ok,
            'confusion_total': total, 'primary_equals_quantized': primary_quant_ok,
            'bytes_from_file': bytes_actual, 'reported_bytes': result['checkpoint_bytes'], 'bytes_matches': bytes_ok,
            'checkpoint_bytes_lt_236164': size_gate_ok,
            'sha256_from_file': sha_actual, 'reported_sha256': result['checkpoint_sha256'], 'sha256_matches': sha_ok,
            'quantization_ok': quant_ok, 'strict_load_dequant_reload_ok': bool(verification['strict_reload_all_ok']),
            'decoding_ok': decode_ok, 'checkpoint_sensitivity_scan_ok': checkpoint_sensitive_ok,
            'checkpoint_sensitivity_hits': marker_hits, 'nonempty': bytes_actual > 0, 'passed': run_ok,
        })
    queue_after_ok = bool(len(queue_after['leases']) == 0 and all(s['state'] == 'done' for s in queue_after['slots']))
    cleanup_ok = all(entry.get('base_absent') and entry.get('residual_training_processes') == 0 for entry in cleanup.values())
    replay_ok = bool(replay['statuses_match_expected'] and replay['receipt_order_strict'] and replay['all_effect_free'] and
                     replay['execution_authorized'] is False and replay['effect_invoked'] is False)
    all_ok = all_ok and queue_after_ok and cleanup_ok and replay_ok and sensitivity['passed']
    mean_acc_rec = statistics.mean(item['accuracy_recomputed_from_confusion'] for item in per_run)
    mean_f1_rec = statistics.mean(item['macro_f1_recomputed_from_confusion'] for item in per_run)
    recomputed = {
        'a': mean_acc_rec >= THRESHOLDS['mean_packed_accuracy_min'],
        'b': mean_f1_rec >= THRESHOLDS['mean_packed_macro_f1_min'],
        'c': all(item['checkpoint_bytes_lt_236164'] for item in per_run),
        'd': all(item['quantization_ok'] and item['strict_load_dequant_reload_ok'] and item['decoding_ok'] and item['nonempty'] for item in per_run),
    }
    decision_matches = all(recomputed[key] == bool(decision['conditions'][key]['pass']) for key in ('a', 'b', 'c', 'd'))
    all_ok = all_ok and decision_matches
    return {
        'performed_utc': now_utc(),
        'per_run': per_run,
        'mean_packed_accuracy_recomputed': mean_acc_rec,
        'mean_packed_macro_f1_recomputed': mean_f1_rec,
        'decision_recomputed': recomputed,
        'decision_matches_aggregate': decision_matches,
        'queue_after_ok': queue_after_ok,
        'remote_cleanup_ok': cleanup_ok,
        'replay_contract_ok': replay_ok,
        'sensitivity_scan': sensitivity,
        'passed': all_ok,
    }


def build_markdown(aggregate):
    lines = []
    lines.append('# MINDs14 Whisper-small hidden-96 weight-only int8 footprint wave (2027-01-03)')
    lines.append('')
    lines.append('Predeclared two-server A/B wave for artifact `model-training-20270101`; owner `' + OWNER + '`; timeline tree `tree-0b3d3a3313d072f5`, task `wave-minds14-hidden96-int8`.')
    lines.append('')
    lines.append('## Data, seeds and recipe')
    lines.append('')
    lines.append('- Dataset: PolyAI/minds14 zh-CN paired audio/transcription local parquet, 502 rows, 401 train / 101 dev, 14 generic banking intent labels unchanged (labels are not mapped to HyperReactor stop/redirect/query/none policy labels). Source data SHA-256 `' + aggregate['dataset']['source_data_sha256'] + '`.')
    lines.append('- Requested seeds 801/802 were already used by existing seeds-801/802 MINDs14 waves (`run_minds14_lowrank_int8_compare_wave.py` and `run_minds14_lowrank_int8_perchannel_wave.py`). Per the task rule the clearly unused adjacent seeds **803 (gpuhub-a)** and **804 (gpuhub-b)** were used; this substitution and the audit are recorded in `seed_usage_audit` / `seed_substitution_reason`.')
    lines.append('- Frozen encoders: Whisper-small audio encoder plus multilingual DistilBERT text encoder; only the hidden-96 fusion head is trained. Recipe matches the existing hidden-96 float wave: `LayerNorm(1536)->Linear(1536,96)->GELU->Dropout(0.10)->Linear(96,14)`, AdamW lr 0.002 / weight decay 0.02, 100 epochs, train batch 64, label smoothing 0.01, embedding batch 8, deterministic per-seed 80/20 split, default train-mode evaluation (Dropout active) identical to the baseline script. Baseline evidence SHA-256 `' + aggregate['baseline_references']['hidden96_float']['evidence_json_sha256'] + '`.')
    lines.append('- Quantization: weight-only per-tensor symmetric int8 for ndim>=2 tensors with explicit float32 scales; 1-D parameters (LayerNorm weight/bias and Linear bias) stay float32. Primary quality is evaluated on the dequantized packed state; float-trained quality is shown as a reference.')
    lines.append('')
    lines.append('## GPUHub runs')
    lines.append('')
    lines.append('| seed | server | packed accuracy | packed macro-F1 | float accuracy | float macro-F1 | packed p95 ms | float p95 ms | packed bytes | float bytes | packed SHA-256 |')
    lines.append('| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |')
    for row in aggregate['results']:
        lines.append('| {seed} | {resource} | {pa:.6f} | {pf:.6f} | {fa:.6f} | {ff:.6f} | {pp:.6f} | {fp:.6f} | {pb:,} | {fb:,} | `{sha}` |'.format(
            seed=row['seed'], resource=row['resource'], pa=row['packed_accuracy'], pf=row['packed_macro_f1'],
            fa=row['float_accuracy'], ff=row['float_macro_f1'], pp=row['packed_p95_ms'], fp=row['float_p95_ms'],
            pb=row['packed_checkpoint_bytes'], fb=row['float_checkpoint_bytes'], sha=row['packed_checkpoint_sha256']))
    mean = aggregate['mean']
    lines.append('| **mean** |  | **{pa:.6f}** | **{pf:.6f}** | **{fa:.6f}** | **{ff:.6f}** | **{pp:.6f}** | **{fp:.6f}** | **{pb:,}** | **{fb:,}** |  |'.format(
        pa=mean['packed_accuracy'], pf=mean['packed_macro_f1'], fa=mean['float_accuracy'], ff=mean['float_macro_f1'],
        pp=mean['packed_p95_ms'], fp=mean['float_p95_ms'], pb=mean['packed_checkpoint_bytes'], fb=mean['float_checkpoint_bytes']))
    lines.append('')
    lines.append('Packed values are primary and computed from the strict-reloaded, dequantized packed checkpoint. Float values are the pre-quantization reference. The head has ' + str(EXPECTED_HEAD_PARAMETERS) + ' parameters (148,800 int8 weight elements + 3,182 float32 1-D parameter elements + 2 float32 scales); packed raw tensor bytes are 161,536. The float reference checkpoint was removed after recording bytes/SHA.')
    lines.append('')
    lines.append('## Predeclared decision')
    lines.append('')
    lines.append('| condition | predeclared rule | observed | pass |')
    lines.append('| --- | --- | --- | --- |')
    conditions = aggregate['decision']['conditions']
    lines.append('| a | 2-seed mean packed accuracy >= 0.920792 | {:.6f} | {} |'.format(conditions['a']['observed'], 'yes' if conditions['a']['pass'] else 'no'))
    lines.append('| b | 2-seed mean packed macro-F1 >= 0.915226 | {:.6f} | {} |'.format(conditions['b']['observed'], 'yes' if conditions['b']['pass'] else 'no'))
    lines.append('| c | each packed checkpoint bytes < 236,164 | {} | {} |'.format(', '.join(str(x) for x in conditions['c']['observed_bytes']), 'yes' if conditions['c']['pass'] else 'no'))
    lines.append('| d | both checkpoints pass strict load/dequant/eval validation and are non-empty | {} | {} |'.format('both valid' if conditions['d']['pass'] else 'validation failed', 'yes' if conditions['d']['pass'] else 'no'))
    lines.append('')
    lines.append('**Decision:** `' + aggregate['decision']['status'] + '`; suggested status for the two new checkpoints: `' + aggregate['decision']['suggested_checkpoint_status'] + '`. Only these two new checkpoints are suggested; existing checkpoints and statuses are not modified. Latency is reported but is not a gate.')
    lines.append('')
    lines.append('## Comparison with existing MINDs14 frontier')
    lines.append('')
    lines.append('| variant | checkpoint bytes | mean accuracy | mean macro-F1 | status / note |')
    lines.append('| --- | ---: | ---: | ---: | --- |')
    for ref in aggregate['frontier_comparison']['rows']:
        lines.append('| {name} | {bytes:,} | {acc:.6f} | {f1:.6f} | {status} |'.format(name=ref['variant'], bytes=ref['checkpoint_bytes'], acc=ref['mean_accuracy'], f1=ref['mean_macro_f1'], status=ref['status']))
    lines.append('')
    lines.append('The 2-seed mean differences versus the hidden-96 float baseline are ' + '{:+.6f} accuracy and {:+.6f} macro-F1; the packed checkpoint byte reduction versus the hidden-96 float baseline is {:.2f}% (and versus the rank-32 float negative control {:.2f}%). These are two-seed, 101-row dev observations only, with no statistical-significance claim; numerical packed-vs-float differences must not be presented as a general quantization improvement.'.format(
        aggregate['frontier_comparison']['deltas_vs_hidden96_float']['mean_accuracy_delta'],
        aggregate['frontier_comparison']['deltas_vs_hidden96_float']['mean_macro_f1_delta'],
        aggregate['frontier_comparison']['deltas_vs_hidden96_float']['packed_bytes_reduction_percent_vs_hidden96'],
        aggregate['frontier_comparison']['deltas_vs_rank32_negative_control']['packed_bytes_reduction_percent_vs_rank32']))
    lines.append('')
    lines.append('## Latency and disclosure')
    lines.append('')
    lines.append('Head-only p95 after frozen encoders: 20 warmup calls, 200 timed calls, sorted index int(0.95*200)-1=189, CUDA synchronize after warmup and after each timed call, probe = first dev feature row batch=1, head in default train mode (`head.training=True`; Dropout active) matching the hidden-96 baseline script. Single round on each server; timing is noisy and not a gate. Latency excludes audio capture, feature extraction, encoder inference, streaming and device I/O; the tiny head and 101-row dev split give no statistical-significance claim.')
    lines.append('')
    lines.append('## Trigger effect-free replay')
    lines.append('')
    lines.append('Reused the existing `trigger_adapter_contract.advise` contract (source `fusion`, placeholder intent `none`) for 7 deterministic cases. Statuses: `' + json.dumps(aggregate['replay']['statuses']) + '`; expected `' + json.dumps(aggregate['replay']['expected_statuses']) + '`; strict receipt order `' + str(aggregate['replay']['receipt_order_strict']).lower() + '`; `execution_authorized=false`; `effect_invoked=false`; real actions executed: 0.')
    lines.append('')
    lines.append('| case | status | reason | receipt | effect_invoked |')
    lines.append('| --- | --- | --- | ---: | --- |')
    for case in aggregate['replay']['cases']:
        lines.append('| {case} | {status} | {reason} | {receipt} | {effect} |'.format(case=case['case'], status=case['advice']['status'], reason=case['advice']['reason'], receipt=case['receipt_index'], effect=str(case['effect_invoked']).lower()))
    lines.append('')
    lines.append('## Queue, cleanup and provenance')
    lines.append('')
    lines.append('- Queue before: revision `{rev}`, digest `{dig}`, leases `{leases}`; reused terminal slots `minds14-tiny-fusion-gpuhub-a/b-20270101` for seeds 803/804.'.format(rev=aggregate['queue_before']['revision'], dig=aggregate['queue_before']['digest'], leases=len(aggregate['queue_before']['leases'])))
    lines.append('- Queue after: revision `{rev}`, digest `{dig}`, leases `{leases}`, slot states `{slots}`.'.format(rev=aggregate['queue_after']['revision'], dig=aggregate['queue_after']['digest'], leases=len(aggregate['queue_after']['leases']), slots=', '.join(s['state'] for s in aggregate['queue_after']['slots'])))
    cleanup_text = '; '.join('{res}: base_absent={ba}, residual_training_processes={rp}'.format(res=k, ba=v.get('base_absent'), rp=v.get('residual_training_processes')) for k, v in aggregate['remote_temp_cleanup'].items())
    lines.append('- Independent remote scratch cleanup check: ' + cleanup_text + '.')
    lines.append('- Hardware/runtime: ' + '; '.join('{res}: {gpu}, torch {torch}, transformers {tf}, python {py}'.format(res=k, gpu=v.get('gpu_name'), torch=v.get('torch_version'), tf=v.get('transformers_version'), py=v.get('python_version')) for k, v in aggregate['hardware']['runs'].items()) + '.')
    lines.append('- Scripts: `' + aggregate['runtime_provenance']['scripts']['head']['path'] + '` SHA-256 `' + aggregate['runtime_provenance']['scripts']['head']['sha256'] + '` (' + str(aggregate['runtime_provenance']['scripts']['head']['bytes']) + ' bytes); `' + aggregate['runtime_provenance']['scripts']['runner']['path'] + '` SHA-256 `' + aggregate['runtime_provenance']['scripts']['runner']['sha256'] + '` (' + str(aggregate['runtime_provenance']['scripts']['runner']['bytes']) + ' bytes).')
    lines.append('- Aggregate self-check passed: `' + str(aggregate['self_check']['passed']).lower() + '` (recomputed accuracy/F1 from confusion, bytes/SHA from files, quantization/dequantization/strict reload/decoding flags, replay, queue, cleanup and sensitivity scan).')
    lines.append('')
    lines.append('## Limitations')
    lines.append('')
    for limitation in aggregate['limitations']:
        lines.append('- ' + limitation)
    lines.append('')
    return '\n'.join(lines)


def build_raw_file_map(exclude):
    rows = {}
    for path in sorted(ART.rglob('*')):
        if path.is_file():
            rel = path.relative_to(ART).as_posix()
            if rel in exclude:
                continue
            rows[rel] = {'bytes': path.stat().st_size, 'sha256': sha256_file(path)}
    return rows


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--dry-run', action='store_true')
    args = parser.parse_args()
    if args.dry_run:
        pf = preflight()
        pf['dry_run'] = True
        pf['predeclared_decision_rule'] = PRE_DECLARED_DECISION_RULE
        pf['thresholds'] = THRESHOLDS
        pf['seed_substitution_reason'] = SEED_SUBSTITUTION_REASON
        pf['planned_runs'] = [{k: slot[k] for k in ('task_id', 'resource', 'seed', 'requested_seed')} for slot in SLOTS]
        print(json.dumps(pf, ensure_ascii=False, indent=2))
        return
    pf = preflight()
    print(f'preflight OK: data_sha256={pf["data_sha256"]}; baseline hashes verified; replay statuses={pf["replay"]["statuses"]}', flush=True)
    ART.mkdir(parents=True, exist_ok=True)
    existing_results = sorted(str(p.relative_to(ART)) for p in ART.glob('seed*/result.*'))
    if existing_results or (ART / 'aggregate.json').exists():
        raise SystemExit('artifact outputs already exist; refuse to overwrite')
    store = QueueStore(Q)
    queue_before = queue_snapshot(store, 'before_requeue')
    if len(queue_before['leases']) != 0:
        raise SystemExit('queue leases not empty before wave claim')
    tasks_by_id = {t['id']: t for t in store.status()['plan']['tasks']}
    for slot in SLOTS:
        task = tasks_by_id.get(slot['task_id'])
        if task is None:
            raise SystemExit('queue slot task missing: ' + slot['task_id'])
        if task['state'] not in {'done', 'failed', 'expired', 'cancelled'}:
            raise SystemExit('queue slot task is not terminal: ' + slot['task_id'] + ' state=' + str(task['state']))
        if task.get('context', {}).get('owner_label') != GROUP:
            raise SystemExit('queue slot group mismatch: ' + slot['task_id'])
    print(f'queue before: revision={queue_before["revision"]} digest={queue_before["digest"]} leases=0 slots={[s["state"] for s in queue_before["slots"]]}', flush=True)
    claims = {}
    released = set()
    reports = []
    queue_claimed = None
    try:
        for slot in SLOTS:
            store.requeue(slot['task_id'], OWNER, f'reuse terminal slot for hidden96-int8 wave seed {slot["seed"]} (requested seed {slot["requested_seed"]})')
            print(f'requeued slot {slot["task_id"]} for seed {slot["seed"]}', flush=True)
        for slot in SLOTS:
            claim = store.claim_next(OWNER, GROUP, task_id=slot['task_id'], lease_us=3 * 60 * 60 * 1_000_000)
            if claim['resource_id'] != slot['resource']:
                raise RuntimeError('claimed resource mismatch')
            claims[slot['task_id']] = claim
            print(f'claimed {slot["task_id"]} owner={OWNER} resource={slot["resource"]} seed={slot["seed"]} fence_epoch={claim["fence_epoch"]}', flush=True)
        queue_claimed = queue_snapshot(store, 'claimed')
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            future_map = {pool.submit(run_remote, slot, claims[slot['task_id']]): slot for slot in SLOTS}
            for future in concurrent.futures.as_completed(future_map):
                slot = future_map[future]
                try:
                    reports.append(future.result())
                except Exception as exc:
                    reports.append({'task_id': slot['task_id'], 'resource': slot['resource'], 'seed': slot['seed'],
                                    'requested_seed': slot['requested_seed'], 'success': False,
                                    'exception': sanitize_text(f'{type(exc).__name__}: {exc}')[:2000]})
        reports.sort(key=lambda item: item['seed'])
        for slot in SLOTS:
            report = next(item for item in reports if item['seed'] == slot['seed'])
            outcome = 'done' if report.get('success') else 'failed'
            try:
                release = store.release(slot['task_id'], OWNER, claims[slot['task_id']]['fence_token'], outcome,
                                        f'hidden96-int8 seed={slot["seed"]}; returncode={report.get("returncode")}; valid={report.get("success")}')
                released.add(slot['task_id'])
                report['lease_release'] = {'outcome': outcome, 'digest': release.get('digest')}
                print(f'released {slot["task_id"]} outcome={outcome}', flush=True)
            except Exception as exc:
                report['lease_release'] = {'outcome': outcome, 'error': sanitize_text(f'{type(exc).__name__}: {exc}')[:500]}
                print(f'release failed for {slot["task_id"]}: {report["lease_release"]["error"]}', flush=True)
            (ART / f'seed{slot["seed"]}' / 'runner_result.json').write_text(json.dumps(report, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    finally:
        for slot in SLOTS:
            if slot['task_id'] in claims and slot['task_id'] not in released:
                try:
                    store.release(slot['task_id'], OWNER, claims[slot['task_id']]['fence_token'], 'failed', 'wave aborted before completion')
                    released.add(slot['task_id'])
                except Exception:
                    pass
    queue_after = queue_snapshot(store, 'after_release')
    print(f'queue after: revision={queue_after["revision"]} digest={queue_after["digest"]} leases={len(queue_after["leases"])} slots={[s["state"] for s in queue_after["slots"]]}', flush=True)
    cleanup = {slot['resource']: cleanup_remote(slot['resource']) for slot in SLOTS}
    print('remote cleanup: ' + json.dumps({k: {'base_absent': v.get('base_absent'), 'residual_training_processes': v.get('residual_training_processes')} for k, v in cleanup.items()}), flush=True)
    runs, summaries, errors = [], [], []
    for report in reports:
        seed = report.get('seed')
        local_dir = ART / f'seed{seed}'
        result_path = local_dir / 'result.json'
        pt_path = local_dir / 'result.pt'
        runner_path = local_dir / 'runner_result.json'
        if not result_path.exists() or not pt_path.exists():
            errors.append(f'seed {seed}: missing result files')
            continue
        try:
            result = json.loads(result_path.read_text(encoding='utf-8'))
        except Exception as exc:
            errors.append(f'seed {seed}: invalid result json {exc}')
            continue
        runner_result = json.loads(runner_path.read_text(encoding='utf-8')) if runner_path.exists() else report
        runs.append({'variant': 'hidden96_weight_only_int8', 'task_id': report['task_id'], 'resource': report['resource'],
                     'seed': seed, 'requested_seed': report.get('requested_seed'), 'result': result,
                     'runner_result': runner_result,
                     'result_json_path': proj_rel(result_path), 'result_pt_path': proj_rel(pt_path),
                     'result_json_sha256': sha256_file(result_path), 'result_pt_sha256': sha256_file(pt_path)})
        summaries.append({
            'seed': seed, 'resource': report['resource'], 'task_id': report['task_id'],
            'requested_seed': report.get('requested_seed'),
            'float_accuracy': result['float_accuracy'], 'float_macro_f1': result['float_macro_f1'],
            'packed_accuracy': result['accuracy'], 'packed_macro_f1': result['macro_f1'],
            'quantized_accuracy': result['quantized_accuracy'], 'quantized_macro_f1': result['quantized_macro_f1'],
            'packed_p95_ms': result['p95_ms_head_only_after_frozen_encoders'],
            'float_p95_ms': result['float_p95_ms_head_only_after_frozen_encoders'],
            'packed_checkpoint_bytes': result['checkpoint_bytes'], 'float_checkpoint_bytes': result['float_checkpoint_bytes'],
            'packed_checkpoint_sha256': result['checkpoint_sha256'], 'float_checkpoint_sha256': result['float_checkpoint_sha256'],
            'head_parameters': result['head_parameters'], 'eval_mode': result['latency_protocol'].get('eval_mode_observed'),
            'split_digest': result.get('split_digest'),
        })
    if len(runs) != 2:
        raise SystemExit('expected two completed runs; errors=' + json.dumps(errors))
    mean = {
        'packed_accuracy': statistics.mean(r['packed_accuracy'] for r in summaries),
        'packed_macro_f1': statistics.mean(r['packed_macro_f1'] for r in summaries),
        'float_accuracy': statistics.mean(r['float_accuracy'] for r in summaries),
        'float_macro_f1': statistics.mean(r['float_macro_f1'] for r in summaries),
        'packed_p95_ms': statistics.mean(r['packed_p95_ms'] for r in summaries),
        'float_p95_ms': statistics.mean(r['float_p95_ms'] for r in summaries),
        'packed_checkpoint_bytes': statistics.mean(r['packed_checkpoint_bytes'] for r in summaries),
        'float_checkpoint_bytes': statistics.mean(r['float_checkpoint_bytes'] for r in summaries),
    }
    bytes_each = [r['packed_checkpoint_bytes'] for r in summaries]
    d_checks = []
    for run in runs:
        result = run['result']
        pt_path = ART / f'seed{run["seed"]}' / 'result.pt'
        validation = validate_result_payload(result, run['seed'], pt_path)
        d_checks.append(bool(validation['all_passed'] and pt_path.exists() and pt_path.stat().st_size > 0))
    conditions = {
        'a': {'rule': 'mean packed accuracy >= 0.920792', 'threshold': THRESHOLDS['mean_packed_accuracy_min'], 'observed': mean['packed_accuracy'], 'pass': bool(mean['packed_accuracy'] >= THRESHOLDS['mean_packed_accuracy_min']) },
        'b': {'rule': 'mean packed macro-F1 >= 0.915226', 'threshold': THRESHOLDS['mean_packed_macro_f1_min'], 'observed': mean['packed_macro_f1'], 'pass': bool(mean['packed_macro_f1'] >= THRESHOLDS['mean_packed_macro_f1_min']) },
        'c': {'rule': 'each packed checkpoint bytes < 236164', 'threshold_strict_less_than': THRESHOLDS['packed_checkpoint_bytes_strictly_less_than'], 'observed_bytes': bytes_each, 'pass': bool(all(b > 0 and b < THRESHOLDS['packed_checkpoint_bytes_strictly_less_than'] for b in bytes_each)) },
        'd': {'rule': 'both packed checkpoints pass strict load/dequant/eval validation and are non-empty', 'observed': d_checks, 'pass': bool(all(d_checks)) },
    }
    all_pass = all(conditions[k]['pass'] for k in ('a', 'b', 'c', 'd'))
    status = 'int8_footprint_advisory_candidate' if all_pass else 'int8_footprint_diagnostic'
    suggested = 'advisory-candidate' if all_pass else 'diagnostic'
    row_this = {'variant': 'this wave: hidden-96 weight-only int8 (seeds 803/804)', 'checkpoint_bytes': int(round(mean['packed_checkpoint_bytes'])), 'mean_accuracy': mean['packed_accuracy'], 'mean_macro_f1': mean['packed_macro_f1'], 'status': status + ' (suggested checkpoint status: ' + suggested + ')'} 
    frontier_rows = [
        {'variant': 'hidden-96 float (seeds 401/402, diagnostic baseline)', 'checkpoint_bytes': 610761, 'mean_accuracy': 0.9207920792079208, 'mean_macro_f1': 0.9152263579950444, 'status': 'diagnostic; thresholds a/b source'},
        {'variant': 'rank-64 weight-only int8 (seeds 701/702)', 'checkpoint_bytes': 124917, 'mean_accuracy': 0.900990099009901, 'mean_macro_f1': 0.8992690092151181, 'status': 'advisory-candidate with diagnostic caveat'},
        {'variant': 'rank-32 float negative control (seeds 601/602)', 'checkpoint_bytes': 236164, 'mean_accuracy': 0.905940594059406, 'mean_macro_f1': 0.8730594838843401, 'status': 'negative-control; strict byte bound for c'},
        {'variant': 'rank-64 float (seeds 401/402)', 'checkpoint_bytes': 449156, 'mean_accuracy': 0.9257425742574258, 'mean_macro_f1': 0.9247420755572929, 'status': 'advisory-candidate'},
        {'variant': 'hidden-128 retry (seeds 301/302)', 'checkpoint_bytes': 809289, 'mean_accuracy': 0.9257425742574257, 'mean_macro_f1': 0.923183453642081, 'status': 'advisory-candidate'},
        {'variant': 'Whisper-tiny fusion (seeds 91/92)', 'checkpoint_bytes': 1207113, 'mean_accuracy': 0.905940594059406, 'mean_macro_f1': 0.8997037805270022, 'status': 'advisory-candidate reference'},
        {'variant': 'Whisper-small 256-unit fusion (seeds 91/92)', 'checkpoint_bytes': 1603401, 'mean_accuracy': 0.915842, 'mean_macro_f1': 0.916665, 'status': 'advisory-candidate reference'},
        row_this,
    ]
    frontier = {
        'rows': frontier_rows,
        'deltas_vs_hidden96_float': {
            'mean_accuracy_delta': mean['packed_accuracy'] - 0.9207920792079208,
            'mean_macro_f1_delta': mean['packed_macro_f1'] - 0.9152263579950444,
            'packed_bytes_reduction_percent_vs_hidden96': 100.0 * (1.0 - mean['packed_checkpoint_bytes'] / 610761.0),
            'packed_p95_delta_ms_via_seed_means': mean['packed_p95_ms'] - 0.178856,
        },
        'deltas_vs_rank32_negative_control': {
            'packed_bytes_reduction_percent_vs_rank32': 100.0 * (1.0 - mean['packed_checkpoint_bytes'] / 236164.0),
        },
        'deltas_vs_r64_int8': {
            'mean_accuracy_delta': mean['packed_accuracy'] - 0.900990099009901,
            'mean_macro_f1_delta': mean['packed_macro_f1'] - 0.8992690092151181,
            'packed_bytes_ratio_vs_r64_int8': mean['packed_checkpoint_bytes'] / 124917.0,
        },
    }
    replay = pf['replay']
    hardware_runs = {}
    for run in runs:
        hardware = run['result'].get('hardware', {})
        hardware_runs['seed' + str(run['seed'])] = {'resource': run['resource'], 'device': hardware.get('device'),
            'gpu_name': hardware.get('gpu_name'), 'gpu_total_memory_bytes': hardware.get('gpu_total_memory_bytes'),
            'cuda_available': hardware.get('cuda_available'), 'cuda_device_count_visible': hardware.get('cuda_device_count_visible'),
            'torch_version': hardware.get('torch_version'), 'torch_cuda_version': hardware.get('torch_cuda_version'),
            'transformers_version': hardware.get('transformers_version'), 'python_version': hardware.get('python_version'),
            'platform_system': hardware.get('platform_system'), 'platform_machine': hardware.get('platform_machine')}
    hardware = {
        'runs': hardware_runs,
        'probe': {'note': 'pre-run probe recorded GPUs, torch, transformers, disk and scratch absence; curated environment info only'
                  , 'file': 'probe_gpuhub.json'},
    }
    limitations = [
        'Generic 14-class banking labels remain unchanged and are not HyperReactor stop/redirect/query/none policy labels; source labels and HyperReactor policy stay separate.',
        'Only two seeds and a 101-row dev split on a tiny fusion head: results have material seed/server variance and no statistical-significance claim.',
        'Packed dequantized quality is primary and float-trained quality is a reference; observed packed-vs-float differences on this small split must not be presented as a general quantization improvement.',
        'Latency is a single-round head-only p95 after frozen encoders using the existing warmup=20/timed=200 protocol, default train-mode head with Dropout active and CUDA sync; it is noisy and not a gate. It excludes audio capture, feature extraction, encoder inference, streaming and device I/O.',
        'Raw audio/transcription parquet and frozen encoder weights are not published; packed checkpoints contain only head weights/scales and generic metadata (no local path, raw audio, transcript or token).',
        'Trigger replay is an effect-free deterministic contract replay (execution_authorized=false, effect_invoked=false, no real actions); it does not claim live microphone, streaming ASR, AEC, overlap separation or Host latency.',
        'Only the two new checkpoints of this wave are suggested; existing checkpoints and statuses are untouched. Publication and manifest updates are left to lead review.',
    ]
    runner_path = pathlib.Path(__file__).resolve()
    runtime_provenance = {
        'generated_utc': now_utc(), 'artifact_id': 'model-training-20270101', 'owner': OWNER, 'group': GROUP,
        'attempt': ATTEMPT_NUMBER, 'attempt_history': ATTEMPT_HISTORY,
        'declared_timeline': {'tree': 'tree-0b3d3a3313d072f5', 'task': 'wave-minds14-hidden96-int8'},
        'requested_seeds': REQUESTED_SEEDS, 'assigned_seeds': ASSIGNED_SEEDS, 'seed_substitution_reason': SEED_SUBSTITUTION_REASON,
        'model_variant': 'openai/whisper-small plus distilbert multilingual frozen encoders with trainable hidden-96 fusion head, weight-only per-tensor symmetric int8 export',
        'architecture': HEAD_ARCHITECTURE, 'quantization': QUANTIZATION,
        'scripts': {
            'head': {'path': proj_rel(SCRIPT), 'sha256': sha256_file(SCRIPT), 'bytes': SCRIPT.stat().st_size},
            'runner': {'path': proj_rel(runner_path), 'sha256': sha256_file(runner_path), 'bytes': runner_path.stat().st_size},
        },
        'predeclaration_written_before_run': True,
        'predeclared_constants_locations': ['predeclared constants in new head script', 'predeclared constants and aggregate metadata in new runner script'],
        'hidden96_baseline_evidence_sha256': '39c473383173b7fc5a27bcc029841f775e502d135ac2bba36d46630a21f910c0',
        'baseline_verification': {'all_passed': pf['baselines']['all_passed'],
                                  'evidence_files_checked': len(pf['baselines']['files']),
                                  'checkpoint_files_checked': len(pf['baselines']['checkpoints'])},
        'source_sensitivity_scan': pf['source_sensitivity_scan'],
        'float_checkpoint_reference_removed': True,
    }
    raw_files_exclude = {'aggregate.json', 'SHA256SUMS', 'artifact_manifest.json', 'wave_20270103.log', 'wave_20270103.stderr.log'}
    aggregate = {
        'schema': 'hyperreactor.minds14.whisper-small-fusion-hidden96-int8-wave.aggregate/1',
        'generated_utc': now_utc(),
        'dataset': {'name': DATASET, 'rows': EXPECTED_ROWS, 'train_rows': EXPECTED_TRAIN_ROWS, 'dev_rows': EXPECTED_DEV_ROWS,
                    'classes': EXPECTED_CLASSES, 'source_data_sha256': EXPECTED_DATA_SHA256,
                    'labels_unchanged': True, 'mapping_to_hyperreactor_policy': None,
                    'raw_audio_or_transcripts_published': False,
                    'split_method': 'Deterministic per-seed random.Random(seed) shuffle, transcription filtering, sorted classes and cut=int(len(rows)*0.8), identical to hidden96 baseline.',
                    'split_digests': {str(run['seed']): run['result'].get('split_digest') for run in runs}},
        'seeds': {'requested': REQUESTED_SEEDS, 'assigned': ASSIGNED_SEEDS, 'substitution_reason': SEED_SUBSTITUTION_REASON},
        'seed_substitution_reason': SEED_SUBSTITUTION_REASON,
        'seed_usage_audit': dict(pf['seed_usage_audit'], requested_seed_conflicts=[
            {'seed': 801, 'resource': 'gpuhub-a', 'script': 'TransferKit-local/model-training-20270101/run_minds14_lowrank_int8_compare_wave.py'},
            {'seed': 801, 'resource': 'gpuhub-a', 'script': 'TransferKit-local/model-training-20270101/run_minds14_lowrank_int8_perchannel_wave.py'},
            {'seed': 802, 'resource': 'gpuhub-b', 'script': 'TransferKit-local/model-training-20270101/run_minds14_lowrank_int8_compare_wave.py'},
            {'seed': 802, 'resource': 'gpuhub-b', 'script': 'TransferKit-local/model-training-20270101/run_minds14_lowrank_int8_perchannel_wave.py'},
        ], adjacent_unused_seeds=[803, 804], assigned_seeds=ASSIGNED_SEEDS),
        'predeclared_decision_rule': PRE_DECLARED_DECISION_RULE,
        'thresholds': THRESHOLDS,
        'baseline_references': BASELINE_REFERENCES,
        'variants': [{'variant': 'hidden96_weight_only_int8', 'seeds': [803, 804], 'hidden_dim': 96,
                       'float_baseline_hidden_dim': 96, 'quantization': QUANTIZATION,
                       'suggested_checkpoint_status': suggested}],
        'runs': runs,
        'results': summaries,
        'mean': mean,
        'decision': {'variant': 'hidden96_weight_only_int8', 'conditions': conditions, 'all_pass': all_pass,
                     'status': status, 'suggested_checkpoint_status': suggested,
                     'existing_checkpoints_modified': False, 'latency_is_gate': False,
                     'suggested_checkpoints': [
                         {'seed': run['seed'], 'resource': run['resource'], 'source_artifact': proj_rel(ART / f'seed{run["seed"]}' / 'result.pt'),
                          'bytes': run['result']['checkpoint_bytes'], 'sha256': run['result']['checkpoint_sha256'], 'status': suggested} for run in runs] },
        'frontier_comparison': frontier,
        'replay': replay,
        'trigger_replay': {'statuses': replay['statuses'], 'receipt_order_strict': replay['receipt_order_strict'],
                           'execution_authorized': replay['execution_authorized'], 'effect_invoked': replay['effect_invoked'],
                           'cases': [{'case': c['case'], 'receipt_index': c['receipt_index'], 'status': c['advice']['status'],
                                      'reason': c['advice']['reason'], 'execution_authorized': c['execution_authorized'],
                                      'effect_invoked': c['effect_invoked']} for c in replay['cases']]},
        'queue_before': queue_before,
        'queue_claimed': queue_claimed,
        'queue_after': queue_after,
        'remote_temp_cleanup': cleanup,
        'stderr_records': {str(run['seed']): {'resource': run['resource'],
                                              'path': 'seed' + str(run['seed']) + '/seed' + str(run['seed']) + '.stderr.log',
                                              'bytes': run['runner_result'].get('stderr_bytes'),
                                              'sha256': run['runner_result'].get('stderr_sha256'),
                                              'tail_preview': (run['runner_result'].get('stderr_tail') or '')[-500:]} for run in runs},
        'hardware': hardware,
        'runtime_provenance': runtime_provenance,
        'limitations': limitations,
        'predeclared_declaration': {'rule': PRE_DECLARED_DECISION_RULE, 'thresholds': THRESHOLDS, 'latency_is_gate': False},
        'retry_provenance': {'attempt': ATTEMPT_NUMBER, 'attempt_history': ATTEMPT_HISTORY},
    }
    # First derive self_check (without sensitivity final yet) using data-only recomputation.
    placeholder_sensitivity = {'patterns_checked': [label for label, _ in SENSITIVE_TEXT_PATTERNS], 'matches': {}, 'passed': True, 'note': 'final scan performed after serialization'}
    aggregate['self_check'] = build_self_check(runs, summaries, aggregate['decision'], replay, queue_after, cleanup, placeholder_sensitivity)
    prefixed = dict(aggregate, self_check=aggregate['self_check'])
    md_text = build_markdown(aggregate)
    (ART / 'aggregate.md').write_text(md_text, encoding='utf-8', newline='\n')
    raw_map = {'artifact_dir': proj_rel(ART), 'files': build_raw_file_map(raw_files_exclude),
               'excluded_active_or_self_files': sorted(raw_files_exclude)}
    aggregate['raw_file_sha256'] = raw_map
    # Final sensitivity scan on aggregate/markdown and closed text raw files, then finalize self_check.
    matches = {}
    for path in sorted(ART.rglob('*')):
        if path.is_file() and path.relative_to(ART).as_posix() not in {'aggregate.json', 'SHA256SUMS', 'artifact_manifest.json', 'wave_20270103.log', 'wave_20270103.stderr.log'}:
            if path.suffix.lower() in {'.json', '.md', '.log', '.txt', '.py'}:
                hits = scan_text_sensitive(path.read_text(encoding='utf-8', errors='replace'))
                if hits:
                    matches[path.relative_to(ART).as_posix()] = hits
    temp_aggregate_text = json.dumps(aggregate, ensure_ascii=False, indent=2) + '\n'
    final_text_hits = scan_text_sensitive(temp_aggregate_text + '\n' + md_text)
    if final_text_hits:
        matches['aggregate.json_or_md'] = final_text_hits
    sensitivity = {'patterns_checked': [label for label, _ in SENSITIVE_TEXT_PATTERNS], 'matches': matches, 'passed': len(matches) == 0}
    aggregate['self_check'] = build_self_check(runs, summaries, aggregate['decision'], replay, queue_after, cleanup, sensitivity)
    aggregate['raw_file_sha256'] = {'artifact_dir': proj_rel(ART), 'files': build_raw_file_map(raw_files_exclude),
                                     'excluded_active_or_self_files': sorted(raw_files_exclude)}
    final_text = json.dumps(aggregate, ensure_ascii=False, indent=2) + '\n'
    final_hits = scan_text_sensitive(final_text)
    if final_hits:
        print('final aggregate sensitivity scan failed: ' + json.dumps(final_hits), flush=True)
        raise SystemExit('final aggregate sensitivity scan failed')
    (ART / 'aggregate.json').write_text(final_text, encoding='utf-8', newline='\n')
    # Write a simple SHA-256 sums file for every artifact file including aggregate.json.
    sum_lines = []
    for path in sorted(ART.rglob('*')):
        if path.is_file() and path.name != 'SHA256SUMS':
            sum_lines.append(sha256_file(path) + '  ' + path.relative_to(ART).as_posix())
    (ART / 'SHA256SUMS').write_text('\n'.join(sum_lines) + '\n', encoding='utf-8', newline='\n')
    summary = {
        'aggregate_path': proj_rel(ART / 'aggregate.json'),
        'aggregate_sha256': sha256_file(ART / 'aggregate.json'), 'aggregate_bytes': (ART / 'aggregate.json').stat().st_size,
        'aggregate_md_path': proj_rel(ART / 'aggregate.md'), 'aggregate_md_sha256': sha256_file(ART / 'aggregate.md'),
        'decision': status, 'suggested_checkpoint_status': suggested,
        'mean': mean, 'packed_checkpoint_sha256': {str(r['seed']): r['packed_checkpoint_sha256'] for r in summaries},
        'packed_checkpoint_bytes': {str(r['seed']): r['packed_checkpoint_bytes'] for r in summaries},
        'queue_before_revision': queue_before['revision'], 'queue_after_revision': queue_after['revision'],
        'queue_after_digest': queue_after['digest'], 'queue_after_leases': len(queue_after['leases']),
        'queue_after_slots': {s['task_id']: s['state'] for s in queue_after['slots']},
        'cleanup': {k: {'base_absent': v.get('base_absent'), 'residual_training_processes': v.get('residual_training_processes')} for k, v in cleanup.items()},
        'self_check_passed': aggregate['self_check']['passed'],
        'errors': errors,
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)


def validation_ok(result):
    verification = result.get('verification', {})
    return bool(verification.get('strict_load_ok') and verification.get('reloaded_strict_load_ok') and
                verification.get('strict_reload_all_ok') and verification.get('nonempty_checkpoint_ok') and
                verification.get('dequantized_eval_matches_reloaded'))


if __name__ == '__main__': main()
