"""Train a frozen Whisper+DistilBERT fusion head on paired MINDs14 examples."""
from __future__ import annotations
import argparse, hashlib, json, random, struct, time
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperModel


def mulaw_decode(data: bytes) -> torch.Tensor:
    values = []
    for byte in data:
        value = (~byte) & 0xff
        sign, exponent, mantissa = value & 0x80, (value >> 4) & 7, value & 15
        sample = ((mantissa << 3) + 0x84) << exponent
        values.append(-(sample - 0x84) if sign else sample - 0x84)
    return torch.tensor(values, dtype=torch.float32).clamp(-32768, 32767) / 32768.0


def decode_wave(raw: bytes) -> torch.Tensor:
    if raw[:4] != b'RIFF' or raw[8:12] != b'WAVE':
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


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--audio-model', required=True)
    p.add_argument('--text-model', required=True)
    p.add_argument('--parquet', required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--device', default='cuda:0')
    p.add_argument('--seed', type=int, default=43)
    p.add_argument('--epochs', type=int, default=100)
    p.add_argument('--batch', type=int, default=8)
    p.add_argument('--hidden', type=int, default=128)
    p.add_argument('--rank', type=int, default=64)
    args = p.parse_args()
    if args.out.exists():
        raise SystemExit('output exists')
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    device = torch.device(args.device)
    started = time.perf_counter()
    import pyarrow.parquet as pq

    rows = pq.read_table(args.parquet, columns=['audio', 'transcription', 'intent_class', 'path']).to_pylist()
    rows = [r for r in rows if r.get('transcription')]
    classes = sorted({int(r['intent_class']) for r in rows})
    rng = random.Random(args.seed)
    rng.shuffle(rows)
    cut = int(len(rows) * .8)
    train_rows, dev_rows = rows[:cut], rows[cut:]
    audio_extractor = WhisperFeatureExtractor.from_pretrained(args.audio_model, local_files_only=True)
    audio_encoder = WhisperModel.from_pretrained(args.audio_model, local_files_only=True).to(device).eval()
    tokenizer = AutoTokenizer.from_pretrained(args.text_model, local_files_only=True)
    text_encoder = DistilBertModel.from_pretrained(args.text_model, local_files_only=True).to(device).eval()
    for encoder in (audio_encoder, text_encoder):
        for q in encoder.parameters(): q.requires_grad_(False)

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
    ty = torch.tensor([int(r['intent_class']) for r in train_rows], device=device)
    dy = torch.tensor([int(r['intent_class']) for r in dev_rows], device=device)
    if args.hidden < 16:
        raise ValueError('--hidden must be at least 16')
    if args.rank < 8 or args.rank > min(tx.shape[-1], args.hidden):
        raise ValueError('--rank must be between 8 and the smaller feature/hidden dimension')
    # Low-rank first projection. The frozen encoders remain unchanged, while
    # the trainable head stores rank-sized factors instead of a dense input
    # projection. This is a footprint experiment and requires a schema-aware
    # loader for replay.
    head = nn.Sequential(
        nn.LayerNorm(tx.shape[-1]),
        nn.Linear(tx.shape[-1], args.rank, bias=False),
        nn.GELU(),
        nn.Linear(args.rank, args.hidden),
        nn.GELU(),
        nn.Dropout(.10),
        nn.Linear(args.hidden, len(classes)),
    ).to(device)
    opt = torch.optim.AdamW(head.parameters(), lr=.002, weight_decay=.02)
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
        accuracy = sum(a == b for a, b in zip(y_true, y_pred)) / len(y_true)
        f1 = macro_f1(y_true, y_pred, classes)
        confusion = [[sum(a == r and b == c for a, b in zip(y_true, y_pred)) for c in classes] for r in classes]
        probe = dx[:1]
        for _ in range(20): head(probe)
        if device.type == 'cuda': torch.cuda.synchronize(device)
        values = []
        for _ in range(200):
            t = time.perf_counter_ns(); head(probe)
            if device.type == 'cuda': torch.cuda.synchronize(device)
            values.append(time.perf_counter_ns() - t)
        values.sort(); p95_head = values[int(.95 * len(values)) - 1] / 1e6
    head_parameters = sum(p.numel() for p in head.parameters())
    dense_reference_parameters = (tx.shape[-1] * args.hidden + args.hidden) + (args.hidden * len(classes) + len(classes)) + (2 * tx.shape[-1])
    payload = {
        'schema': 'hyperreactor.minds14-crossmodal-intent.frozen-fusion-head-lowrank-int8/1',
        'audio_model': args.audio_model, 'text_model': args.text_model,
        'dataset': 'PolyAI/minds14 zh-CN paired audio and transcription local parquet',
        'rows': len(rows), 'train_rows': len(train_rows), 'dev_rows': len(dev_rows),
        'classes': classes, 'accuracy': accuracy, 'macro_f1': f1, 'confusion': confusion,
        'p95_ms_head_only_after_frozen_encoders': p95_head,
        'hidden_dim': args.hidden,
        'rank_dim': args.rank,
        'head_parameters': head_parameters,
        'dense_hidden_reference_parameters': dense_reference_parameters,
        'parameter_reduction_vs_dense': 1.0 - head_parameters / dense_reference_parameters,
        'train_seconds': time.perf_counter() - started, 'device': str(device),
        'data_sha256': hashlib.sha256(Path(args.parquet).read_bytes()).hexdigest(),
        'warning': 'licensed public single-language subset and generic banking intents; not HyperReactor stop/redirect labels',
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    payload['float_accuracy'] = accuracy
    payload['float_macro_f1'] = f1
    float_path = args.out.with_suffix('.float.pt')
    torch.save({'schema': 'hyperreactor.minds14-crossmodal-intent.frozen-fusion-head-lowrank/1',
                'classes': classes, 'hidden_dim': args.hidden, 'rank_dim': args.rank,
                'input_dim': int(tx.shape[-1]), 'state_dict': head.state_dict()}, float_path)
    packed = quantize_state(head.state_dict())
    dequant = dequantize_state(packed)
    head.load_state_dict(dequant, strict=True)
    with torch.inference_mode():
        qlogits = head(dx); qpred = qlogits.argmax(1)
        q_true = [int(x) for x in dy.cpu().tolist()]
        q_pred = [classes[i] for i in qpred.cpu().tolist()]
        q_accuracy = sum(a == b for a, b in zip(q_true, q_pred)) / len(q_true)
        q_f1 = macro_f1(q_true, q_pred, classes)
    payload['accuracy'] = q_accuracy; payload['macro_f1'] = q_f1
    payload['quantized_accuracy'] = q_accuracy; payload['quantized_macro_f1'] = q_f1
    payload['quantization'] = 'per-tensor symmetric int8 for ndim>=2 tensors, explicit float32 scales'
    payload['float_checkpoint_bytes'] = float_path.stat().st_size
    torch.save({'schema': payload['schema'], 'classes': classes, 'hidden_dim': args.hidden,
                'rank_dim': args.rank, 'input_dim': int(tx.shape[-1]),
                'quantization': payload['quantization'], 'state_dict': packed}, args.out.with_suffix('.pt'))
    payload['checkpoint_bytes'] = args.out.with_suffix('.pt').stat().st_size
    float_path.unlink()
    payload['checkpoint_sha256'] = hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest()
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))


if __name__ == '__main__': main()
