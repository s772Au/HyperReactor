from __future__ import annotations

import argparse
import csv
import hashlib
import json
import random
import time
from collections import defaultdict
from pathlib import Path

import numpy as np
import torch
from torch import nn

SCHEMA = 'hyperreactor.mot17.proposal-calibration-head/1'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
IMAGE_WIDTH = 1920.0
IMAGE_HEIGHT = 1080.0
IOU_THRESHOLD = 0.5
THRESHOLD_GRID = np.round(np.arange(0.05, 1.0 + 0.005, 0.01), 4)
TEMPERATURE_GRID = np.round(np.linspace(0.5, 3.0, 101), 4)


class ProposalCalibrator(nn.Module):
    def __init__(self, d=len(FEATURE_NAMES)):
        super().__init__()
        self.net = nn.Sequential(
            nn.Linear(d, 16), nn.GELU(),
            nn.Linear(16, 8), nn.GELU(),
            nn.Linear(8, 1),
        )

    def forward(self, x):
        return self.net(x).squeeze(-1)


def parse_gt(path):
    out = defaultdict(list)
    with Path(path).open(encoding='utf8', newline='') as f:
        for row in csv.reader(f):
            if len(row) < 9:
                continue
            fr, tid, x, y, w, h, mark, cls, vis = row[:9]
            if int(float(cls)) != 1 or int(float(mark)) != 1:
                continue
            out[int(float(fr))].append((float(x), float(y), float(w), float(h), int(float(tid))))
    return out


def parse_det(path):
    out = defaultdict(list)
    with Path(path).open(encoding='utf8', newline='') as f:
        for row in csv.reader(f):
            if len(row) < 7:
                continue
            fr = row[0]
            x, y, w, h, conf = row[2:7]
            out[int(float(fr))].append((float(x), float(y), float(w), float(h), float(conf)))
    return out


def iou(a, b):
    ax, ay, aw, ah = a
    bx, by, bw, bh = b
    left = max(ax, bx)
    top = max(ay, by)
    right = min(ax + aw, bx + bw)
    bottom = min(ay + ah, by + bh)
    inter = max(0.0, right - left) * max(0.0, bottom - top)
    union = aw * ah + bw * bh - inter
    return inter / (union + 1e-9)


def proposal_features(x, y, w, h, conf):
    return [
        float(conf),
        float(x) / IMAGE_WIDTH,
        float(y) / IMAGE_HEIGHT,
        float(w) / IMAGE_WIDTH,
        float(h) / IMAGE_HEIGHT,
        (float(w) * float(h)) / (IMAGE_WIDTH * IMAGE_HEIGHT),
        float(w) / (float(h) + 1e-6),
    ]


def match_frame(gt_boxes, det_boxes, iou_threshold=IOU_THRESHOLD):
    """Confidence-greedy per-frame matching; each GT is matched at most once.

    Detections are visited in descending confidence order; each detection is
    assigned to the unmatched GT with the highest IoU if that IoU reaches the
    threshold. Duplicate and unmatched detections receive label 0 (FP label).
    """
    order = sorted(range(len(det_boxes)), key=lambda i: (-det_boxes[i][4], i))
    used = set()
    labels = [0] * len(det_boxes)
    for i in order:
        box = det_boxes[i][:4]
        best_iou = -1.0
        best_j = -1
        for j, g in enumerate(gt_boxes):
            if j in used:
                continue
            z = iou(box, g[:4])
            if z > best_iou:
                best_iou = z
                best_j = j
        if best_j >= 0 and best_iou >= iou_threshold:
            used.add(best_j)
            labels[i] = 1
    return labels, len(used)


