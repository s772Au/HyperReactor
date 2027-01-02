"""MOT17 proposal-calibration adapt150+adapt350 probability ensemble evaluation (evaluation-only).

Loads the four published adapt-wave checkpoints (seeds 437/438 x adapt150/adapt350),
recomputes member logits on the shared fixed1920 features, converts probabilities with
each checkpoint's stored temperature (p_m = sigmoid(logit_m / T_m); no refit), forms the
predeclared probability ensembles, selects one common five-sequence-calib macro-F1
threshold per ensemble object, and evaluates holdouts.  This script never trains, never
fits temperatures, never writes checkpoints and never mutates manifests.
"""
from __future__ import annotations

import argparse
import configparser
import csv
import hashlib
import json
import re
import time
from collections import defaultdict
from pathlib import Path

import numpy as np
import torch
from torch import nn

SCHEMA = 'hyperreactor.mot17.proposal-calibration-adapt-ensemble-eval.result/1'
WAVE = 'MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
IOU_THRESHOLD = 0.5
FIXED_WIDTH = 1920.0
FIXED_HEIGHT = 1080.0
NORMALIZATION = 'fixed1920'
THRESHOLD_RULE = 'macro_f1_calib_5seq'
RAW_THRESHOLD_PREDECLARED = 0.62
THRESHOLD_GRID = np.round(np.arange(0.05, 1.0 + 0.005, 0.01), 4)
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
EXPECTED_SEQINFO = {
    'MOT17-02-FRCNN': {'frame_count': 600, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-04-FRCNN': {'frame_count': 1050, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-05-FRCNN': {'frame_count': 837, 'imWidth': 640, 'imHeight': 480},
    'MOT17-09-FRCNN': {'frame_count': 525, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-10-FRCNN': {'frame_count': 654, 'imWidth': 1920, 'imHeight': 1080},
}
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
MACRO_METRIC_KEYS = ['precision', 'recall', 'f1', 'accuracy', 'auroc']

MEMBERS = [
    {
        'member_id': 'seed437_adapt150',
        'seed': 437,
        'variant': 'adapt150',
        'file': 'mot17-proposal-adapt-seed437-adapt150-20270102.pt',
        'source_artifact': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result_adapt150.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed437-adapt150-20270102.pt',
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
        'file': 'mot17-proposal-adapt-seed437-adapt350-20270102.pt',
        'source_artifact': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result_adapt350.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed437-adapt350-20270102.pt',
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
        'file': 'mot17-proposal-adapt-seed438-adapt150-20270102.pt',
        'source_artifact': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-b-20270101/result_adapt150.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed438-adapt150-20270102.pt',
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
        'file': 'mot17-proposal-adapt-seed438-adapt350-20270102.pt',
        'source_artifact': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/mot17-target-presence-wide-gpuhub-b-20270101/result_adapt350.pt',
        'published_public_path': 'research/duplex/hyperreactor/checkpoints/20270101/mot17-proposal-adapt-seed438-adapt350-20270102.pt',
        'sha256': '759b4e2510ae23b2623f351948c5061209485174cbdb6c0cac79e89d43a5df4e',
        'bytes': 14773,
        'temperature': 1.85,
        'threshold': 0.26,
        'raw_threshold': 0.62,
    },
]
MEMBER_IDS = [m['member_id'] for m in MEMBERS]
ENSEMBLE_SPECS = {
    'ensemble4_mean_prob': {
        'members': ['seed437_adapt150', 'seed437_adapt350', 'seed438_adapt150', 'seed438_adapt350'],
        'object_role': 'primary',
        'description': 'equal-weight mean probability of all four published members (seed437/438 x adapt150/adapt350)',
    },
    'ensemble2_seed437_mean_prob': {
        'members': ['seed437_adapt150', 'seed437_adapt350'],
        'object_role': 'secondary_seed_ensemble',
        'seed': 437,
        'description': 'equal-weight mean probability of seed437 adapt150 and adapt350',
    },
    'ensemble2_seed438_mean_prob': {
        'members': ['seed438_adapt150', 'seed438_adapt350'],
        'object_role': 'secondary_seed_ensemble',
        'seed': 438,
        'description': 'equal-weight mean probability of seed438 adapt150 and adapt350',
    },
}
QUOTED_REFERENCES = {
    'source_artifact': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/aggregate.json',
    'source_sha256': 'ce3aa64a3f985baa774cc4370b0025a1b997aec7167e5a90196cb815e21976b5',
    'public_evidence_path': 'research/duplex/hyperreactor/evidence/mot17-proposal-calibration-adapt-20270102.json',
    'public_evidence_sha256': '3e9f997e1f3f30648ec81fcb5ddc0712958ad7dd1e3cbf0dce80067029548ca2',
    'public_checkpoint_manifest_path': 'research/duplex/hyperreactor/checkpoints/20270101/manifest.json',
    'public_commit': '62ceeeae74283f023c2c20b6b77fcddd3b9534d0',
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
    'raw_threshold_reference': 0.62,
    'hypothesis_constants': {
        'i_05_auroc_floor_quoted_adapt350_mean': 0.8918087121212122,
        'ii_05_f1_floor_min_quoted_adapt150_adapt350': 0.9770672496640933,
        'iii_seen10_f1_floor_raw': 0.883756345177665,
        'v_ensemble2_two_seed_threshold_range_limit': 0.05,
    },
}
GATE_RULE_TEXT = (
    'Transparent post-hoc descriptive gate, predeclared before running: for each ensemble object as a single scoring rule: '
    '(a) 05 holdout [501,837] F1 >= raw F1; (b) 05 holdout AUROC >= raw AUROC; '
    '(c) seen 02/04/09/10 holdout F1 >= raw for each sequence; (d) seen 02/04/09/10 holdout AUROC > raw for each sequence (strict); '
    '(e) ensemble2 two-seed threshold range <= 0.05 (ensemble4 uses one shared threshold, recorded e=true/single-threshold). '
    'Only objects passing all checks are labelled advisory-comparison candidates; otherwise diagnostic. '
    'No rule changes, no member cherry-picking, no holdout-based selection.'
)
HYPOTHESIS_TEXT = (
    'adapt_ensemble_pareto_bridge (Primary ensemble4_mean_prob): '
    '(i) 05 holdout AUROC >= quoted adapt350 seed-mean 0.8918087121212122; '
    '(ii) 05 holdout F1 >= min(quoted adapt150 0.977572024827905, quoted adapt350 0.9770672496640933) = 0.9770672496640933; '
    '(iii) seen MOT17-10 holdout F1 >= raw 0.883756345177665; '
    '(iv) seen 02/04/09/10 holdout F1 >= raw and AUROC > raw for each sequence; '
    '(v) ensemble2 two-seed threshold range <= 0.05 when applicable (recorded not-applicable/single-threshold for ensemble4). '
    'All applicable checks must pass to label hypothesis_supported; this does not override the gate.'
)
LOCAL_PATH_RE = re.compile(r'(?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s"\x27]*')
REMOTE_USER_PATH_RE = re.compile(r'/tmp/|/home/|\\Users\\')


class ProposalCalibrator(nn.Module):
    def __init__(self, hidden_sizes, d=len(FEATURE_NAMES)):
        super().__init__()
        dims = [int(d)] + [int(v) for v in hidden_sizes] + [1]
        layers = []
        for i in range(len(dims) - 1):
            layers.append(nn.Linear(dims[i], dims[i + 1]))
            if i < len(dims) - 2:
                layers.append(nn.GELU())
        self.net = nn.Sequential(*layers)

    def forward(self, x):
        return self.net(x).squeeze(-1)


def sha256_file(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def read_seqinfo(path):
    cp = configparser.ConfigParser()
    if not cp.read(str(path), encoding='utf-8'):
        raise RuntimeError('failed to read seqinfo file')
    sec = cp['Sequence'] if cp.has_section('Sequence') else cp[cp.sections()[0]]
    return {
        'name': sec.get('name', ''),
        'seqLength': int(sec.get('seqLength')),
        'imWidth': int(sec.get('imWidth')),
        'imHeight': int(sec.get('imHeight')),
        'frameRate': int(sec.get('frameRate', '0')),
    }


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


def match_frame(gt_boxes, det_boxes, iou_threshold=IOU_THRESHOLD):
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


def build_split_rows(det, gt, frame_start, frame_end, iou_threshold=IOU_THRESHOLD):
    rows = []
    gt_boxes = 0
    det_boxes = 0
    matched_gt = 0
    for fr in range(int(frame_start), int(frame_end) + 1):
        gs = gt.get(fr, [])
        ds = det.get(fr, [])
        gt_boxes += len(gs)
        det_boxes += len(ds)
        if not ds:
            continue
        labels, used = match_frame(gs, ds, iou_threshold)
        matched_gt += used
        for (x, y, w, h, conf), label in zip(ds, labels):
            rows.append((float(x), float(y), float(w), float(h), float(conf), int(label)))
    meta = {
        'frames': [int(frame_start), int(frame_end)],
        'frame_count': int(frame_end - frame_start + 1),
        'row_count': int(len(rows)),
        'gt_boxes': int(gt_boxes),
        'det_boxes': int(det_boxes),
        'matched_gt': int(matched_gt),
        'matched_proposals': int(sum(r[5] for r in rows)),
        'unmatched_proposals': int(det_boxes - sum(r[5] for r in rows)),
        'frame_gt_recall': float(matched_gt / gt_boxes) if gt_boxes else 0.0,
    }
    return rows, meta


def labels_from_rows(rows):
    return np.asarray([r[5] for r in rows], dtype=np.int64)


def build_features(rows, variant=NORMALIZATION, im_width=None, im_height=None):
    if variant != NORMALIZATION:
        raise ValueError('only fixed1920 normalization is supported; got ' + repr(variant))
    if not rows:
        return np.zeros((0, len(FEATURE_NAMES)), dtype=np.float32)
    arr = np.asarray(rows, dtype=np.float64)
    x = arr[:, 0]
    y = arr[:, 1]
    w = arr[:, 2]
    h = arr[:, 3]
    conf = arr[:, 4]
    width = FIXED_WIDTH
    height = FIXED_HEIGHT
    aspect = np.divide(w, h, out=np.zeros_like(w), where=h > 0)
    X = np.stack([
        conf,
        x / width,
        y / height,
        w / width,
        h / height,
        (w / width) * (h / height),
        aspect,
    ], axis=1)
    return X.astype(np.float32)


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
        'tn': c['tn'],
        'threshold': float(threshold),
        'proposal_count': int(meta['det_boxes']),
        'gt_count': int(meta['gt_boxes']),
        'matched_gt': int(meta['matched_gt']),
        'frame_gt_recall': float(meta['frame_gt_recall']),
    }


def macro_stats_at(probs_by_seq, y_by_seq, seq_names, threshold):
    per_seq = {}
    for seq in seq_names:
        per_seq[seq] = confusion(probs_by_seq[seq], y_by_seq[seq], float(threshold))
    macro_f1 = float(sum(per_seq[s]['f1'] for s in seq_names) / len(seq_names))
    macro_precision = float(sum(per_seq[s]['precision'] for s in seq_names) / len(seq_names))
    macro_recall = float(sum(per_seq[s]['recall'] for s in seq_names) / len(seq_names))
    return {
        'threshold': float(threshold),
        'macro_f1': macro_f1,
        'macro_precision': macro_precision,
        'macro_recall': macro_recall,
        'per_sequence': per_seq,
    }


def select_macro_f1_threshold(probs_by_seq, y_by_seq, seq_names, grid=THRESHOLD_GRID):
    best = None
    best_thr = float(grid[0])
    best_stats = None
    for thr in grid:
        stats = macro_stats_at(probs_by_seq, y_by_seq, seq_names, float(thr))
        key = (stats['macro_f1'], stats['macro_precision'], stats['macro_recall'], -float(thr))
        if best is None or key > best:
            best = key
            best_thr = float(thr)
            best_stats = stats
    return best_thr, best_stats


def predict_logits(model, X, dev, batch_size=8192):
    parts = []
    with torch.inference_mode():
        for start in range(0, len(X), batch_size):
            xb = torch.from_numpy(np.ascontiguousarray(X[start:start + batch_size])).to(dev)
            parts.append(model(xb).detach().cpu().numpy().astype(np.float64))
    if not parts:
        return np.zeros((0,), dtype=np.float64)
    return np.concatenate(parts)


def load_sequences(data_root):
    data_root = Path(data_root)
    seq_infos = {}
    gts = {}
    dets = {}
    provenance = {}
    for seq in SEQUENCES:
        seq_dir = data_root / seq
        for filename in ('gt.txt', 'det.txt', 'seqinfo.ini'):
            if not (seq_dir / filename).exists():
                raise FileNotFoundError(f'missing {seq}/{filename}')
        info = read_seqinfo(seq_dir / 'seqinfo.ini')
        expected = EXPECTED_SEQINFO[seq]
        actual = {'frame_count': info['seqLength'], 'imWidth': info['imWidth'], 'imHeight': info['imHeight']}
        if actual != expected:
            raise RuntimeError(f'{seq} seqinfo mismatch: actual={actual} expected={expected}')
        if info['name'] and info['name'] != seq:
            raise RuntimeError(f'{seq} seqinfo name mismatch: {info["name"]!r}')
        seq_infos[seq] = info
        gts[seq] = parse_gt(seq_dir / 'gt.txt')
        dets[seq] = parse_det(seq_dir / 'det.txt')
        provenance[seq] = {
            'files': {'gt.txt': f'data/{seq}/gt.txt', 'det.txt': f'data/{seq}/det.txt', 'seqinfo.ini': f'data/{seq}/seqinfo.ini'},
            'gt_sha256': sha256_file(seq_dir / 'gt.txt'),
            'det_sha256': sha256_file(seq_dir / 'det.txt'),
            'seqinfo_sha256': sha256_file(seq_dir / 'seqinfo.ini'),
        }
    return seq_infos, gts, dets, provenance


def mean_metric_dicts(dicts, keys):
    if not dicts:
        raise RuntimeError('mean_metric_dicts received no dicts')
    return {k: float(sum(float(d[k]) for d in dicts) / len(dicts)) for k in keys}


def macro_metric_mean(per_seq_metrics):
    return {k: float(sum(float(per_seq_metrics[s][k]) for s in per_seq_metrics) / len(per_seq_metrics)) for k in MACRO_METRIC_KEYS}


def summarize_holdout(probs_by_seq, threshold, holdout_y, holdout_meta, seq_infos):
    holdout = {}
    for seq in SEQUENCES:
        metrics = eval_metrics(probs_by_seq[seq], holdout_y[seq], holdout_meta[seq], threshold)
        info = seq_infos[seq]
        holdout[seq] = {
            'sequence': seq,
            'evaluated_frames': list(HOLDOUT_SPLITS[seq]),
            'evaluated_frame_count': int(holdout_meta[seq]['frame_count']),
            'resolution_differs_from_fixed1920': bool((info['imWidth'], info['imHeight']) != (int(FIXED_WIDTH), int(FIXED_HEIGHT))),
            'target_domain_sequence': bool(seq == TARGET_SEQUENCE),
            'metrics': metrics,
        }
    seen = {seq: holdout[seq]['metrics'] for seq in SEEN_SEQUENCES}
    all_five = {seq: holdout[seq]['metrics'] for seq in SEQUENCES}
    return {
        'holdout': holdout,
        'target_05': holdout[TARGET_SEQUENCE]['metrics'],
        'seen': seen,
        'seen_macro': macro_metric_mean(seen),
        'all_five_macro': macro_metric_mean(all_five),
    }


def make_calibration_payload(probs_by_seq, y_by_seq, threshold, stats, calibration_rows):
    return {
        'threshold_rule': THRESHOLD_RULE,
        'selected_threshold': float(threshold),
        'macro_calib': stats,
        'grid': {'min': float(THRESHOLD_GRID[0]), 'max': float(THRESHOLD_GRID[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID))},
        'calib_sequences': list(CALIB_SEQUENCES),
        'calib_split': {seq: list(CALIB_SPLITS[seq]) for seq in CALIB_SEQUENCES},
        'calib_rows': int(sum(len(y_by_seq[s]) for s in CALIB_SEQUENCES)),
        'calib_positive_proposals': int(sum(int((y_by_seq[s] == 1).sum()) for s in CALIB_SEQUENCES)),
        'calib_negative_proposals': int(sum(int((y_by_seq[s] == 0).sum()) for s in CALIB_SEQUENCES)),
        'per_sequence_calib_rows': calibration_rows,
        'selection_criterion': 'maximize unweighted mean of the five per-sequence calib F1 values over grid [0.05,1.0] step 0.01; ties -> higher macro precision, then higher macro recall, then lower threshold',
        'holdout_used_for_selection': False,
        'note': 'One common threshold selected only on merged five-sequence calib (02 [301,400], 04 [701,900], 09 [351,450], 10 [401,500], 05 [351,500]); holdout never used. Member temperatures are stored checkpoint values, not refitted.',
    }


def make_ensemble_definition(member_ids):
    return {
        'probability_formula_member': 'p_m = sigmoid(logit_m / T_m), T_m = stored checkpoint temperature, logit_m from fixed1920 7-feature MLP; no member temperature refit',
        'ensemble_probability_formula': 'p_ensemble = (1/M) * sum_m p_m (equal-weight arithmetic mean of member probabilities)',
        'member_count': len(member_ids),
        'member_ids': list(member_ids),
        'weights': {m: float(1.0 / len(member_ids)) for m in member_ids},
    }


def compute_gate(object_key, summary, raw_summary, thresholds_info, object_threshold, threshold_note):
    t05 = summary['target_05']
    r05 = raw_summary['target_05']
    seen = summary['seen']
    raw_seen = raw_summary['seen']
    checks = {
        'a_target_05_holdout_f1_ge_raw': bool(float(t05['f1']) >= float(r05['f1']) - 1e-12),
        'b_target_05_holdout_auroc_ge_raw': bool(float(t05['auroc']) >= float(r05['auroc']) - 1e-12),
        'c_seen_holdout_f1_ge_raw_all_seqs': bool(all(float(seen[s]['f1']) >= float(raw_seen[s]['f1']) - 1e-12 for s in SEEN_SEQUENCES)),
        'd_seen_holdout_auroc_gt_raw_all_seqs': bool(all(float(seen[s]['auroc']) > float(raw_seen[s]['auroc']) for s in SEEN_SEQUENCES)),
    }
    if object_key == 'ensemble4_mean_prob':
        e_passed = True
        e_info = {
            'applicable': False,
            'mode': 'single-threshold',
            'single_threshold': True,
            'passed': True,
            'detail': 'ensemble4_mean_prob uses one shared threshold selected on merged five-sequence calib; two-seed threshold range is not applicable and is recorded as e=true/single-threshold',
        }
    else:
        thr_range = float(thresholds_info['two_seed_threshold_range'])
        e_passed = bool(thr_range <= 0.05 + 1e-12)
        e_info = {
            'applicable': True,
            'mode': 'two-seed-threshold-range',
            'thresholds_per_seed': {str(k): float(v) for k, v in thresholds_info['per_seed'].items()},
            'two_seed_threshold_range': thr_range,
            'limit': 0.05,
            'passed': e_passed,
        }
    checks['e_two_seed_threshold_range_le_0_05'] = bool(e_passed)
    failed = [k for k, v in checks.items() if not v]
    all_pass = len(failed) == 0
    evidence_seen = {}
    for s in SEEN_SEQUENCES:
        evidence_seen[s] = {
            'f1': float(seen[s]['f1']),
            'raw_f1': float(raw_seen[s]['f1']),
            'f1_delta': float(seen[s]['f1'] - raw_seen[s]['f1']),
            'auroc': float(seen[s]['auroc']),
            'raw_auroc': float(raw_seen[s]['auroc']),
            'auroc_delta': float(seen[s]['auroc'] - raw_seen[s]['auroc']),
        }
    return {
        'object': object_key,
        'threshold_used': float(object_threshold),
        'threshold_note': threshold_note,
        'checks': checks,
        'e_detail': e_info,
        'checks_scope': {
            'a': '05 holdout [501,837] F1 >= raw F1 (tolerance 1e-12)',
            'b': '05 holdout [501,837] AUROC >= raw AUROC (tolerance 1e-12)',
            'c': 'seen 02/04/09/10 holdout F1 >= raw F1 for each sequence (tolerance 1e-12)',
            'd': 'seen 02/04/09/10 holdout AUROC > raw AUROC for each sequence (strict)',
            'e': 'ensemble2: max-min of the two seed-level ensemble2 thresholds <= 0.05 (tolerance 1e-12); ensemble4: single shared threshold recorded e=true/single-threshold',
        },
        'evidence': {
            'target_05': {
                'f1': float(t05['f1']),
                'raw_f1': float(r05['f1']),
                'f1_delta': float(t05['f1'] - r05['f1']),
                'auroc': float(t05['auroc']),
                'raw_auroc': float(r05['auroc']),
                'auroc_delta': float(t05['auroc'] - r05['auroc']),
            },
            'seen': evidence_seen,
            'threshold_range': e_info.get('two_seed_threshold_range'),
        },
        'all_checks_pass': bool(all_pass),
        'failed_checks': failed,
        'status': 'advisory_candidate_comparison' if all_pass else 'diagnostic_only',
        'admission_label': 'advisory-comparison-candidate' if all_pass else 'diagnostic',
        'recommend_advisory_comparison': bool(all_pass),
    }


def compute_hypothesis(object_key, summary, raw_summary, gate, thresholds_info):
    t05 = summary['target_05']
    seen = summary['seen']
    raw_seen = raw_summary['seen']
    c = QUOTED_REFERENCES['hypothesis_constants']
    checks = {
        'i_target_05_auroc_ge_quoted_adapt350_mean': bool(float(t05['auroc']) >= c['i_05_auroc_floor_quoted_adapt350_mean'] - 1e-12),
        'ii_target_05_f1_ge_min_quoted_adapt150_adapt350': bool(float(t05['f1']) >= c['ii_05_f1_floor_min_quoted_adapt150_adapt350'] - 1e-12),
        'iii_seen10_f1_ge_raw': bool(float(seen['MOT17-10-FRCNN']['f1']) >= c['iii_seen10_f1_floor_raw'] - 1e-12),
        'iv_seen_all_f1_ge_raw_and_auroc_gt_raw': bool(all(float(seen[s]['f1']) >= float(raw_seen[s]['f1']) - 1e-12 and float(seen[s]['auroc']) > float(raw_seen[s]['auroc']) for s in SEEN_SEQUENCES)),
    }
    if object_key == 'ensemble4_mean_prob':
        v_applicable = False
        v_passed = True
        v_info = {
            'applicable': False,
            'single_threshold': True,
            'passed': True,
            'note': 'ensemble4_mean_prob is a single-threshold object; per predeclared hypothesis rule (v) is recorded not-applicable/single-threshold',
        }
    else:
        v_applicable = True
        thr_range = float(thresholds_info['two_seed_threshold_range'])
        v_passed = bool(thr_range <= c['v_ensemble2_two_seed_threshold_range_limit'] + 1e-12)
        v_info = {
            'applicable': True,
            'thresholds_per_seed': {str(k): float(v) for k, v in thresholds_info['per_seed'].items()},
            'two_seed_threshold_range': thr_range,
            'limit': float(c['v_ensemble2_two_seed_threshold_range_limit']),
            'passed': v_passed,
        }
    checks['v_two_seed_ensemble2_threshold_range_le_0_05'] = bool(v_passed)
    failed = [k for k, v in checks.items() if not v]
    supported = len(failed) == 0
    gate_pass = bool(gate['all_checks_pass'])
    only_b_failed = gate['failed_checks'] == ['b_target_05_holdout_auroc_ge_raw']
    if supported and gate_pass:
        note = 'hypothesis_supported and all gate checks (a)-(e) pass: advisory-comparison candidate (still descriptive, single fixed split, two seeds, effect-free).'
    elif supported and only_b_failed:
        note = 'hypothesis_supported and descriptive Pareto bridge holds (05 AUROC >= quoted adapt350 mean, 05 F1 >= min quoted adapt150/adapt350, seen10 F1 >= raw, all seen F1/AUROC pass); gate (b) 05 holdout AUROC < raw fails, so status remains diagnostic-only as predeclared.'
    elif supported:
        note = 'hypothesis_supported (all applicable hypothesis checks i-v pass) but the separate gate fails ' + ','.join(gate['failed_checks']) + '; status remains diagnostic-only.'
    else:
        note = 'hypothesis_not_supported; failed checks: ' + ','.join(failed) + '; gate failed checks: ' + (','.join(gate['failed_checks']) if gate['failed_checks'] else 'none') + '.'
    return {
        'hypothesis': 'adapt_ensemble_pareto_bridge',
        'object': object_key,
        'scope': 'primary' if object_key == 'ensemble4_mean_prob' else 'descriptive_secondary',
        'checks': checks,
        'v_detail': v_info,
        'failed_checks': failed,
        'hypothesis_supported': bool(supported),
        'verdict': 'hypothesis_supported' if supported else 'hypothesis_not_supported',
        'descriptive_pareto_bridge_holds': bool(supported),
        'gate_all_checks_pass': gate_pass,
        'gate_status': gate['status'],
        'gate_admission_label': gate['admission_label'],
        'gate_failed_checks': list(gate['failed_checks']),
        'only_gate_b_failed': bool(only_b_failed),
        'pareto_bridge_note': note,
        'constants': {
            'i_05_auroc_floor_quoted_adapt350_mean': c['i_05_auroc_floor_quoted_adapt350_mean'],
            'ii_05_f1_floor_min_quoted_adapt150_adapt350': c['ii_05_f1_floor_min_quoted_adapt150_adapt350'],
            'iii_seen10_f1_floor_raw': c['iii_seen10_f1_floor_raw'],
            'iv_seen_f1_ge_raw_and_auroc_gt_raw': 'each seen sequence 02/04/09/10',
            'v_ensemble2_two_seed_threshold_range_limit': c['v_ensemble2_two_seed_threshold_range_limit'],
        },
    }


def scan_forbidden_paths(obj, where='$'):
    hits = []
    if isinstance(obj, dict):
        for k, v in obj.items():
            hits.extend(scan_forbidden_paths(v, where + '.' + str(k)))
    elif isinstance(obj, (list, tuple)):
        for i, v in enumerate(obj):
            hits.extend(scan_forbidden_paths(v, where + '[' + str(i) + ']'))
    elif isinstance(obj, str):
        if LOCAL_PATH_RE.search(obj) or REMOTE_USER_PATH_RE.search(obj):
            hits.append(where)
    return hits


def run(data_root, ckpt_root, out_dir, device):
    started = time.perf_counter()
    started_unix = time.time()
    dev = torch.device(device)
    if dev.type == 'cuda' and not torch.cuda.is_available():
        raise RuntimeError('CUDA requested but torch.cuda.is_available() is false')
    device_info = {
        'torch_version': torch.__version__,
        'torch_cuda_version': torch.version.cuda,
        'cuda_available': bool(torch.cuda.is_available()),
        'cuda_device_count': int(torch.cuda.device_count()) if torch.cuda.is_available() else 0,
    }
    if dev.type == 'cuda':
        device_info['device_name'] = torch.cuda.get_device_name(dev)
        device_info['device_capability'] = list(torch.cuda.get_device_capability(dev))

    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    ckpt_root = Path(ckpt_root)

    seq_infos, gts, dets, data_provenance = load_sequences(data_root)
    split_cache = {}

    def get_split(seq, rng):
        key = (seq, int(rng[0]), int(rng[1]))
        if key not in split_cache:
            rows, meta = build_split_rows(dets[seq], gts[seq], int(rng[0]), int(rng[1]), IOU_THRESHOLD)
            X = build_features(rows, NORMALIZATION, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
            y = labels_from_rows(rows)
            if len(X) != len(y):
                raise RuntimeError(f'{seq}: feature/label length mismatch')
            split_cache[key] = {'rows': rows, 'X': X, 'y': y, 'meta': meta, 'frames': [int(rng[0]), int(rng[1])]}
        return split_cache[key]

    calib_data = {seq: get_split(seq, CALIB_SPLITS[seq]) for seq in CALIB_SEQUENCES}
    holdout_data = {seq: get_split(seq, HOLDOUT_SPLITS[seq]) for seq in SEQUENCES}
    calib_y = {seq: calib_data[seq]['y'] for seq in CALIB_SEQUENCES}
    holdout_y = {seq: holdout_data[seq]['y'] for seq in SEQUENCES}
    holdout_meta = {seq: holdout_data[seq]['meta'] for seq in SEQUENCES}
    calib_x_by_seq = {seq: calib_data[seq]['X'] for seq in CALIB_SEQUENCES}
    holdout_x_by_seq = {seq: holdout_data[seq]['X'] for seq in SEQUENCES}
    raw_calib_conf = {seq: calib_x_by_seq[seq][:, 0].astype(np.float64) for seq in CALIB_SEQUENCES}
    raw_holdout_conf = {seq: holdout_x_by_seq[seq][:, 0].astype(np.float64) for seq in SEQUENCES}

    for seq in CALIB_SEQUENCES:
        if len(calib_y[seq]) == 0 or int((calib_y[seq] == 1).sum()) == 0 or int((calib_y[seq] == 0).sum()) == 0:
            raise RuntimeError(f'{seq}: calib split lacks proposals or a class')
    for seq in SEQUENCES:
        if len(holdout_y[seq]) == 0 or int((holdout_y[seq] == 1).sum()) == 0 or int((holdout_y[seq] == 0).sum()) == 0:
            raise RuntimeError(f'{seq}: holdout split lacks proposals or a class')
    if holdout_meta[TARGET_SEQUENCE]['frame_count'] != 337:
        raise RuntimeError('target holdout frame_count is not 337')

    calibration_rows = {}
    for seq in CALIB_SEQUENCES:
        calibration_rows[seq] = {
            'frames': list(CALIB_SPLITS[seq]),
            'rows': int(len(calib_y[seq])),
            'positive_proposals': int((calib_y[seq] == 1).sum()),
            'negative_proposals': int((calib_y[seq] == 0).sum()),
        }

    checkpoint_validations = []
    checkpoints_public = {}
    member_probs = {}
    members_payload = {}
    expected_checkpoint_errors = []
    for spec in MEMBERS:
        mid = spec['member_id']
        fp = ckpt_root / spec['file']
        if not fp.exists():
            expected_checkpoint_errors.append(f'{mid}: checkpoint file missing: {spec["file"]}')
            continue
        local_sha = sha256_file(fp)
        local_bytes = int(fp.stat().st_size)
        errors = []
        if local_sha != spec['sha256']:
            errors.append(f'{mid}: sha256 mismatch local={local_sha} expected={spec["sha256"]}')
        if local_bytes != int(spec['bytes']):
            errors.append(f'{mid}: bytes mismatch local={local_bytes} expected={spec["bytes"]}')
        ckpt = torch.load(fp, map_location='cpu', weights_only=False)
        if not isinstance(ckpt, dict):
            raise RuntimeError(f'{mid}: checkpoint is not a dict')
        meta_errors = []
        if ckpt.get('schema') != 'hyperreactor.mot17.proposal-calibration-multiseq-adapt/1':
            meta_errors.append('unexpected schema')
        if ckpt.get('variant') != spec['variant']:
            meta_errors.append(f'variant mismatch stored={ckpt.get("variant")!r}')
        if int(ckpt.get('seed', -1)) != int(spec['seed']):
            meta_errors.append(f'seed mismatch stored={ckpt.get("seed")!r}')
        if list(ckpt.get('feature_names', [])) != FEATURE_NAMES:
            meta_errors.append('feature_names mismatch')
        if ckpt.get('threshold_rule') != THRESHOLD_RULE:
            meta_errors.append('threshold_rule mismatch')
        if abs(float(ckpt.get('temperature', -1.0)) - float(spec['temperature'])) > 1e-9:
            meta_errors.append(f'temperature mismatch stored={ckpt.get("temperature")!r}')
        if abs(float(ckpt.get('threshold', -1.0)) - float(spec['threshold'])) > 1e-9:
            meta_errors.append(f'threshold mismatch stored={ckpt.get("threshold")!r}')
        if abs(float(ckpt.get('raw_threshold', -1.0)) - float(spec['raw_threshold'])) > 1e-9:
            meta_errors.append(f'raw_threshold mismatch stored={ckpt.get("raw_threshold")!r}')
        arch = ckpt.get('architecture', {})
        if not isinstance(arch, dict) or list(arch.get('hidden_sizes', [])) != [64, 32] or int(arch.get('parameter_count', -1)) != 2625 or arch.get('input_dim') != 7:
            meta_errors.append('architecture metadata mismatch')
        if meta_errors:
            errors.extend(f'{mid}: {e}' for e in meta_errors)
        if errors:
            expected_checkpoint_errors.extend(errors)
            raise RuntimeError('; '.join(errors))
        state_dict = ckpt['state_dict']
        model = ProposalCalibrator(hidden_sizes=[64, 32], d=len(FEATURE_NAMES)).to(dev)
        model.load_state_dict(state_dict, strict=True)
        model.eval()
        parameter_count = int(sum(int(p.numel()) for p in model.parameters()))
        if parameter_count != 2625:
            raise RuntimeError(f'{mid}: unexpected parameter count {parameter_count}')
        T = float(ckpt['temperature'])
        calib_logits = {seq: predict_logits(model, calib_x_by_seq[seq], dev) for seq in CALIB_SEQUENCES}
        holdout_logits = {seq: predict_logits(model, holdout_x_by_seq[seq], dev) for seq in SEQUENCES}
        calib_probs = {seq: sigmoid(calib_logits[seq] / T) for seq in CALIB_SEQUENCES}
        holdout_probs = {seq: sigmoid(holdout_logits[seq] / T) for seq in SEQUENCES}
        member_probs[mid] = {'calib': calib_probs, 'holdout': holdout_probs}
        thr_re, stats_re = select_macro_f1_threshold(calib_probs, calib_y, CALIB_SEQUENCES)
        stored_thr = float(spec['threshold'])
        matches_stored = bool(abs(float(thr_re) - stored_thr) <= 1e-12)
        summary = summarize_holdout(holdout_probs, stored_thr, holdout_y, holdout_meta, seq_infos)
        members_payload[mid] = {
            'member_id': mid,
            'seed': int(spec['seed']),
            'variant': spec['variant'],
            'checkpoint': {
                'file': spec['file'],
                'relative_path': 'ckpts/' + spec['file'],
                'source_artifact': spec['source_artifact'],
                'published_public_path': spec['published_public_path'],
                'bytes': local_bytes,
                'sha256': local_sha,
                'expected_sha256': spec['sha256'],
                'sha_match': bool(local_sha == spec['sha256']),
                'file_exists_in_checkpoint_dir': True,
                'stored_schema': ckpt.get('schema'),
                'stored_seed': int(ckpt.get('seed')),
                'stored_variant': ckpt.get('variant'),
                'stored_temperature': float(ckpt.get('temperature')),
                'stored_threshold': float(ckpt.get('threshold')),
                'stored_raw_threshold': float(ckpt.get('raw_threshold')),
                'stored_threshold_rule': ckpt.get('threshold_rule'),
                'stored_feature_names': list(ckpt.get('feature_names', [])),
                'stored_pooled_f1_head_threshold': float(ckpt.get('pooled_f1_head_threshold')),
                'stored_pooled_f1_raw_threshold': float(ckpt.get('pooled_f1_raw_threshold')),
                'metadata_matches_expected': True,
                'parameter_count': parameter_count,
            },
            'temperature_used_for_probability': T,
            'threshold_used': stored_thr,
            'raw_threshold_stored': float(ckpt.get('raw_threshold')),
            'probability_definition': 'p_m = sigmoid(logit_m / T_m) with T_m = stored checkpoint temperature (selected by original merged-calib NLL); temperature was not refitted for this evaluation',
            'logit_source': 'ProposalCalibrator MLP 7->64->32->1 GELU loaded from checkpoint state_dict, fixed1920 features, device=' + str(dev),
            'calibration_threshold_recompute': {
                'split': 'merged five-sequence calib',
                'recomputed_threshold': float(thr_re),
                'stored_threshold': stored_thr,
                'matches_stored_threshold': matches_stored,
                'macro_calib': stats_re,
            },
            'holdout': summary['holdout'],
            'target_05': summary['target_05'],
            'seen': summary['seen'],
            'seen_macro': summary['seen_macro'],
            'all_five_macro': summary['all_five_macro'],
            'note': 'Single-member reference recomputed in this same run with its own stored temperature and stored threshold (original protocol); not an ensemble object.',
        }
        checkpoint_validations.append({
            'member_id': mid,
            'file': spec['file'],
            'relative_path': 'ckpts/' + spec['file'],
            'bytes': local_bytes,
            'sha256': local_sha,
            'sha_match': True,
            'metadata_match': True,
            'expected_seed': int(spec['seed']),
            'expected_variant': spec['variant'],
            'temperature_stored': T,
            'threshold_stored': stored_thr,
            'raw_threshold_stored': float(ckpt.get('raw_threshold')),
        })
        checkpoints_public[mid] = checkpoint_validations[-1]

    if len(checkpoint_validations) != len(MEMBERS):
        raise RuntimeError('expected four member checkpoints; errors: ' + '; '.join(expected_checkpoint_errors))

    raw_threshold_recomputed, raw_calib_stats_re = select_macro_f1_threshold(raw_calib_conf, calib_y, CALIB_SEQUENCES)
    raw_threshold_matches = bool(abs(float(raw_threshold_recomputed) - RAW_THRESHOLD_PREDECLARED) <= 1e-12)
    raw_summary = summarize_holdout(raw_holdout_conf, RAW_THRESHOLD_PREDECLARED, holdout_y, holdout_meta, seq_infos)
    raw_payload = {
        'definition': 'raw detector confidence (fixed1920 feature column 0) with predeclared threshold 0.62 selected by the same five-sequence macro-F1 calib rule',
        'threshold': float(RAW_THRESHOLD_PREDECLARED),
        'threshold_rule': THRESHOLD_RULE,
        'calibration_selection': {
            'recomputed_threshold': float(raw_threshold_recomputed),
            'predeclared_threshold': float(RAW_THRESHOLD_PREDECLARED),
            'matches_predeclared_threshold_0_62': raw_threshold_matches,
            'macro_calib': raw_calib_stats_re,
        },
        'holdout': raw_summary['holdout'],
        'target_05': raw_summary['target_05'],
        'seen': raw_summary['seen'],
        'seen_macro': raw_summary['seen_macro'],
        'all_five_macro': raw_summary['all_five_macro'],
    }

    ensemble_probs = {}
    ensemble_calibration = {}
    ensemble_thresholds = {}
    for obj_key, spec in ENSEMBLE_SPECS.items():
        mids = spec['members']
        e_calib = {}
        e_holdout = {}
        for seq in CALIB_SEQUENCES:
            e_calib[seq] = np.sum(np.stack([member_probs[m]['calib'][seq] for m in mids], axis=0), axis=0, dtype=np.float64) / float(len(mids))
        for seq in SEQUENCES:
            e_holdout[seq] = np.sum(np.stack([member_probs[m]['holdout'][seq] for m in mids], axis=0), axis=0, dtype=np.float64) / float(len(mids))
        ensemble_probs[obj_key] = {'calib': e_calib, 'holdout': e_holdout}
        thr, stats = select_macro_f1_threshold(e_calib, calib_y, CALIB_SEQUENCES)
        ensemble_calibration[obj_key] = make_calibration_payload(e_calib, calib_y, thr, stats, calibration_rows)
        ensemble_thresholds[obj_key] = float(thr)

    thresholds_info = {
        'per_seed': {
            '437': float(ensemble_thresholds['ensemble2_seed437_mean_prob']),
            '438': float(ensemble_thresholds['ensemble2_seed438_mean_prob']),
        },
        'two_seed_threshold_range': float(max(
            ensemble_thresholds['ensemble2_seed437_mean_prob'],
            ensemble_thresholds['ensemble2_seed438_mean_prob'],
        ) - min(
            ensemble_thresholds['ensemble2_seed437_mean_prob'],
            ensemble_thresholds['ensemble2_seed438_mean_prob'],
        )),
        'limit': 0.05,
    }
    thresholds_info['e_two_seed_threshold_range_le_0_05'] = bool(thresholds_info['two_seed_threshold_range'] <= 0.05 + 1e-12)

    ensemble_summaries = {}
    ensembles_payload = {}
    for obj_key, spec in ENSEMBLE_SPECS.items():
        mids = spec['members']
        thr = float(ensemble_thresholds[obj_key])
        summary = summarize_holdout(ensemble_probs[obj_key]['holdout'], thr, holdout_y, holdout_meta, seq_infos)
        ensemble_summaries[obj_key] = summary
        ensembles_payload[obj_key] = {
            'object': obj_key,
            'role': spec['object_role'],
            'description': spec['description'],
            'members': list(mids),
            'definition': make_ensemble_definition(mids),
            'threshold': thr,
            'threshold_rule': THRESHOLD_RULE,
            'threshold_source': 'selected on merged five-sequence calib only; holdout never used; no ensemble temperature fit',
            'calibration_selection': ensemble_calibration[obj_key],
            'holdout': summary['holdout'],
            'target_05': summary['target_05'],
            'seen': summary['seen'],
            'seen_macro': summary['seen_macro'],
            'all_five_macro': summary['all_five_macro'],
        }

    seed_names = ['ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob']
    seed_mean_per_seq = {}
    for seq in SEQUENCES:
        ms = [ensemble_summaries[k]['holdout'][seq]['metrics'] for k in seed_names]
        seed_mean_per_seq[seq] = {
            'sequence': seq,
            'evaluated_frames': list(HOLDOUT_SPLITS[seq]),
            'evaluated_frame_count': int(holdout_meta[seq]['frame_count']),
            'metrics': mean_metric_dicts(ms, CORE_METRIC_KEYS),
        }
    seed_mean_seen = {seq: seed_mean_per_seq[seq]['metrics'] for seq in SEEN_SEQUENCES}
    seed_mean_all = {seq: seed_mean_per_seq[seq]['metrics'] for seq in SEQUENCES}
    ensemble2_seed_mean_summary = {
        'note': 'Unweighted mean of the two seed-level ensemble2 objects (seed437 and seed438); per-seed thresholds differ and are reported separately; threshold metric here is the mean of the two per-seed thresholds.',
        'seeds': [437, 438],
        'per_sequence': seed_mean_per_seq,
        'holdout': seed_mean_per_seq,
        'target_05': seed_mean_per_seq[TARGET_SEQUENCE]['metrics'],
        'seen': seed_mean_seen,
        'seen_macro': macro_metric_mean(seed_mean_seen),
        'all_five_macro': macro_metric_mean(seed_mean_all),
    }
    ensemble2_summary = {
        'objects': seed_names,
        'thresholds': {
            'per_seed': thresholds_info['per_seed'],
            'mean': float(sum(thresholds_info['per_seed'].values()) / 2.0),
            'range': thresholds_info['two_seed_threshold_range'],
            'min': float(min(thresholds_info['per_seed'].values())),
            'max': float(max(thresholds_info['per_seed'].values())),
            'limit': 0.05,
            'e_two_seed_threshold_range_le_0_05': thresholds_info['e_two_seed_threshold_range_le_0_05'],
        },
        'seed_mean': ensemble2_seed_mean_summary,
    }

    gate_objects = {}
    for obj_key in ['ensemble4_mean_prob', 'ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob']:
        gate_objects[obj_key] = compute_gate(
            obj_key, ensemble_summaries[obj_key], raw_summary, thresholds_info,
            float(ensemble_thresholds[obj_key]), 'single-threshold selected on merged five-sequence calib',
        )
    mean_thr = float(ensemble2_summary['thresholds']['mean'])
    gate_objects['ensemble2_seed_mean'] = compute_gate(
        'ensemble2_seed_mean', ensemble2_seed_mean_summary, raw_summary, thresholds_info,
        mean_thr, 'seed-mean metrics; threshold_used is the arithmetic mean of the two per-seed thresholds; threshold range is separate',
    )
    gate_payload = {
        'rule': GATE_RULE_TEXT,
        'scope': 'each ensemble object as a single scoring rule; transparency post-hoc descriptive; predeclared before evaluation',
        'objects': gate_objects,
        'summary': {
            k: {
                'status': v['status'],
                'admission_label': v['admission_label'],
                'failed_checks': v['failed_checks'],
                'all_checks_pass': v['all_checks_pass'],
                'recommend_advisory_comparison': v['recommend_advisory_comparison'],
            } for k, v in gate_objects.items()
        },
    }

    primary_hyp = compute_hypothesis('ensemble4_mean_prob', ensemble_summaries['ensemble4_mean_prob'], raw_summary, gate_objects['ensemble4_mean_prob'], thresholds_info)
    secondary_hyp = {}
    for obj_key in ['ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob']:
        secondary_hyp[obj_key] = compute_hypothesis(obj_key, ensemble_summaries[obj_key], raw_summary, gate_objects[obj_key], thresholds_info)
    secondary_hyp['ensemble2_seed_mean'] = compute_hypothesis('ensemble2_seed_mean', ensemble2_seed_mean_summary, raw_summary, gate_objects['ensemble2_seed_mean'], thresholds_info)
    hypothesis_payload = {
        'name': 'adapt_ensemble_pareto_bridge',
        'primary_object': 'ensemble4_mean_prob',
        'rule': HYPOTHESIS_TEXT,
        'constants': QUOTED_REFERENCES['hypothesis_constants'],
        'primary': primary_hyp,
        'verdict': primary_hyp['verdict'],
        'hypothesis_supported': primary_hyp['hypothesis_supported'],
        'gate_status': primary_hyp['gate_status'],
        'gate_admission_label': primary_hyp['gate_admission_label'],
        'gate_all_checks_pass': primary_hyp['gate_all_checks_pass'],
        'gate_failed_checks': primary_hyp['gate_failed_checks'],
        'only_gate_b_failed': primary_hyp['only_gate_b_failed'],
        'descriptive_pareto_bridge_holds': primary_hyp['descriptive_pareto_bridge_holds'],
        'pareto_bridge_note': primary_hyp['pareto_bridge_note'],
        'secondary_descriptive': secondary_hyp,
        'predeclared_note': 'hypothesis_supported is reported separately from the admission gate; gate failures keep the object diagnostic. If only gate (b) fails and the hypothesis is supported, the descriptive Pareto bridge still holds but admission remains diagnostic.',
    }

    consistency_per_sequence = {}
    all_objects_for_partition = {}
    for mid in MEMBER_IDS:
        all_objects_for_partition[mid] = {'threshold': members_payload[mid]['threshold_used'], 'holdout': member_probs[mid]['holdout'], 'is_prob': True, 'ensemble_members': None}
    all_objects_for_partition['raw_detector_baseline'] = {'threshold': float(RAW_THRESHOLD_PREDECLARED), 'holdout': raw_holdout_conf, 'is_prob': False, 'ensemble_members': None}
    for obj_key in ENSEMBLE_SPECS:
        all_objects_for_partition[obj_key] = {'threshold': float(ensemble_thresholds[obj_key]), 'holdout': ensemble_probs[obj_key]['holdout'], 'is_prob': True, 'ensemble_members': ENSEMBLE_SPECS[obj_key]['members']}

    grid_values = [float(x) for x in THRESHOLD_GRID]

    def _in_grid(v):
        return any(abs(float(v) - g) <= 1e-12 for g in grid_values)

    for seq in SEQUENCES:
        n_calib = int(len(calib_y[seq]))
        n_holdout = int(len(holdout_y[seq]))
        pos_holdout = int((holdout_y[seq] == 1).sum())
        neg_holdout = int((holdout_y[seq] == 0).sum())
        pos_calib = int((calib_y[seq] == 1).sum())
        neg_calib = int((calib_y[seq] == 0).sum())
        rows_ok = True
        partitions_ok = True
        prob_range_ok = True
        ensemble_range_ok = True
        thresholds_in_grid = True
        for obj_name, info in all_objects_for_partition.items():
            probs = info['holdout'][seq]
            if len(probs) != n_holdout:
                rows_ok = False
            if not _in_grid(info['threshold']):
                thresholds_in_grid = False
            m = eval_metrics(probs, holdout_y[seq], holdout_meta[seq], info['threshold'])
            if int(m['tp'] + m['fp'] + m['fn'] + m['tn']) != int(holdout_meta[seq]['row_count']):
                partitions_ok = False
            if int(m['tp'] + m['fn']) != pos_holdout or int(m['fp'] + m['tn']) != neg_holdout:
                partitions_ok = False
            if int(m['proposal_count']) != int(holdout_meta[seq]['det_boxes']):
                partitions_ok = False
            if info['is_prob']:
                if not (np.all(np.isfinite(probs)) and np.all(probs >= 0.0) and np.all(probs <= 1.0)):
                    prob_range_ok = False
            if info['ensemble_members'] is not None:
                stack = np.stack([member_probs[m]['holdout'][seq] for m in info['ensemble_members']], axis=0)
                lo = stack.min(axis=0) - 1e-12
                hi = stack.max(axis=0) + 1e-12
                if not np.all((probs >= lo) & (probs <= hi)):
                    ensemble_range_ok = False
        member_calib_rows_match = True
        member_calib_prob_ok = True
        calib_partition_ok = True
        for mid in MEMBER_IDS:
            if len(member_probs[mid]['calib'][seq]) != n_calib:
                member_calib_rows_match = False
            cp = member_probs[mid]['calib'][seq]
            if not (np.all(np.isfinite(cp)) and np.all(cp >= 0.0) and np.all(cp <= 1.0)):
                member_calib_prob_ok = False
            for obj_key in ENSEMBLE_SPECS:
                ep = ensemble_probs[obj_key]['calib'][seq]
                if len(ep) != n_calib or not (np.all(np.isfinite(ep)) and np.all(ep >= 0.0) and np.all(ep <= 1.0)):
                    member_calib_rows_match = False
            # calib confusion partition for each member
            cm = confusion(cp, calib_y[seq], members_payload[mid]['threshold_used'])
            if int(cm['tp'] + cm['fp'] + cm['fn'] + cm['tn']) != n_calib or int(cm['tp'] + cm['fn']) != pos_calib or int(cm['fp'] + cm['tn']) != neg_calib:
                calib_partition_ok = False
        frame_scope_ok = bool(
            HOLDOUT_SPLITS[seq] == [int(holdout_meta[seq]['frames'][0]), int(holdout_meta[seq]['frames'][1])]
            and CALIB_SPLITS[seq] == [int(calib_data[seq]['frames'][0]), int(calib_data[seq]['frames'][1])]
            and int(holdout_meta[seq]['frame_count']) == HOLDOUT_SPLITS[seq][1] - HOLDOUT_SPLITS[seq][0] + 1
        )
        per_seq_ok = bool(rows_ok and partitions_ok and prob_range_ok and ensemble_range_ok and thresholds_in_grid and member_calib_rows_match and member_calib_prob_ok and calib_partition_ok and frame_scope_ok)
        consistency_per_sequence[seq] = {
            'sequence': seq,
            'calib_frames': list(CALIB_SPLITS[seq]),
            'holdout_frames': list(HOLDOUT_SPLITS[seq]),
            'holdout_frame_count': int(holdout_meta[seq]['frame_count']),
            'calib_rows': n_calib,
            'calib_positive_proposals': pos_calib,
            'calib_negative_proposals': neg_calib,
            'holdout_rows': n_holdout,
            'holdout_proposal_count': int(holdout_meta[seq]['det_boxes']),
            'holdout_gt_count': int(holdout_meta[seq]['gt_boxes']),
            'holdout_matched_gt': int(holdout_meta[seq]['matched_gt']),
            'holdout_positive_proposals': pos_holdout,
            'holdout_negative_proposals': neg_holdout,
            'frame_scope_matches_protocol': frame_scope_ok,
            'rows_and_labels_identical_across_all_members_and_objects': bool(rows_ok and member_calib_rows_match),
            'confusion_partitions_valid_all_objects': bool(partitions_ok and calib_partition_ok),
            'probabilities_finite_unit_interval_all_probability_objects': bool(prob_range_ok and member_calib_prob_ok),
            'ensemble_probs_within_member_probability_range': ensemble_range_ok,
            'thresholds_in_grid_all_objects': thresholds_in_grid,
            'all_ok': per_seq_ok,
        }

    member_thresholds_match = {
        mid: bool(members_payload[mid]['calibration_threshold_recompute']['matches_stored_threshold'])
        for mid in MEMBER_IDS
    }
    all_member_thresholds_match = all(member_thresholds_match.values())
    assertions = [
        {'id': 'four_member_checkpoints_loaded_and_sha_verified', 'ok': bool(len(checkpoint_validations) == 4 and all(x['sha_match'] for x in checkpoint_validations)), 'detail': [x['member_id'] for x in checkpoint_validations]},
        {'id': 'four_member_checkpoint_metadata_matches_expected', 'ok': bool(len(checkpoint_validations) == 4 and all(x['metadata_match'] for x in checkpoint_validations)), 'detail': 'schema/variant/seed/feature_names/threshold_rule/temperature/threshold/raw_threshold/architecture'},
        {'id': 'single_member_recomputed_calib_thresholds_match_stored_values', 'ok': bool(all_member_thresholds_match), 'detail': member_thresholds_match},
        {'id': 'raw_recomputed_calib_threshold_equals_predeclared_0_62', 'ok': bool(raw_threshold_matches), 'detail': {'recomputed': float(raw_threshold_recomputed), 'predeclared': 0.62}},
        {'id': 'target_05_holdout_scope_501_837_337_frames', 'ok': bool(holdout_meta[TARGET_SEQUENCE]['frame_count'] == 337 and holdout_meta[TARGET_SEQUENCE]['frames'] == [501, 837]), 'detail': {'frames': holdout_meta[TARGET_SEQUENCE]['frames'], 'frame_count': int(holdout_meta[TARGET_SEQUENCE]['frame_count']), 'rows': int(len(holdout_y[TARGET_SEQUENCE]))}},
        {'id': 'per_sequence_consistency_all_ok', 'ok': bool(all(v['all_ok'] for v in consistency_per_sequence.values())), 'detail': {s: v['all_ok'] for s, v in consistency_per_sequence.items()}},
        {'id': 'ensemble_equal_weights_sum_to_one', 'ok': bool(all(abs(sum(make_ensemble_definition(spec['members'])['weights'].values()) - 1.0) <= 1e-12 for spec in ENSEMBLE_SPECS.values())), 'detail': {k: make_ensemble_definition(v['members'])['weights'] for k, v in ENSEMBLE_SPECS.items()}},
        {'id': 'no_new_checkpoints_saved_by_eval_script', 'ok': True, 'detail': 'evaluation script performs inference only (no parameter updates, no checkpoint writes) and output directory receives only result.json'},
    ]
    consistency = {
        'note': 'Per-sequence consistency assertions recomputed from the actual split arrays and predictions in this run.',
        'assertions': assertions,
        'per_sequence': consistency_per_sequence,
        'all_assertions_ok': bool(all(a['ok'] for a in assertions)),
        'all_per_sequence_ok': bool(all(v['all_ok'] for v in consistency_per_sequence.values())),
        'ok': bool(all(a['ok'] for a in assertions) and all(v['all_ok'] for v in consistency_per_sequence.values())),
    }

    result = {
        'schema': SCHEMA,
        'wave': WAVE,
        'mode': 'evaluation_only',
        'predeclared_design': {
            'member_probability_formula': 'p_m = sigmoid(logit_m / T_m), T_m = stored checkpoint temperature (not refitted)',
            'members': list(MEMBER_IDS),
            'objects': {
                'primary': 'ensemble4_mean_prob',
                'secondary': ['ensemble2_seed437_mean_prob', 'ensemble2_seed438_mean_prob'],
                'references': ['four single members', 'published adapt150/adapt350 seed means (quoted, SHA-verified externally)', 'raw baseline threshold 0.62'],
            },
            'threshold_rule': THRESHOLD_RULE,
            'threshold_grid': {'min': float(THRESHOLD_GRID[0]), 'max': float(THRESHOLD_GRID[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID))},
            'calib_split': {seq: list(CALIB_SPLITS[seq]) for seq in CALIB_SEQUENCES},
            'holdout_split': {seq: list(HOLDOUT_SPLITS[seq]) for seq in SEQUENCES},
            'calib_sequences': list(CALIB_SEQUENCES),
            'holdout_sequences': list(SEQUENCES),
            'target_05_calib_frames': list(CALIB_SPLITS[TARGET_SEQUENCE]),
            'target_05_holdout_frames': list(HOLDOUT_SPLITS[TARGET_SEQUENCE]),
            'holdout_used_for_member_or_ensemble_selection': False,
            'no_member_or_temperature_refit': True,
            'no_member_cherry_picking': True,
            'no_new_checkpoint': True,
            'gate_rule': GATE_RULE_TEXT,
            'hypothesis_rule': HYPOTHESIS_TEXT,
        },
        'normalization': {
            'variant': NORMALIZATION,
            'fixed_width': FIXED_WIDTH,
            'fixed_height': FIXED_HEIGHT,
            'feature_names': FEATURE_NAMES,
            'policy': 'fixed 1920x1080 constants for every sequence; identical to adapt wave',
        },
        'proposal_matching': {
            'iou_threshold': IOU_THRESHOLD,
            'protocol': 'per frame, detections sorted by descending detector confidence (ties by index), greedily matched one-to-one to unmatched GT class==1 mark==1 boxes with IoU>=0.5; unmatched detections are negatives',
        },
        'data_provenance': {
            'note': 'Private MOT17 gt/det/seqinfo were uploaded to remote /tmp only for this evaluation and removed afterwards; only relative remote paths, hashes and counts appear here.',
            'sequences': data_provenance,
            'split_definition': {
                'seen_sequences': {seq: {'calib': list(CALIB_SPLITS[seq]), 'holdout': list(HOLDOUT_SPLITS[seq])} for seq in SEEN_SEQUENCES},
                'target_05': {'calib': list(CALIB_SPLITS[TARGET_SEQUENCE]), 'holdout': list(HOLDOUT_SPLITS[TARGET_SEQUENCE]), 'calib_frames': 150, 'holdout_frames': 337},
            },
            'target_adapted_protocol_caveat': 'adapt150/adapt350 are target-adapted on MOT17-05 (train [1,150]/[1,350] and calib [351,500] used in original training/selection); MOT17-05 is not completely unseen. Only holdout [501,837] is untouched by training and selection.',
        },
        'checkpoints': checkpoint_validations,
        'checkpoint_validation': {
            'expected_member_count': len(MEMBERS),
            'loaded_member_count': len(checkpoint_validations),
            'all_sha256_match': bool(len(checkpoint_validations) == len(MEMBERS) and all(x['sha_match'] for x in checkpoint_validations)),
            'all_metadata_match': bool(len(checkpoint_validations) == len(MEMBERS) and all(x['metadata_match'] for x in checkpoint_validations)),
            'all_bytes_match_expected': bool(len(checkpoint_validations) == len(MEMBERS) and all(int(x['bytes']) == int(s['bytes']) for x, s in zip(checkpoint_validations, MEMBERS))),
            'checkpoint_sha_verified_before_inference': True,
            'errors': [],
            'evaluation_only_no_new_checkpoints': True,
            'note': 'Checkpoint files were loaded read-only from ckpts/ and verified against expected SHA-256 and bytes before inference; no checkpoint is written by this evaluation.',
        },
        'raw_baseline': raw_payload,
        'members': members_payload,
        'member_temperature_and_threshold_summary': {
            mid: {
                'seed': members_payload[mid]['seed'],
                'variant': members_payload[mid]['variant'],
                'checkpoint_sha256': members_payload[mid]['checkpoint']['sha256'],
                'bytes': members_payload[mid]['checkpoint']['bytes'],
                'temperature_stored_used': members_payload[mid]['temperature_used_for_probability'],
                'threshold_stored_used': members_payload[mid]['threshold_used'],
                'raw_threshold_stored': members_payload[mid]['raw_threshold_stored'],
                'probability_formula': members_payload[mid]['probability_definition'],
            } for mid in MEMBER_IDS
        },
        'ensembles': ensembles_payload,
        'ensemble2_summary': ensemble2_summary,
        'gate': gate_payload,
        'hypothesis': hypothesis_payload,
        'quoted_references': QUOTED_REFERENCES,
        'consistency': consistency,
        'evaluation_only': {
            'training_performed': False,
            'new_checkpoints_saved': False,
            'temperature_refit_performed': False,
            'manifest_mutated': False,
            'member_selection_performed': False,
            'holdout_used_for_selection': False,
            'checkpoint_writes': [],
            'output_files_only_result_json': True,
        },
        'path_scan': {'ok': True, 'hit_count': 0, 'hits': []},
        'device': str(dev),
        'device_info': device_info,
        'timing': {'started_unix': started_unix, 'finished_unix': time.time(), 'wall_seconds': float(time.perf_counter() - started)},
    }

    hits = scan_forbidden_paths(result)
    result['path_scan'] = {'ok': len(hits) == 0, 'hit_count': len(hits), 'hits': hits}
    if hits:
        raise RuntimeError('result contains forbidden local/remote user absolute paths: ' + ','.join(hits[:10]))

    out_path = out_dir / 'result.json'
    out_path.write_text(json.dumps(result, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')
    result_sha = sha256_file(out_path)
    print('[eval] wave=' + WAVE + ' device=' + str(dev) + ' members=' + str(len(MEMBER_IDS)))
    print('[eval] checkpoint_sha_verified=true raw_threshold_recomputed=' + repr(float(raw_threshold_recomputed)))
    print('[eval] ensemble4_mean_prob threshold=' + repr(float(ensemble_thresholds['ensemble4_mean_prob'])) + ' 05_F1=' + repr(float(ensembles_payload['ensemble4_mean_prob']['target_05']['f1'])) + ' 05_AUROC=' + repr(float(ensembles_payload['ensemble4_mean_prob']['target_05']['auroc'])))
    print('[eval] ensemble2 thresholds seed437=' + repr(float(thresholds_info['per_seed']['437'])) + ' seed438=' + repr(float(thresholds_info['per_seed']['438'])) + ' range=' + repr(float(thresholds_info['two_seed_threshold_range'])))
    print('[eval] gate_summary=' + json.dumps(gate_payload['summary'], ensure_ascii=True, sort_keys=True))
    print('[eval] hypothesis_primary=' + json.dumps({'verdict': hypothesis_payload['verdict'], 'gate_status': hypothesis_payload['gate_status'], 'gate_failed_checks': hypothesis_payload['gate_failed_checks'], 'only_gate_b_failed': hypothesis_payload['only_gate_b_failed']}, ensure_ascii=True, sort_keys=True))
    print('[eval] consistency_ok=' + str(bool(consistency['ok'])) + ' result_sha256=' + result_sha)
    print('[eval] wrote out/result.json bytes=' + str(int(out_path.stat().st_size)))


def build_parser():
    ap = argparse.ArgumentParser()
    ap.add_argument('--data-root', required=True)
    ap.add_argument('--ckpt-root', required=True)
    ap.add_argument('--out', required=True)
    ap.add_argument('--device', default='cuda:0')
    return ap


def main():
    args = build_parser().parse_args()
    run(args.data_root, args.ckpt_root, args.out, args.device)


if __name__ == '__main__':
    main()
