"""Train frozen Whisper-small + multilingual DistilBERT fusion head on MINDs14 zh-CN.

Predeclared wave: rank-48 hidden-128 weight-only per-tensor symmetric int8 footprint test.
The low-rank head architecture, optimizer, epochs, split, evaluation and head-only p95
protocol match minds14_fusion_head_lowrank_int8.py (rank=48 instead of 64), while the
quantization format and strict packed reload checks match the existing int8 export waves.
"""
from __future__ import annotations
import argparse, hashlib, json, random, struct, time
from pathlib import Path

try:
    import torch
    from torch import nn
    from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperModel
    _ML_IMPORT_ERROR = None
except Exception as exc:  # local syntax/dry-run only; training path requires the ML stack
    torch = None
    nn = None
    AutoTokenizer = DistilBertModel = WhisperFeatureExtractor = WhisperModel = None
    _ML_IMPORT_ERROR = repr(exc)

SCHEMA = 'hyperreactor.minds14-crossmodal-intent.frozen-fusion-head-lowrank48-int8/1'
FLOAT_SCHEMA = 'hyperreactor.minds14-crossmodal-intent.frozen-fusion-head-lowrank/1'
DATASET = 'PolyAI/minds14 zh-CN paired audio and transcription local parquet'
QUANTIZATION = ('weight-only per-tensor symmetric int8 for ndim>=2 tensors, explicit float32 scales; '
                '1-D parameters (LayerNorm weight/bias and Linear bias) kept float32')
