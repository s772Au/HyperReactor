"""Train a frozen DistilBERT head on the licensed local MINDs14 transcriptions."""
from __future__ import annotations
import argparse, hashlib, json, random, time
from pathlib import Path

import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel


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


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--model', required=True)
    p.add_argument('--parquet', required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--device', default='cuda:0')
    p.add_argument('--seed', type=int, default=43)
    p.add_argument('--epochs', type=int, default=80)
    p.add_argument('--batch', type=int, default=32)
    args = p.parse_args()
    if args.out.exists():
        raise SystemExit('output exists')
    random.seed(args.seed)
    torch.manual_seed(args.seed)
    device = torch.device(args.device)
    started = time.perf_counter()
    import pyarrow.parquet as pq

    rows = pq.read_table(args.parquet, columns=['transcription', 'intent_class', 'path']).to_pylist()
    rows = [r for r in rows if r.get('transcription')]
    classes = sorted({int(r['intent_class']) for r in rows})
    rng = random.Random(args.seed)
    rng.shuffle(rows)
    cut = int(len(rows) * 0.8)
    train_rows, dev_rows = rows[:cut], rows[cut:]
    tokenizer = AutoTokenizer.from_pretrained(args.model, local_files_only=True)
    encoder = DistilBertModel.from_pretrained(args.model, local_files_only=True).to(device).eval()
    for q in encoder.parameters():
        q.requires_grad_(False)

    def embed(items):
        all_emb = []
        with torch.inference_mode():
            for i in range(0, len(items), args.batch):
                text = [str(item['transcription']) for item in items[i:i + args.batch]]
                batch = tokenizer(text, padding=True, truncation=True, max_length=96, return_tensors='pt')
                batch = {k: v.to(device) for k, v in batch.items()}
                hidden = encoder(**batch).last_hidden_state
                mask = batch['attention_mask'].unsqueeze(-1).float()
                all_emb.append((hidden * mask).sum(1) / mask.sum(1).clamp_min(1.0))
        return torch.cat(all_emb).float()

    tx, dx = embed(train_rows), embed(dev_rows)
    ty = torch.tensor([int(r['intent_class']) for r in train_rows], device=device)
    dy = torch.tensor([int(r['intent_class']) for r in dev_rows], device=device)
    head = nn.Sequential(
        nn.LayerNorm(tx.shape[-1]), nn.Linear(tx.shape[-1], 256), nn.GELU(),
        nn.Dropout(.10), nn.Linear(256, len(classes))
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
        for _ in range(20):
            head(probe)
        if device.type == 'cuda':
            torch.cuda.synchronize(device)
        values = []
        for _ in range(200):
            t = time.perf_counter_ns()
            head(probe)
            if device.type == 'cuda':
                torch.cuda.synchronize(device)
            values.append(time.perf_counter_ns() - t)
        values.sort()
        p95_head = values[int(.95 * len(values)) - 1] / 1e6
    payload = {
        'schema': 'hyperreactor.minds14-text-intent.distilbert-head/1',
        'model': args.model,
        'dataset': 'PolyAI/minds14 zh-CN transcription local parquet',
        'rows': len(rows), 'train_rows': len(train_rows), 'dev_rows': len(dev_rows),
        'classes': classes, 'accuracy': accuracy, 'macro_f1': f1, 'confusion': confusion,
        'p95_ms_head_only_after_frozen_encoder': p95_head,
        'train_seconds': time.perf_counter() - started, 'device': str(device),
        'data_sha256': hashlib.sha256(Path(args.parquet).read_bytes()).hexdigest(),
        'warning': 'licensed public single-language subset and generic banking intents; not HyperReactor stop/redirect labels',
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    torch.save({'schema': payload['schema'], 'classes': classes, 'state_dict': head.state_dict()}, args.out.with_suffix('.pt'))
    payload['checkpoint_sha256'] = hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest()
    args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(payload, ensure_ascii=False, sort_keys=True))


if __name__ == '__main__':
    main()