def build_split(det, gt, frame_start, frame_end, iou_threshold=IOU_THRESHOLD):
    rows = []
    gt_boxes = 0
    det_boxes = 0
    matched_gt = 0
    for fr in range(frame_start, frame_end + 1):
        gs = gt.get(fr, [])
        ds = det.get(fr, [])
        gt_boxes += len(gs)
        det_boxes += len(ds)
        if not ds:
            continue
        labels, used = match_frame(gs, ds, iou_threshold)
        matched_gt += used
        for (x, y, w, h, conf), label in zip(ds, labels):
            rows.append((proposal_features(x, y, w, h, conf), int(label)))
    X = np.asarray([r[0] for r in rows], dtype=np.float32)
    if X.size == 0:
        X = np.zeros((0, len(FEATURE_NAMES)), dtype=np.float32)
    y = np.asarray([r[1] for r in rows], dtype=np.int64)
    matched_proposals = int(y.sum()) if len(y) else 0
    meta = {
        'frames': [int(frame_start), int(frame_end)],
        'frame_count': int(frame_end - frame_start + 1),
        'row_count': int(len(rows)),
        'gt_boxes': int(gt_boxes),
        'det_boxes': int(det_boxes),
        'matched_gt': int(matched_gt),
        'matched_proposals': matched_proposals,
        'unmatched_proposals': int(det_boxes - matched_proposals),
        'frame_gt_recall': float(matched_gt / gt_boxes) if gt_boxes else 0.0,
    }
    return X, y, meta


def auroc(y, scores):
    y = np.asarray(y, dtype=np.int64)
    scores = np.asarray(scores, dtype=np.float64)
    pos = scores[y == 1]
    neg = scores[y == 0]
    if len(pos) == 0 or len(neg) == 0:
        return 0.0
    order = np.argsort(scores, kind='mergesort')
    sorted_scores = scores[order]
    ranks = np.empty(len(scores), dtype=np.float64)
    i = 0
    n = len(scores)
    while i < n:
        j = i + 1
        while j < n and sorted_scores[j] == sorted_scores[i]:
            j += 1
        ranks[order[i:j]] = 0.5 * ((i + 1) + j)
        i = j
    pos_ranks = float(ranks[y == 1].sum())
    return float((pos_ranks - len(pos) * (len(pos) + 1) / 2.0) / (len(pos) * len(neg)))


def sigmoid(x):
    x = np.asarray(x, dtype=np.float64)
    out = np.empty_like(x)
    pos = x >= 0
    out[pos] = 1.0 / (1.0 + np.exp(-x[pos]))
    exp_x = np.exp(x[~pos])
    out[~pos] = exp_x / (1.0 + exp_x)
    return out


def confusion(probs, y, threshold):
    y = np.asarray(y, dtype=np.int64)
    pred = np.asarray(probs, dtype=np.float64) >= float(threshold)
    tp = int(np.sum(pred & (y == 1)))
    fp = int(np.sum(pred & (y == 0)))
    fn = int(np.sum((~pred) & (y == 1)))
    tn = int(np.sum((~pred) & (y == 0)))
    precision = tp / (tp + fp) if (tp + fp) else 0.0
    recall = tp / (tp + fn) if (tp + fn) else 0.0
    f1 = 2.0 * precision * recall / (precision + recall) if (precision + recall) else 0.0
    accuracy = (tp + tn) / len(y) if len(y) else 0.0
    return {
        'tp': tp, 'fp': fp, 'fn': fn, 'tn': tn,
        'precision': float(precision), 'recall': float(recall),
        'f1': float(f1), 'accuracy': float(accuracy),
    }


def eval_metrics(probs, y, meta, threshold):
    c = confusion(probs, y, threshold)
    return {
        'precision': c['precision'],
        'recall': c['recall'],
        'f1': c['f1'],
        'accuracy': c['accuracy'],
        'auroc': float(auroc(y, probs)),
        'tp': c['tp'],
        'fp': c['fp'],
        'fn': c['fn'],
        'threshold': float(threshold),
        'proposal_count': int(meta['det_boxes']),
        'gt_count': int(meta['gt_boxes']),
        'matched_gt': int(meta['matched_gt']),
        'frame_gt_recall': float(meta['frame_gt_recall']),
    }