HEAD_ARCHITECTURE = 'LayerNorm(1536)->Linear(1536,48,bias=False)->GELU->Linear(48,128)->GELU->Dropout(0.10)->Linear(128,14)'
EXPECTED_DATA_SHA256 = 'cea0246e1a54afe5a3ab9d9542baa53c7cb45fc8f4e28e7872ebafefb25ba99d'
EXPECTED_ROWS = 502
EXPECTED_TRAIN_ROWS = 401
EXPECTED_DEV_ROWS = 101
EXPECTED_CLASSES = list(range(14))
EXPECTED_INPUT_DIM = 1536
EXPECTED_HIDDEN_DIM = 128
EXPECTED_RANK_DIM = 48
EXPECTED_EPOCHS = 100
EXPECTED_EMBED_BATCH = 8
EXPECTED_TRAIN_BATCH = 64
EXPECTED_LR = 0.002
EXPECTED_WD = 0.02
EXPECTED_DROPOUT = 0.10
EXPECTED_LABEL_SMOOTHING = 0.01
EXPECTED_HEAD_PARAMETERS = 84878
EXPECTED_INT8_WEIGHT_ELEMENTS = 81664
EXPECTED_FLOAT32_PARAM_ELEMENTS = 3214
EXPECTED_SCALE_COUNT = 3
EXPECTED_INT8_WEIGHT_KEYS = ["1.weight", "3.weight", "6.weight"]
EXPECTED_SCALE_KEYS = ["1.weight.scale", "3.weight.scale", "6.weight.scale"]
EXPECTED_FLOAT32_KEYS = ["0.bias", "0.weight", "3.bias", "6.bias"]
EXPECTED_RAW_PACKED_TENSOR_BYTES = 94532
R64_INT8_BASELINE_EVIDENCE_SHA256 = "388a1efc8152594953f33b947cfe0bd78b7826777edda8ed3ab2c752e5b0be39"
R64_INT8_BASELINE_MD_SHA256 = "22bfa52868486e0247460b1c3e97e5d7099b246c8e6cbdf4b0a9f1fa088b7933"
R64_INT8_BASELINE_MEAN_ACCURACY = 0.900990099009901
R64_INT8_BASELINE_MEAN_MACRO_F1 = 0.8992690092151181
R64_INT8_BASELINE_CHECKPOINT_BYTES = 124917
HIDDEN96_INT8_MEAN_ACCURACY = 0.9257425742574258
HIDDEN96_INT8_MEAN_MACRO_F1 = 0.9202778389808466
HIDDEN96_INT8_CHECKPOINT_BYTES = 164991
PREDECLARED_THRESHOLDS = {
    'mean_packed_accuracy_min': R64_INT8_BASELINE_MEAN_ACCURACY,
    'mean_packed_macro_f1_min': R64_INT8_BASELINE_MEAN_MACRO_F1,
    'packed_checkpoint_bytes_strictly_less_than': R64_INT8_BASELINE_CHECKPOINT_BYTES,
    'r64_int8_baseline_mean_accuracy_exact': R64_INT8_BASELINE_MEAN_ACCURACY,
    'r64_int8_baseline_mean_macro_f1_exact': R64_INT8_BASELINE_MEAN_MACRO_F1,
    'r64_int8_baseline_checkpoint_bytes': R64_INT8_BASELINE_CHECKPOINT_BYTES,
    'hidden96_int8_mean_accuracy': HIDDEN96_INT8_MEAN_ACCURACY,
    'hidden96_int8_mean_macro_f1': HIDDEN96_INT8_MEAN_MACRO_F1,
    'hidden96_int8_checkpoint_bytes': HIDDEN96_INT8_CHECKPOINT_BYTES,
    'if_all_pass': 'rank48_int8_footprint_advisory_candidate',
    'if_any_fail': 'rank48_int8_footprint_diagnostic',
    'suggested_checkpoint_status_if_all_pass': 'advisory-candidate',
    'suggested_checkpoint_status_if_any_fail': 'diagnostic',
    'latency_is_gate': False,
}
TRAINING_RECIPE = {
    'baseline_script_sha256': '07b7dc3bacbf2f4c9bfca963788bdd83eb071b0919bafa3a63faa266e98b85b4',
    'baseline_runner_sha256': 'eafa6d95457941487fd63e12fed1ed77699d5d3a64bae04cc42d462a3b79f014',
    'baseline_evidence_sha256': R64_INT8_BASELINE_EVIDENCE_SHA256,
    'head_architecture': HEAD_ARCHITECTURE,
    'optimizer': 'AdamW',
    'learning_rate': EXPECTED_LR,
    'weight_decay': EXPECTED_WD,
    'epochs': EXPECTED_EPOCHS,
    'embedding_batch_size': EXPECTED_EMBED_BATCH,
    'train_batch_size': EXPECTED_TRAIN_BATCH,
    'dropout': EXPECTED_DROPOUT,
    'label_smoothing': EXPECTED_LABEL_SMOOTHING,
    'data_split': 'deterministic random.Random(seed) shuffle, cut=int(len(rows)*0.8), transcription filtering and sorted classes identical to lowrank rank64 int8',
    'encoders': 'frozen Whisper-small encoder + frozen multilingual DistilBERT; trainable head only',
    'eval_mode': 'default train mode (head.training=True; Dropout active), identical to lowrank rank64 int8 script (no head.eval call)',
}
LATENCY_PROTOCOL = {
    'scope': 'fusion head only, after frozen audio and text encoders',
    'warmup_calls': 20,
    'timed_calls': 200,
    'percentile': 95,
    'selected_index_zero_based': int(.95 * 200) - 1,
    'cuda_synchronize': True,
    'sync_points': ['after warmup', 'after every timed call before stopping clock'],
    'probe': 'first dev feature row, batch=1',
    'mode': 'head default train mode (head.training=True; Dropout(0.10) active), matching lowrank rank64 int8 baseline',
    'excludes': ['audio capture', 'feature extraction', 'encoder inference', 'streaming', 'device I/O'],
}


def mulaw_decode(data: bytes) -> torch.Tensor:
    values = []
    for byte in data:
        value = (~byte) & 0xff
        sign, exponent, mantissa = value & 0x80, (value >> 4) & 7, value & 15
        sample = ((mantissa << 3) + 0x84) << exponent
        values.append(-(sample - 0x84) if sign else sample - 0x84)
    return torch.tensor(values, dtype=torch.float32).clamp(-32768, 32767) / 32768.0


def decode_wave(raw: bytes) -> torch.Tensor:
    if raw[:4] != b"RIFF" or raw[8:12] != b"WAVE":
        raise ValueError('unsupported wave header')
    offset, fmt, payload = 12, None, None
    while offset + 8 <= len(raw):
        ident = raw[offset:offset + 4]
        size = struct.unpack_from('<I', raw, offset + 4)[0]
        body = raw[offset + 8:offset + 8 + size]
        offset += 8 + size + (size & 1)
        if ident == b'fmt ': fmt = body
        elif ident == b'data': payload = body
    if fmt is None or payload is None:
        raise ValueError('missing wave chunks')
    audio_format, channels, rate = struct.unpack_from('<HHI', fmt, 0)
    if audio_format != 7 or channels != 1 or rate != 8000:
        raise ValueError(f'expected mono 8k mu-law, got {audio_format}/{channels}/{rate}')
    wave = mulaw_decode(payload)
    idx = torch.arange(wave.numel() * 2, dtype=torch.float32) / 2
    left = idx.floor().long().clamp_max(wave.numel() - 1)
    right = (left + 1).clamp_max(wave.numel() - 1)
    frac = idx - left.float()
    return wave[left] * (1 - frac) + wave[right] * frac