def select_f1_threshold(probs, y, grid=THRESHOLD_GRID):
    best = None
    best_thr = float(grid[0])
    best_stats = None
    for thr in grid:
        c = confusion(probs, y, float(thr))
        key = (c['f1'], c['precision'], c['recall'], -float(thr))
        if best is None or key > best:
            best = key
            best_thr = float(thr)
            best_stats = c
    return best_thr, best_stats


def select_temperature(logits, y, grid=TEMPERATURE_GRID):
    logits = np.asarray(logits, dtype=np.float64)
    y = np.asarray(y, dtype=np.float64)
    best = None
    best_t = 1.0
    best_nll = float('inf')
    for t in grid:
        p = np.clip(sigmoid(logits / float(t)), 1e-12, 1.0 - 1e-12)
        nll = float(-(y * np.log(p) + (1.0 - y) * np.log(1.0 - p)).mean())
        key = (nll, abs(float(t) - 1.0))
        if best is None or key < best:
            best = key
            best_t = float(t)
            best_nll = nll
    return best_t, best_nll


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--gt', type=Path, required=True)
    ap.add_argument('--det', type=Path, required=True)
    ap.add_argument('--out', type=Path, required=True)
    ap.add_argument('--seed', type=int, default=421)
    ap.add_argument('--device', default='cuda:0')
    ap.add_argument('--epochs', type=int, default=80)
    ap.add_argument('--train-end', type=int, default=300)
    ap.add_argument('--calib-start', type=int, default=301)
    ap.add_argument('--calib-end', type=int, default=400)
    ap.add_argument('--holdout-start', type=int, default=401)
    ap.add_argument('--holdout-end', type=int, default=600)
    args = ap.parse_args()
    if not (1 <= args.train_end < args.calib_start <= args.calib_end < args.holdout_start <= args.holdout_end):
        ap.error('split frames must satisfy 1 <= train_end < calib_start <= calib_end < holdout_start <= holdout_end')

    random.seed(args.seed)
    np.random.seed(args.seed)
    torch.manual_seed(args.seed)
    if torch.cuda.is_available():
        torch.cuda.manual_seed_all(args.seed)
    dev = torch.device(args.device)
    if dev.type == 'cuda' and not torch.cuda.is_available():
        raise RuntimeError('CUDA requested but torch.cuda.is_available() is false')

    started = time.perf_counter()
    gt = parse_gt(args.gt)
    det = parse_det(args.det)
    Xtr, ytr, mtr = build_split(det, gt, 1, args.train_end)
    Xca, yca, mca = build_split(det, gt, args.calib_start, args.calib_end)
    Xho, yho, mho = build_split(det, gt, args.holdout_start, args.holdout_end)
    if len(Xtr) == 0:
        raise RuntimeError('train split has no proposals')
    if len(Xca) == 0:
        raise RuntimeError('calib split has no proposals')
    if len(Xho) == 0:
        raise RuntimeError('holdout split has no proposals')
    for split_name, labels in (('train', ytr), ('calib', yca), ('holdout', yho)):
        if int((labels == 1).sum()) == 0 or int((labels == 0).sum()) == 0:
            raise RuntimeError(f'{split_name} split lacks positive or negative proposals')

    tx = torch.from_numpy(Xtr).to(dev)
    ty = torch.from_numpy(ytr).float().to(dev)
    cx = torch.from_numpy(Xca).to(dev)
    hx = torch.from_numpy(Xho).to(dev)
    model = ProposalCalibrator(len(FEATURE_NAMES)).to(dev)
    pos = int((ytr == 1).sum())
    neg = int((ytr == 0).sum())
    pos_weight = float(neg / max(1, pos))
    optimizer = torch.optim.AdamW(model.parameters(), lr=0.01, weight_decay=1e-4)
    pos_weight_t = torch.tensor(pos_weight, dtype=torch.float32, device=dev)
    batch_size = 512
    epoch_losses = []
    for epoch in range(int(args.epochs)):
        model.train()
        perm = torch.randperm(len(tx), device=dev)
        running = 0.0
        batches = 0
        for idx in perm.split(batch_size):
            logits = model(tx[idx])
            loss = nn.functional.binary_cross_entropy_with_logits(logits, ty[idx], pos_weight=pos_weight_t)
            optimizer.zero_grad(set_to_none=True)
            loss.backward()
            optimizer.step()
            running += float(loss.detach().item())
            batches += 1
        epoch_losses.append(running / max(1, batches))
    model.eval()
    with torch.inference_mode():
        calib_logits = model(cx).detach().cpu().numpy().astype(np.float64)
        holdout_logits = model(hx).detach().cpu().numpy().astype(np.float64)

    # Temperature is fit ONLY on the calib split; holdout is never consulted.
    temperature, calib_nll = select_temperature(calib_logits, yca)
    calib_probs = sigmoid(calib_logits / temperature)
    holdout_probs = sigmoid(holdout_logits / temperature)

    # Decision thresholds are selected ONLY on calib (head probs and raw confidence).
    head_threshold, head_calib_stats = select_f1_threshold(calib_probs, yca)
    raw_calib_conf = Xca[:, 0].astype(np.float64)
    raw_holdout_conf = Xho[:, 0].astype(np.float64)
    raw_threshold, raw_calib_stats = select_f1_threshold(raw_calib_conf, yca)

    holdout_metrics = eval_metrics(holdout_probs, yho, mho, head_threshold)
    raw_metrics = eval_metrics(raw_holdout_conf, yho, mho, raw_threshold)

    # Head-only latency: batch-size-1 forward pass, synchronized per call on CUDA.
    probe = torch.zeros((1, len(FEATURE_NAMES)), dtype=torch.float32, device=dev)
    with torch.inference_mode():
        for _ in range(50):
            model(probe)
    if dev.type == 'cuda':
        torch.cuda.synchronize()
    lat_ms = []
    with torch.inference_mode():
        for _ in range(300):
            if dev.type == 'cuda':
                torch.cuda.synchronize()
            t0 = time.perf_counter_ns()
            model(probe)
            if dev.type == 'cuda':
                torch.cuda.synchronize()
            lat_ms.append((time.perf_counter_ns() - t0) / 1e6)
    p50, p95, p99 = (float(v) for v in np.percentile(np.asarray(lat_ms, dtype=np.float64), [50.0, 95.0, 99.0]))
    holdout_metrics.update({'p50_ms_head_only': p50, 'p95_ms_head_only': p95, 'p99_ms_head_only': p99})

    args.out.parent.mkdir(parents=True, exist_ok=True)
    checkpoint_path = args.out.with_suffix('.pt')
    state_dict = {k: v.detach().cpu() for k, v in model.state_dict().items()}
    torch.save({
        'schema': SCHEMA,
        'state_dict': state_dict,
        'temperature': float(temperature),
        'threshold': float(head_threshold),
        'seed': int(args.seed),
        'feature_names': FEATURE_NAMES,
    }, checkpoint_path)
    checkpoint_sha = hashlib.sha256(checkpoint_path.read_bytes()).hexdigest()

    calibration_selection = {
        'note': 'Temperature and both decision thresholds were selected only on the calib split; holdout frames were never used for selection.',
        'temperature': {
            'split': 'calib',
            'criterion': 'minimum NLL of sigmoid(logits / temperature) on calib',
            'grid': {'min': float(TEMPERATURE_GRID[0]), 'max': float(TEMPERATURE_GRID[-1]), 'points': int(len(TEMPERATURE_GRID))},
            'selected': float(temperature),
            'calib_nll': float(calib_nll),
        },
        'head_threshold': {
            'split': 'calib',
            'criterion': 'maximum F1 on grid; ties -> higher precision, then higher recall, then lower threshold',
            'grid': {'min': float(THRESHOLD_GRID[0]), 'max': float(THRESHOLD_GRID[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID))},
            'selected': float(head_threshold),
            'calib': {k: head_calib_stats[k] for k in ('precision', 'recall', 'f1', 'accuracy', 'tp', 'fp', 'fn', 'tn')},
        },
        'raw_detector_threshold': {
            'split': 'calib',
            'criterion': 'maximum F1 on grid; ties -> higher precision, then higher recall, then lower threshold',
            'grid': {'min': float(THRESHOLD_GRID[0]), 'max': float(THRESHOLD_GRID[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID))},
            'selected': float(raw_threshold),
            'calib': {k: raw_calib_stats[k] for k in ('precision', 'recall', 'f1', 'accuracy', 'tp', 'fp', 'fn', 'tn')},
        },
        'holdout_used_for_selection': False,
    }

    payload = {
        'schema': SCHEMA,
        'source': 'MOT17-02-FRCNN detector proposals (det.txt) and GT annotations (gt.txt)',
        'sequence': 'MOT17-02-FRCNN',
        'seed': int(args.seed),
        'splits': {'train': mtr, 'calib': mca, 'holdout': mho},
        'proposal_matching': {
            'iou_threshold': IOU_THRESHOLD,
            'gt_filter': 'class==1 and mark==1',
            'assignment': 'per-frame confidence-greedy; each GT matched at most once; duplicate/unmatched detections labeled 0 (FP)',
            'normalization': {'width': IMAGE_WIDTH, 'height': IMAGE_HEIGHT},
        },
        'training': {
            'loss': 'weighted_bce',
            'positive_weight': float(pos_weight),
            'temperature': float(temperature),
            'threshold': float(head_threshold),
            'feature_names': FEATURE_NAMES,
            'epochs': int(args.epochs),
            'seed': int(args.seed),
            'batch_size': batch_size,
            'optimizer': 'AdamW(lr=0.01, weight_decay=0.0001)',
            'train_positive_proposals': pos,
            'train_negative_proposals': neg,
            'train_loss_first_epoch': float(epoch_losses[0]),
            'train_loss_final_epoch': float(epoch_losses[-1]),
            'temperature_selection_split': 'calib',
            'threshold_selection_split': 'calib',
        },
        'calibration_selection': calibration_selection,
        'metrics': holdout_metrics,
        'raw_detector_baseline': raw_metrics,
        'contract': {
            'execution_authorized': False,
            'effect_invoked': False,
            'effect_free': True,
            'receipt_order_strict': True,
            'statuses': ['suggestion', 'defer', 'abstain'],
            'advisory_only': True,
        },
        'limitations': [
            'Same-sequence temporal holdout only (MOT17-02-FRCNN frames 401-600 are unseen during training/calibration); no cross-sequence generalization is established.',
            'Features are normalized with the fixed 1920x1080 image size; other resolutions or aspect ratios are not covered.',
            'The calibration head is advisory-only and effect-free and cannot grant Trigger or execution permission.',
            'Raw frames, ground-truth annotations and detector proposal files remain private and are not uploaded to any repository.',
            'Proposal matching uses per-frame IoU>=0.5 with confidence-greedy one-to-one GT assignment; it does not measure tracking or association.',
        ],
        'provenance': {
            'gt_sha256': hashlib.sha256(args.gt.read_bytes()).hexdigest(),
            'det_sha256': hashlib.sha256(args.det.read_bytes()).hexdigest(),
        },
        'timing': {
            'wall_seconds_total': float(time.perf_counter() - started),
            'latency_ms_head_only': {
                'p50': p50, 'p95': p95, 'p99': p99,
                'samples': 300, 'warmup': 50, 'batch_size': 1,
                'includes_cuda_sync': dev.type == 'cuda',
            },
        },
        'device': str(dev),
        'checkpoint_sha256': checkpoint_sha,
    }
    args.out.write_text(json.dumps(payload, indent=2) + '\n', encoding='utf-8')
    print(json.dumps({
        'seed': int(args.seed),
        'temperature': float(temperature),
        'threshold': float(head_threshold),
        'raw_threshold': float(raw_threshold),
        'metrics': holdout_metrics,
        'raw_detector_baseline': raw_metrics,
        'checkpoint_sha256': checkpoint_sha,
    }))


if __name__ == '__main__':
    main()