def macro_f1(y_true, y_pred, classes):
    scores = []
    for k in classes:
        tp = sum(a == k and b == k for a, b in zip(y_true, y_pred))
        fp = sum(a != k and b == k for a, b in zip(y_true, y_pred))
        fn = sum(a == k and b != k for a, b in zip(y_true, y_pred))
        precision = tp / max(1, tp + fp)
        recall = tp / max(1, tp + fn)
        scores.append(2 * precision * recall / max(1e-12, precision + recall))
    return sum(scores) / len(scores)


def quantize_state(state):
    # Weight-only per-tensor symmetric int8 for ndim>=2 weights, explicit float32 scales.
    packed = {}
    for key, value in state.items():
        value = value.detach().cpu()
        if value.is_floating_point() and value.ndim >= 2:
            scale = value.abs().max().clamp_min(1e-8) / 127.0
            packed[key] = torch.round(value / scale).clamp(-127, 127).to(torch.int8)
            packed[key + '.scale'] = scale.float()
        else:
            packed[key] = value
    return packed


def dequantize_state(packed):
    state = {}
    for key, value in packed.items():
        if key.endswith('.scale'):
            continue
        scale = packed.get(key + '.scale')
        state[key] = value.float() * scale if scale is not None and value.dtype == torch.int8 else value
    return state


def state_digest(state):
    h = hashlib.sha256()
    for key in sorted(state):
        tensor = state[key].detach().cpu().contiguous()
        h.update(key.encode('utf-8'))
        h.update(str(tensor.dtype).encode('ascii'))
        h.update(str(tuple(tensor.shape)).encode('ascii'))
        h.update(tensor.numpy().tobytes())
    return h.hexdigest()


def predictions_digest(pred_labels, true_labels):
    payload = {'pred': [int(x) for x in pred_labels], 'true': [int(x) for x in true_labels]}
    return hashlib.sha256(json.dumps(payload, sort_keys=True, separators=(',', ':')).encode('utf-8')).hexdigest()


def inspect_packed_state(packed, state_shapes):
    int8_keys, scale_keys, kept_float_keys, issues = [], [], [], []
    for key, value in packed.items():
        if key.endswith('.scale'):
            scale_keys.append(key)
            parent = key[:-6]
            if parent not in packed:
                issues.append(f'orphan scale {key}')
            elif value.dtype != torch.float32 or value.ndim != 0:
                issues.append(f'scale dtype/shape invalid {key}: {value.dtype}/{tuple(value.shape)}')
            elif not bool(torch.isfinite(value).all()) or float(value.detach().cpu()) <= 0.0:
                issues.append(f'scale non-finite or non-positive {key}')
        elif value.dtype == torch.int8:
            int8_keys.append(key)
            if value.ndim < 2:
                issues.append(f'int8 key is not ndim>=2: {key}')
            if key + '.scale' not in packed:
                issues.append(f'missing scale for {key}')
            if int(value.min()) < -127 or int(value.max()) > 127:
                issues.append(f'int8 range invalid {key}')
        else:
            kept_float_keys.append(key)
            if value.dtype != torch.float32 or value.ndim >= 2:
                issues.append(f'kept parameter not float32 1-D: {key} {value.dtype}/{tuple(value.shape)}')
        if key in state_shapes and list(value.shape) != state_shapes[key]:
            issues.append(f'shape mismatch for {key}: {list(value.shape)} != {state_shapes[key]}')
    for key, shape in state_shapes.items():
        if len(shape) >= 2 and key not in int8_keys:
            issues.append(f'2-D+ weight not quantized: {key}')
        if len(shape) < 2 and key not in kept_float_keys:
            issues.append(f'1-D parameter not kept float32: {key}')
    counts = {
        'state_dict_key_count': len(packed),
        'int8_weight_keys': sorted(int8_keys),
        'int8_tensor_count': len(int8_keys),
        'int8_tensor_elements': int(sum(packed[k].numel() for k in int8_keys)),
        'scale_keys': sorted(scale_keys),
        'scale_count': len(scale_keys),
        'scale_dtype': 'torch.float32' if all(packed[k].dtype == torch.float32 for k in scale_keys) else 'mixed',
        'one_dimensional_float32_keys': sorted(kept_float_keys),
        'one_dimensional_float32_elements': int(sum(packed[k].numel() for k in kept_float_keys)),
        'logical_parameter_count': int(sum(packed[k].numel() for k in packed if not k.endswith('.scale'))),
        'raw_packed_tensor_bytes': int(sum(packed[k].numel() * packed[k].element_size() for k in packed)),
        'issues': issues,
        'passed': len(issues) == 0,
    }
    return counts


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--audio-model', required=True)
    p.add_argument('--text-model', required=True)
    p.add_argument('--parquet', required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--device', default='cuda:0')
    p.add_argument('--seed', type=int, default=805)
    p.add_argument('--epochs', type=int, default=100)
    p.add_argument('--batch', type=int, default=8)
    p.add_argument('--hidden', type=int, default=128)
    p.add_argument('--rank', type=int, default=48)
    p.add_argument('--dry-run', action='store_true')
    args = p.parse_args()
    if args.dry_run:
        print(json.dumps({
            'dry_run': True, 'schema': SCHEMA, 'seed': args.seed,
            'args': {'epochs': args.epochs, 'batch': args.batch, 'hidden': args.hidden, 'rank': args.rank, 'device': args.device},
            'recipe': TRAINING_RECIPE, 'latency_protocol': LATENCY_PROTOCOL,
            'quantization': QUANTIZATION, 'predeclared_thresholds': PREDECLARED_THRESHOLDS,
            'expected_data_sha256': EXPECTED_DATA_SHA256,
            'expected_rows': EXPECTED_ROWS, 'expected_train_rows': EXPECTED_TRAIN_ROWS,
            'expected_dev_rows': EXPECTED_DEV_ROWS, 'expected_classes': EXPECTED_CLASSES,
            'expected_input_dim': EXPECTED_INPUT_DIM, 'expected_hidden_dim': EXPECTED_HIDDEN_DIM,
            'expected_rank_dim': EXPECTED_RANK_DIM, 'expected_head_parameters': EXPECTED_HEAD_PARAMETERS,
            'expected_int8_weight_elements': EXPECTED_INT8_WEIGHT_ELEMENTS,
            'expected_float32_parameter_elements': EXPECTED_FLOAT32_PARAM_ELEMENTS,
            'expected_raw_packed_tensor_bytes': EXPECTED_RAW_PACKED_TENSOR_BYTES,
            'r64_int8_baseline_evidence_sha256': R64_INT8_BASELINE_EVIDENCE_SHA256,
            'torch_available': torch is not None, 'ml_import_error': _ML_IMPORT_ERROR,
        }, ensure_ascii=False, sort_keys=True))
        return
    if torch is None:
        raise SystemExit(f'torch/transformers unavailable: {_ML_IMPORT_ERROR}')
    if (args.epochs != EXPECTED_EPOCHS or args.batch != EXPECTED_EMBED_BATCH or
            args.hidden != EXPECTED_HIDDEN_DIM or args.rank != EXPECTED_RANK_DIM):
        raise SystemExit('predeclared lowrank48 int8 recipe requires --epochs 100 --batch 8 --hidden 128 --rank 48')
    if args.out.exists() or args.out.with_suffix('.pt').exists():
        raise SystemExit('output exists')
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    device = torch.device(args.device)
    started = time.perf_counter()
    import pyarrow.parquet as pq

    data_sha256 = hashlib.sha256(Path(args.parquet).read_bytes()).hexdigest()
    if data_sha256 != EXPECTED_DATA_SHA256:
        raise ValueError(f"data_sha256 mismatch: {data_sha256} != {EXPECTED_DATA_SHA256}")
    rows = pq.read_table(args.parquet, columns=['audio', 'transcription', 'intent_class', 'path']).to_pylist()
    rows = [r for r in rows if r.get('transcription')]
    classes = sorted({int(r['intent_class']) for r in rows})
    if len(rows) != EXPECTED_ROWS:
        raise ValueError(f"rows mismatch: {len(rows)} != {EXPECTED_ROWS}")
    if classes != EXPECTED_CLASSES:
        raise ValueError(f'classes unchanged 14 generic banking intents expected: {classes}')
    rng = random.Random(args.seed)
    rng.shuffle(rows)
    cut = int(len(rows) * .8)
    train_rows, dev_rows = rows[:cut], rows[cut:]
    if len(train_rows) != EXPECTED_TRAIN_ROWS or len(dev_rows) != EXPECTED_DEV_ROWS:
        raise ValueError(f'split row mismatch: {len(train_rows)}/{len(dev_rows)}')
    split_digest = hashlib.sha256('\n'.join(str(r['path']) for r in dev_rows).encode()).hexdigest()
    audio_extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True)
    audio_encoder = WhisperModel.from_pretrained(args.audio_model, local_files_only=True).to(device).eval()
    tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True)
    text_encoder = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for encoder in (audio_encoder, text_encoder):
        for q in encoder.parameters(): q.requires_grad_(False)
    frozen_encoders_verified = all(not q.requires_grad for encoder in (audio_encoder, text_encoder)
                                   for q in encoder.parameters())

    def embed(items):
        values = []
        with torch.inference_mode():
            for i in range(0, len(items), args.batch):
                group = items[i:i + args.batch]
                waves = [decode_wave(item['audio']['bytes']).numpy() for item in group]
                audio_input = audio_extractor(waves, sampling_rate=16000, return_tensors='pt').input_features.to(device)
                audio_hidden = audio_encoder.encoder(audio_input).last_hidden_state.mean(1).float()
                text = [str(item['transcription']) for item in group]
                text_input = tokenizer(text, padding=True, truncation=True, max_length=96, return_tensors='pt')
                text_input = {k: v.to(device) for k, v in text_input.items()}
                hidden = text_encoder(**text_input).last_hidden_state
                mask = text_input['attention_mask'].unsqueeze(-1).float()
                text_hidden = ((hidden * mask).sum(1) / mask.sum(1).clamp_min(1.0)).float()
                values.append(torch.cat([audio_hidden, text_hidden], dim=-1))
        return torch.cat(values)

    tx, dx = embed(train_rows), embed(dev_rows)
    input_dim = int(tx.shape[-1])
    if input_dim != EXPECTED_INPUT_DIM:
        raise ValueError(f"input dimension mismatch: {input_dim} != {EXPECTED_INPUT_DIM}")
    ty = torch.tensor([int(r['intent_class']) for r in train_rows], device=device)
    dy = torch.tensor([int(r['intent_class']) for r in dev_rows], device=device)
    head = nn.Sequential(
        nn.LayerNorm(tx.shape[-1]),
        nn.Linear(tx.shape[-1], args.rank, bias=False),
        nn.GELU(),
        nn.Linear(args.rank, args.hidden),
        nn.GELU(),
        nn.Dropout(.10),
        nn.Linear(args.hidden, len(classes)),
    ).to(device)
    head_parameters = sum(p.numel() for p in head.parameters())
    if head_parameters != EXPECTED_HEAD_PARAMETERS:
        raise ValueError(f"head parameter mismatch: {head_parameters} != {EXPECTED_HEAD_PARAMETERS}")
    dense_reference_parameters = (input_dim * EXPECTED_HIDDEN_DIM + EXPECTED_HIDDEN_DIM) + (EXPECTED_HIDDEN_DIM * len(classes) + len(classes)) + (2 * input_dim)
    opt = torch.optim.AdamW(head.parameters(), lr=.002, weight_decay=.02)
    train_mode_during_training = bool(head.training)
    for _ in range(args.epochs):
        order = torch.randperm(len(ty), device=device)
        for idx in order.split(64):
            opt.zero_grad(set_to_none=True)
            loss = nn.functional.cross_entropy(head(tx[idx]), ty[idx], label_smoothing=.01)
            loss.backward()
            opt.step()
    with torch.inference_mode():
        logits = head(dx)
        pred = logits.argmax(1)
        y_true = [int(x) for x in dy.cpu().tolist()]
        y_pred = [classes[i] for i in pred.cpu().tolist()]
        float_accuracy = sum(a == b for a, b in zip(y_true, y_pred)) / len(y_true)
        float_f1 = macro_f1(y_true, y_pred, classes)
        float_confusion = [[sum(a == r and b == c for a, b in zip(y_true, y_pred)) for c in classes] for r in classes]
        float_prediction_sha256 = predictions_digest(y_pred, y_true)
        float_finite_logits = bool(torch.isfinite(logits).all().item())
        probe = dx[:1]
        for _ in range(20): head(probe)
        if device.type == 'cuda': torch.cuda.synchronize(device)
        values = []
        for _ in range(200):
            t = time.perf_counter_ns(); head(probe)
            if device.type == 'cuda': torch.cuda.synchronize(device)
            values.append(time.perf_counter_ns() - t)
        values.sort(); float_p95_head = values[int(.95 * len(values)) - 1] / 1e6
    eval_mode = 'train_mode_default' if head.training else 'eval_mode'

    args.out.parent.mkdir(parents=True, exist_ok=True)
    float_path = args.out.with_suffix(".float.pt")
    torch.save({"schema": FLOAT_SCHEMA, "classes": classes, "hidden_dim": args.hidden,
                "rank_dim": args.rank, "input_dim": input_dim, "state_dict": head.state_dict()}, float_path)
    float_checkpoint_bytes = float_path.stat().st_size
    float_checkpoint_sha256 = hashlib.sha256(float_path.read_bytes()).hexdigest()

    base_state = {k: v.detach().cpu() for k, v in head.state_dict().items()}
    state_shapes = {k: list(v.shape) for k, v in base_state.items()}
    packed = quantize_state(base_state)
    packed_meta = inspect_packed_state(packed, state_shapes)
    if not packed_meta['passed']:
        raise RuntimeError(f'packed state validation failed: {packed_meta["issues"]}')
    packed_state_sha256 = state_digest(packed)
    dequant = dequantize_state(packed)
    if sorted(dequant) != sorted(base_state):
        raise RuntimeError('dequantized keys do not match float state')
    head.load_state_dict(dequant, strict=True)
    quant_strict_load_ok = True
    rng_cpu_state = torch.get_rng_state()
    rng_cuda_state = torch.cuda.get_rng_state() if device.type == 'cuda' else None
    with torch.inference_mode():
        qlogits = head(dx)
        q_finite_logits = bool(torch.isfinite(qlogits).all().item())
        qpred = qlogits.argmax(1)
        q_pred = [classes[i] for i in qpred.cpu().tolist()]
        quantized_accuracy = sum(a == b for a, b in zip(y_true, q_pred)) / len(y_true)
        quantized_f1 = macro_f1(y_true, q_pred, classes)
        quantized_confusion = [[sum(a == r and b == c for a, b in zip(y_true, q_pred)) for c in classes] for r in classes]
        quantized_prediction_sha256 = predictions_digest(q_pred, y_true)
        for _ in range(20): head(probe)
        if device.type == 'cuda': torch.cuda.synchronize(device)
        q_values = []
        for _ in range(200):
            t = time.perf_counter_ns(); head(probe)
            if device.type == 'cuda': torch.cuda.synchronize(device)
            q_values.append(time.perf_counter_ns() - t)
        q_values.sort(); packed_p95_head = q_values[int(.95 * len(q_values)) - 1] / 1e6

    out_pt = args.out.with_suffix(".pt")
    allowed_metadata = {'schema', 'architecture', 'classes', 'hidden_dim', 'rank_dim', 'input_dim', 'quantization', 'head_parameters'}
    checkpoint = {
        'schema': SCHEMA,
        'architecture': HEAD_ARCHITECTURE,
        'classes': classes,
        'hidden_dim': args.hidden,
        'rank_dim': args.rank,
        'input_dim': input_dim,
        'quantization': QUANTIZATION,
        'head_parameters': head_parameters,
        'state_dict': packed,
    }
    torch.save(checkpoint, out_pt)
    checkpoint_bytes = out_pt.stat().st_size
    checkpoint_sha256 = hashlib.sha256(out_pt.read_bytes()).hexdigest()

    reloaded = torch.load(out_pt, map_location='cpu', weights_only=True)
    if not isinstance(reloaded, dict):
        raise RuntimeError('reloaded checkpoint is not a dict')
    metadata_keys = {k for k in reloaded if k != 'state_dict'}
    metadata_ok = metadata_keys == allowed_metadata and isinstance(reloaded.get('state_dict'), dict) and len(reloaded['state_dict']) > 0
    schema_ok = reloaded.get('schema') == SCHEMA and reloaded.get('architecture') == HEAD_ARCHITECTURE
    classes_ok = [int(x) for x in reloaded.get('classes', [])] == classes
    dims_ok = int(reloaded.get('hidden_dim', -1)) == args.hidden and int(reloaded.get('rank_dim', -1)) == args.rank and int(reloaded.get('input_dim', -1)) == input_dim
    quantization_ok = reloaded.get('quantization') == QUANTIZATION and int(reloaded.get('head_parameters', -1)) == head_parameters
    if not (metadata_ok and schema_ok and classes_ok and dims_ok and quantization_ok):
        raise RuntimeError('reloaded checkpoint metadata validation failed')
    reloaded_packed = reloaded['state_dict']
    reloaded_meta = inspect_packed_state(reloaded_packed, state_shapes)
    reloaded_packed_sha256 = state_digest(reloaded_packed)
    reloaded_dequant = dequantize_state(reloaded_packed)
    head2 = nn.Sequential(
        nn.LayerNorm(input_dim),
        nn.Linear(input_dim, args.rank, bias=False),
        nn.GELU(),
        nn.Linear(args.rank, args.hidden),
        nn.GELU(),
        nn.Dropout(.10),
        nn.Linear(args.hidden, len(classes)),
    ).to(device)
    head2.load_state_dict(reloaded_dequant, strict=True)
    reloaded_strict_load_ok = True
    if device.type == 'cuda' and rng_cuda_state is not None:
        torch.cuda.set_rng_state(rng_cuda_state)
    torch.set_rng_state(rng_cpu_state)
    with torch.inference_mode():
        rlogits = head2(dx)
        reloaded_finite_logits = bool(torch.isfinite(rlogits).all().item())
        rpred = rlogits.argmax(1)
        r_pred = [classes[i] for i in rpred.cpu().tolist()]
        reloaded_accuracy = sum(a == b for a, b in zip(y_true, r_pred)) / len(y_true)
        reloaded_f1 = macro_f1(y_true, r_pred, classes)
        reloaded_confusion = [[sum(a == r and b == c for a, b in zip(y_true, r_pred)) for c in classes] for r in classes]
        reloaded_prediction_sha256 = predictions_digest(r_pred, y_true)
    reloaded_eval_matches = (
        reloaded_accuracy == quantized_accuracy and reloaded_f1 == quantized_f1 and
        reloaded_confusion == quantized_confusion and
        reloaded_prediction_sha256 == quantized_prediction_sha256
    )
    strict_reload_all_ok = bool(
        reloaded_meta['passed'] and reloaded_packed_sha256 == packed_state_sha256 and
        reloaded_eval_matches and reloaded_finite_logits and q_finite_logits
    )
    nonempty_checkpoint_ok = checkpoint_bytes > 0 and len(packed) > 0
    float_path.unlink()
    float_checkpoint_removed = not float_path.exists()

    hardware = {
        'device': str(device),
        'cuda_available': bool(torch.cuda.is_available()),
        'cuda_device_count_visible': int(torch.cuda.device_count()) if torch.cuda.is_available() else 0,
        'gpu_name': torch.cuda.get_device_name(device) if device.type == 'cuda' else None,
        'gpu_total_memory_bytes': int(torch.cuda.get_device_properties(device).total_memory) if device.type == 'cuda' else 0,
        'torch_version': torch.__version__,
        'torch_cuda_version': torch.version.cuda,
        'transformers_version': __import__('transformers').__version__,
        'python_version': __import__('platform').python_version(),
        'platform_system': __import__('platform').system(),
        'platform_machine': __import__('platform').machine(),
    }
    script_bytes = Path(__file__).read_bytes()
    payload = {
        'seed': args.seed,
        'schema': SCHEMA,
        'base_float_schema': FLOAT_SCHEMA,
        'audio_model': args.audio_model, 'text_model': args.text_model,
        'encoder_spec': {'audio': 'openai/whisper-small', 'text': 'distilbert-base-multilingual-cased', 'frozen': True},
        'dataset': DATASET,
        'rows': len(rows), 'train_rows': len(train_rows), 'dev_rows': len(dev_rows),
        'classes': classes, 'hidden_dim': args.hidden, 'rank_dim': args.rank, 'input_dim': input_dim,
        'head_parameters': head_parameters,
        'dense_hidden_reference_parameters': dense_reference_parameters,
        'parameter_reduction_vs_dense': 1.0 - head_parameters / dense_reference_parameters,
        'int8_weight_elements': packed_meta['int8_tensor_elements'],
        'float32_parameter_elements': packed_meta['one_dimensional_float32_elements'],
        'packed_scale_elements': packed_meta['scale_count'],
        'raw_packed_tensor_bytes': packed_meta['raw_packed_tensor_bytes'],
        'accuracy': quantized_accuracy, 'macro_f1': quantized_f1, 'confusion': quantized_confusion,
        'quantized_accuracy': quantized_accuracy, 'quantized_macro_f1': quantized_f1,
        'quantized_confusion': quantized_confusion,
        'float_accuracy': float_accuracy, 'float_macro_f1': float_f1, 'float_confusion': float_confusion,
        'p95_ms_head_only_after_frozen_encoders': packed_p95_head,
        'packed_p95_ms_head_only_after_frozen_encoders': packed_p95_head,
        'float_p95_ms_head_only_after_frozen_encoders': float_p95_head,
        'latency_protocol': dict(LATENCY_PROTOCOL, eval_mode_observed=eval_mode),
        'quantization': QUANTIZATION,
        'checkpoint_bytes': checkpoint_bytes, 'float_checkpoint_bytes': float_checkpoint_bytes,
        'checkpoint_sha256': checkpoint_sha256, 'float_checkpoint_sha256': float_checkpoint_sha256,
        'float_checkpoint_removed_after_reference': float_checkpoint_removed,
        'train_seconds': time.perf_counter() - started, 'device': str(device),
        'data_sha256': data_sha256, 'split_digest': split_digest,
        'training_recipe': dict(TRAINING_RECIPE, training_mode_observed='train' if train_mode_during_training else 'other',
                               eval_mode_observed=eval_mode, frozen_encoders_verified=frozen_encoders_verified),
        'predeclared_thresholds': PREDECLARED_THRESHOLDS,
        'verification': {
            'checkpoint_reloaded_from_disk': True,
            'torch_load_weights_only': True,
            'metadata_keys': sorted(metadata_keys),
            'metadata_checks_ok': True,
            'strict_load_ok': quant_strict_load_ok,
            'reloaded_strict_load_ok': reloaded_strict_load_ok,
            'nonempty_checkpoint_ok': nonempty_checkpoint_ok,
            'dequantized_eval_matches_reloaded': bool(reloaded_eval_matches),
            'reloaded_eval_accuracy': reloaded_accuracy, 'reloaded_eval_macro_f1': reloaded_f1,
            'reloaded_prediction_sha256': reloaded_prediction_sha256,
            'strict_reload_all_ok': strict_reload_all_ok,
            'packed_quantization': {k: v for k, v in packed_meta.items() if k != 'issues'},
            'reloaded_packed_quantization': {k: v for k, v in reloaded_meta.items() if k != 'issues'},
            'packed_state_sha256': packed_state_sha256,
            'reloaded_packed_state_sha256': reloaded_packed_sha256,
            'packed_state_sha256_match': reloaded_packed_sha256 == packed_state_sha256,
            'decoding': {
                'classes': classes,
                'classes_match_checkpoint': classes_ok,
                'labels_unchanged_14_banking_intents': classes == EXPECTED_CLASSES,
                'logits_shape': [int(len(dev_rows)), int(len(classes))],
                'logits_finite': bool(q_finite_logits and float_finite_logits and reloaded_finite_logits),
                'predictions_in_classes': all(p in classes for p in q_pred) and all(p in classes for p in r_pred),
                'dev_rows_101': len(dev_rows) == EXPECTED_DEV_ROWS,
                'confusion_shape': [len(quantized_confusion), len(quantized_confusion[0])],
                'confusion_total': int(sum(sum(row) for row in quantized_confusion)),
                'float_prediction_sha256': float_prediction_sha256,
                'quantized_prediction_sha256': quantized_prediction_sha256,
                'reloaded_prediction_sha256': reloaded_prediction_sha256,
                'quantized_prediction_match': quantized_prediction_sha256 == reloaded_prediction_sha256,
            },
        },
        'hardware': hardware,
        'script_sha256': hashlib.sha256(script_bytes).hexdigest(),
        'script_bytes': len(script_bytes),
        'warning': 'licensed public single-language subset and generic banking intents; source labels unchanged and not mapped to HyperReactor stop/redirect/query/none policy labels',
    }
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))


if __name__ == '__main__': main()
