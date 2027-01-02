from __future__ import annotations

import argparse
import configparser
import csv
import hashlib
import json
import math
import random
import time
from collections import defaultdict
from pathlib import Path

import numpy as np
import torch
from torch import nn

SCHEMA = 'hyperreactor.mot17.proposal-calibration-multisequence/1'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
IOU_THRESHOLD = 0.5
FIXED_WIDTH = 1920.0
FIXED_HEIGHT = 1080.0
VARIANT_NAMES = ['native', 'fixed1920']
SEQUENCES = [
    'MOT17-02-FRCNN',
    'MOT17-04-FRCNN',
    'MOT17-09-FRCNN',
    'MOT17-10-FRCNN',
    'MOT17-05-FRCNN',
]
TRAIN_SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
CALIB_SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
TEST_SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN', 'MOT17-05-FRCNN']
SEEN_HOLDOUT_SEQUENCES = ['MOT17-02-FRCNN', 'MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
UNSEEN_SEQUENCES = ['MOT17-05-FRCNN']
EXPECTED_SEQINFO = {
    'MOT17-02-FRCNN': {'frame_count': 600, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-04-FRCNN': {'frame_count': 1050, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-05-FRCNN': {'frame_count': 837, 'imWidth': 640, 'imHeight': 480},
    'MOT17-09-FRCNN': {'frame_count': 525, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-10-FRCNN': {'frame_count': 654, 'imWidth': 1920, 'imHeight': 1080},
}
DEFAULT_SPLITS = {
    'MOT17-02-FRCNN': {'train': [1, 300], 'calib': [301, 400], 'holdout': [401, 600]},
    'MOT17-04-FRCNN': {'train': [1, 700], 'calib': [701, 900], 'holdout': [901, 1050]},
    'MOT17-05-FRCNN': {'train': None, 'calib': None, 'holdout': [1, 837]},
    'MOT17-09-FRCNN': {'train': [1, 350], 'calib': [351, 450], 'holdout': [451, 525]},
    'MOT17-10-FRCNN': {'train': [1, 400], 'calib': [401, 500], 'holdout': [501, 654]},
}
TEMPERATURE_GRID = np.round(np.linspace(0.5, 3.0, 101), 4)
THRESHOLD_GRID = np.round(np.arange(0.05, 1.0 + 0.005, 0.01), 4)
CORE_METRIC_KEYS = [
    'precision', 'recall', 'f1', 'accuracy', 'auroc',
    'tp', 'fp', 'fn', 'tn', 'threshold',
    'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall',
]
CONTRACT = {
    'execution_authorized': False,
    'effect_invoked': False,
    'effect_free': True,
    'receipt_order_strict': True,
    'statuses': ['suggestion', 'defer', 'abstain'],
    'advisory_only': True,
}
TRANSFER_AGG_SHA = '70069c56a280a7d35ed02c77e0dd5af66d6d4265e41152a69dd92198ffe1bb4a'
TRANSFER_EVIDENCE_SHA = '0a4d3d660ad2bf3c9df493dbebc9d12b62614d5e37930f1bb9593d39a63a0034'
CALIB_AGG_SHA = '443bfd9f0072354fa1d69d2d8862a6b558d88b8fedfff7e59845bca671fce60b'
CALIB_EVIDENCE_SHA = 'ab3938f8bca2c9470cf2c583161d8d66e71f9ee77f348e550d464411488acba4'

QUOTED_REFERENCES = {
    'quoted': True,
    'status': 'quoted_from_existing_artifacts_not_recomputed_in_this_wave',
    'note': 'Existing 02-only proposal-calibration results (seeds 421/422, fixed 1920x1080 normalization, existing MLP) are quoted for comparison only. They were not recomputed and no target/test frame was used to select their temperature or thresholds.',
    'existing_02_only_transfer': {
        'quoted': True,
        'scope': 'MOT17-04/05/09/10-FRCNN full sequences, transfer of 02-only heads (PR #1214), seed mean over 421/422; temperature/threshold transferred from 02 calib without target reselection',
        'source_artifact': {
            'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-TRANSFER-WAVE-20270102/aggregate.json',
            'sha256': TRANSFER_AGG_SHA,
            'keys': ['config.baseline_transfer', 'key_metrics.sequences', 'key_metrics.all_sequences', 'key_metrics.same_resolution_1920x1080'],
        },
        'public_evidence': {
            'path': 'research/duplex/hyperreactor/evidence/mot17-proposal-calibration-transfer-20270102.json',
            'sha256': TRANSFER_EVIDENCE_SHA,
        },
        'transferred_selection': {'temperature': {'421': 1.575, '422': 1.825}, 'head_threshold': {'421': 0.26, '422': 0.29}, 'raw_threshold': 0.19, 'source': 'MOT17-02-FRCNN calib (prior wave)'},
        'per_sequence_seed_mean': {
            'MOT17-04-FRCNN': {
                'head': {'precision': 0.9682758274723966, 'recall': 0.9739551901025951, 'f1': 0.9710994727341875, 'accuracy': 0.9459093149334648, 'auroc': 0.8956780006455605},
                'raw_detector_baseline': {'precision': 0.9343760019950835, 'recall': 0.9892501508750754, 'f1': 0.9610303951924664, 'accuracy': 0.9251214532141097, 'auroc': 0.46881922409744203},
                'head_threshold': 0.275, 'raw_threshold': 0.19,
            },
            'MOT17-05-FRCNN': {
                'head': {'precision': 0.9644785262051153, 'recall': 0.8198429886302112, 'f1': 0.885949797175634, 'accuracy': 0.7980769230769231, 'auroc': 0.524282093109922},
                'raw_detector_baseline': {'precision': 0.9747007616974973, 'recall': 0.9699512723335139, 'f1': 0.9723202170963365, 'accuracy': 0.946985446985447, 'auroc': 0.9437337838122895},
                'head_threshold': 0.275, 'raw_threshold': 0.19,
            },
            'MOT17-09-FRCNN': {
                'head': {'precision': 0.9921285667431945, 'recall': 1.0, 'f1': 0.9960487323016134, 'accuracy': 0.9921285667431945, 'auroc': 0.5344903581267217},
                'raw_detector_baseline': {'precision': 0.9946613279946613, 'recall': 0.9854545454545455, 'f1': 0.9900365327133843, 'accuracy': 0.9803214168579862, 'auroc': 0.9667768595041323},
                'head_threshold': 0.275, 'raw_threshold': 0.19,
            },
            'MOT17-10-FRCNN': {
                'head': {'precision': 0.8375031793534351, 'recall': 0.9131276623208984, 'f1': 0.8736812576655746, 'accuracy': 0.7891454489227915, 'auroc': 0.7768998703760785},
                'raw_detector_baseline': {'precision': 0.822528537583459, 'recall': 0.9859300374338453, 'f1': 0.8968472964245876, 'accuracy': 0.8188846510669003, 'auroc': 0.7894979388462058},
                'head_threshold': 0.275, 'raw_threshold': 0.19,
            },
        },
        'aggregation_seed_mean': {
            'same_resolution_1920x1080': {
                'head': {
                    'macro': {'precision': 0.9326358578563421, 'recall': 0.9623609508078312, 'f1': 0.9469431542337918, 'accuracy': 0.909061110199817, 'auroc': 0.7356894097161202},
                    'pooled': {'precision': 0.9412367016898138, 'recall': 0.9634293530737046, 'f1': 0.952199232583268, 'accuracy': 0.9123821557002625, 'auroc': 0.8697252874213874, 'threshold': 0.275},
                },
                'raw_detector_baseline': {
                    'macro': {'precision': 0.9171886225244013, 'recall': 0.986878244587822, 'f1': 0.9493047414434793, 'accuracy': 0.9081091737129987, 'auroc': 0.7416980074825933},
                    'pooled': {'precision': 0.913114591593973, 'recall': 0.9882523334406179, 'f1': 0.9491988252872378, 'accuracy': 0.904169501409272, 'auroc': 0.6459880814316912, 'threshold': 0.19},
                },
            },
            'all_sequences': {
                'head': {
                    'macro': {'precision': 0.9405965249435353, 'recall': 0.9267314602634262, 'f1': 0.9316948149692524, 'accuracy': 0.8813150634190935, 'auroc': 0.6828375805645707},
                    'pooled': {'precision': 0.9430027084957808, 'recall': 0.9504856264336962, 'f1': 0.9467176329311218, 'accuracy': 0.902608657008266, 'auroc': 0.8494164804775597, 'threshold': 0.275},
                },
                'raw_detector_baseline': {
                    'macro': {'precision': 0.9315666573176753, 'recall': 0.982646501524245, 'f1': 0.9550586103566937, 'accuracy': 0.9178282420311108, 'auroc': 0.7922069515650174},
                    'pooled': {'precision': 0.9182565640047242, 'recall': 0.9866025672311972, 'f1': 0.9512034444627439, 'accuracy': 0.9078304150742156, 'auroc': 0.6512623714802973, 'threshold': 0.19},
                },
            },
        },
    },
    'existing_02_only_same_sequence_holdout': {
        'quoted': True,
        'scope': 'MOT17-02-FRCNN frames 401-600 temporal holdout from the original 02-only wave, seed mean over 421/422',
        'source_artifact': {'path': 'artifacts/MOT17-PROPOSAL-CALIBRATION-WAVE-20270102/aggregate.json', 'sha256': CALIB_AGG_SHA, 'keys': ['mean_metrics', 'mean_raw_detector_baseline']},
        'public_evidence_note': 'Values match the published 02-only evidence summary; the local aggregate artifact hash above is the authoritative quoted source (public evidence copies exist with differing container bytes but identical values).',
        'head': {'precision': 0.9446697826810015, 'recall': 0.9848552338530068, 'f1': 0.9643439460711298, 'accuracy': 0.9384875846501128, 'auroc': 0.933947378354913},
        'raw_detector_baseline': {'precision': 0.8617439120188531, 'recall': 0.97728285077951, 'f1': 0.9158839490711752, 'accuracy': 0.8483822422874342, 'auroc': 0.6050534682938141},
    },
}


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


def sha256_file(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def read_seqinfo(path):
    cp = configparser.ConfigParser()
    if not cp.read(str(path), encoding='utf-8'):
        raise RuntimeError('failed to read seqinfo: ' + str(path))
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
    '''Confidence-greedy per-frame matching; each GT is matched at most once.

    Detections are visited in descending confidence order; each detection is
    assigned to the unmatched GT with the highest IoU if that IoU reaches the
    threshold. Duplicate and unmatched detections receive label 0 (FP label).
    '''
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


def build_features(rows, variant, im_width, im_height):
    if not rows:
        return np.zeros((0, len(FEATURE_NAMES)), dtype=np.float32)
    arr = np.asarray(rows, dtype=np.float64)
    x = arr[:, 0]
    y = arr[:, 1]
    w = arr[:, 2]
    h = arr[:, 3]
    conf = arr[:, 4]
    if variant == 'native':
        width = float(im_width)
        height = float(im_height)
    elif variant == 'fixed1920':
        width = FIXED_WIDTH
        height = FIXED_HEIGHT
    else:
        raise ValueError('unknown normalization variant: ' + repr(variant))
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


def normalization_description(variant, seq_infos):
    if variant == 'native':
        return {
            'variant': 'native',
            'policy': 'per-sequence native resolution from its own seqinfo.ini imWidth/imHeight',
            'formula': {
                'x_norm': 'x/imWidth', 'y_norm': 'y/imHeight',
                'w_norm': 'w/imWidth', 'h_norm': 'h/imHeight',
                'area_norm': '(w/imWidth)*(h/imHeight)', 'aspect': 'w/h',
            },
            'fixed_width': None,
            'fixed_height': None,
            'per_sequence_width_height': {
                seq: {'imWidth': int(seq_infos[seq]['imWidth']), 'imHeight': int(seq_infos[seq]['imHeight'])}
                for seq in SEQUENCES
            },
            'note': 'MOT17-02/04/09/10 are 1920x1080; MOT17-05 (held out) is 640x480 and is normalized with its native 640x480 dimensions.',
        }
    return {
        'variant': 'fixed1920',
        'policy': 'fixed 1920x1080 constants for every sequence',
        'formula': {
            'x_norm': 'x/1920', 'y_norm': 'y/1080',
            'w_norm': 'w/1920', 'h_norm': 'h/1080',
            'area_norm': '(w*h)/(1920*1080)', 'aspect': 'w/h',
        },
        'fixed_width': FIXED_WIDTH,
        'fixed_height': FIXED_HEIGHT,
        'per_sequence_width_height': None,
        'note': 'Matches the published 02-only training normalization; MOT17-05 geometry features are resolution-shifted.',
    }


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


def core_metrics(metrics):
    return {k: metrics[k] for k in CORE_METRIC_KEYS if k in metrics}


def mean_float_dicts(dicts, keys):
    if not dicts:
        raise RuntimeError('mean_float_dicts received no dicts')
    out = {}
    for key in keys:
        out[key] = float(sum(float(d[key]) for d in dicts) / len(dicts))
    return out


def metric_delta(left, right, keys):
    return {k: float(left[k]) - float(right[k]) for k in keys if k in left and k in right}


def pooled_eval(probs_list, y_list, metas, threshold):
    if not probs_list:
        raise RuntimeError('no data for pooled evaluation')
    probs = np.concatenate(probs_list)
    y = np.concatenate(y_list)
    det_boxes = int(sum(int(m['det_boxes']) for m in metas))
    gt_boxes = int(sum(int(m['gt_boxes']) for m in metas))
    matched_gt = int(sum(int(m['matched_gt']) for m in metas))
    meta = {
        'det_boxes': det_boxes,
        'gt_boxes': gt_boxes,
        'matched_gt': matched_gt,
        'frame_gt_recall': float(matched_gt / gt_boxes) if gt_boxes else 0.0,
    }
    return eval_metrics(probs, y, meta, threshold)


def set_seed(seed):
    random.seed(seed)
    np.random.seed(seed)
    torch.manual_seed(seed)
    if torch.cuda.is_available():
        torch.cuda.manual_seed_all(seed)


def train_variant(Xtr, ytr, seed, epochs, batch_size, dev):
    # Paired seeding: reset RNG to the same seed before each variant so that both
    # normalization variants share initialization and shuffle streams as a control.
    set_seed(int(seed))
    model = ProposalCalibrator(len(FEATURE_NAMES)).to(dev)
    pos = int((ytr == 1).sum())
    neg = int(len(ytr) - pos)
    if pos == 0 or neg == 0:
        raise RuntimeError('train split lacks positive or negative proposals')
    pos_weight = float(neg / max(1, pos))
    tx = torch.from_numpy(np.ascontiguousarray(Xtr)).to(dev)
    ty = torch.from_numpy(np.ascontiguousarray(ytr)).float().to(dev)
    optimizer = torch.optim.AdamW(model.parameters(), lr=0.01, weight_decay=1e-4)
    pos_weight_t = torch.tensor(pos_weight, dtype=torch.float32, device=dev)
    epoch_losses = []
    for _epoch in range(int(epochs)):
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
    return model, {
        'positive_weight': float(pos_weight),
        'train_positive_proposals': int(pos),
        'train_negative_proposals': int(neg),
        'train_loss_first_epoch': float(epoch_losses[0]),
        'train_loss_final_epoch': float(epoch_losses[-1]),
    }


def predict_logits(model, X, dev, batch_size=8192):
    parts = []
    with torch.inference_mode():
        for start in range(0, len(X), batch_size):
            xb = torch.from_numpy(np.ascontiguousarray(X[start:start + batch_size])).to(dev)
            parts.append(model(xb).detach().cpu().numpy().astype(np.float64))
    if not parts:
        return np.zeros((0,), dtype=np.float64)
    return np.concatenate(parts)


def measure_latency_ms(model, dev):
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
    return {
        'p50': p50, 'p95': p95, 'p99': p99,
        'samples': 300, 'warmup': 50, 'batch_size': 1,
        'includes_cuda_sync': dev.type == 'cuda',
    }


def load_split_config(path, seq_infos):
    if path is None:
        raw = json.loads(json.dumps(DEFAULT_SPLITS))
    else:
        raw = json.loads(Path(path).read_text(encoding='utf-8'))
        if isinstance(raw, dict) and isinstance(raw.get('per_sequence'), dict):
            raw = raw['per_sequence']
    cfg = {}
    for seq in SEQUENCES:
        entry = raw.get(seq)
        if not isinstance(entry, dict):
            raise ValueError('split config missing sequence: ' + seq)
        total = int(seq_infos[seq]['seqLength'])
        parsed = {}
        for key in ('train', 'calib', 'holdout'):
            rng = entry.get(key)
            if rng is None:
                parsed[key] = None
                continue
            if not (isinstance(rng, (list, tuple)) and len(rng) == 2):
                raise ValueError(f'split config {seq}/{key} must be [start, end] or null')
            a = int(rng[0])
            b = int(rng[1])
            if not (1 <= a <= b <= total):
                raise ValueError(f'split config {seq}/{key} out of range 1..{total}: {rng!r}')
            parsed[key] = [a, b]
        active = [(k, v) for k, v in parsed.items() if v is not None]
        for i in range(len(active)):
            for j in range(i + 1, len(active)):
                k1, (a1, b1) = active[i]
                k2, (a2, b2) = active[j]
                if not (b1 < a2 or b2 < a1):
                    raise ValueError(f'split ranges overlap for {seq}: {k1}={active[i][1]} {k2}={active[j][1]}')
        cfg[seq] = parsed
    if cfg['MOT17-05-FRCNN']['train'] is not None or cfg['MOT17-05-FRCNN']['calib'] is not None:
        raise ValueError('MOT17-05-FRCNN must be completely held out (no train/calib frames)')
    if not any(cfg[s]['train'] for s in SEQUENCES):
        raise ValueError('split config has no train ranges')
    if not any(cfg[s]['calib'] for s in SEQUENCES):
        raise ValueError('split config has no calib ranges')
    for seq in TEST_SEQUENCES:
        if cfg[seq]['holdout'] is None:
            raise ValueError('split config must define a holdout range for ' + seq)
    return cfg


def deterministic_view(payload):
    view = json.loads(json.dumps(payload))
    for key in ('timing', 'device', 'device_info', 'determinism'):
        view.pop(key, None)
    return view


def deterministic_digest(payload):
    canonical = json.dumps(deterministic_view(payload), sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    return hashlib.sha256(canonical.encode('utf-8')).hexdigest()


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
                raise FileNotFoundError('missing ' + str(seq_dir / filename))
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
            'files': {'gt.txt': seq + '/gt.txt', 'det.txt': seq + '/det.txt', 'seqinfo.ini': seq + '/seqinfo.ini'},
            'gt_sha256': sha256_file(seq_dir / 'gt.txt'),
            'det_sha256': sha256_file(seq_dir / 'det.txt'),
            'seqinfo_sha256': sha256_file(seq_dir / 'seqinfo.ini'),
        }
    return seq_infos, gts, dets, provenance


def run(data_root, out_dir, seed, device, epochs, batch_size, split_config_path):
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

    seq_infos, gts, dets, provenance = load_sequences(data_root)
    split_cfg = load_split_config(split_config_path, seq_infos)

    # Build per-sequence split rows/labels/metadata once; matching is shared across variants.
    data = {seq: {} for seq in SEQUENCES}
    for seq in SEQUENCES:
        for split_key in ('train', 'calib', 'holdout'):
            rng = split_cfg[seq][split_key]
            if rng is None:
                data[seq][split_key] = None
                continue
            rows, meta = build_split_rows(dets[seq], gts[seq], rng[0], rng[1], IOU_THRESHOLD)
            data[seq][split_key] = {'rows': rows, 'y': labels_from_rows(rows), 'meta': meta, 'frames': [int(rng[0]), int(rng[1])]}

    def merged_split(split_key, seq_names):
        rows = []
        ys = []
        metas = {}
        per_seq = {}
        for seq in seq_names:
            if data[seq][split_key] is None:
                raise RuntimeError(f'{seq} has no {split_key} split configured')
            entry = data[seq][split_key]
            rows.extend(entry['rows'])
            ys.append(entry['y'])
            metas[seq] = entry['meta']
            per_seq[seq] = {
                'frames': entry['meta']['frames'],
                'frame_count': entry['meta']['frame_count'],
                'proposal_count': entry['meta']['det_boxes'],
                'gt_count': entry['meta']['gt_boxes'],
                'matched_gt': entry['meta']['matched_gt'],
                'matched_proposals': entry['meta']['matched_proposals'],
                'unmatched_proposals': entry['meta']['unmatched_proposals'],
                'frame_gt_recall': entry['meta']['frame_gt_recall'],
                'positive_proposals': int((entry['y'] == 1).sum()),
                'negative_proposals': int((entry['y'] == 0).sum()),
            }
        y_all = np.concatenate(ys) if ys else np.zeros((0,), dtype=np.int64)
        return rows, y_all, metas, per_seq

    train_rows, y_train, train_metas, train_per_seq = merged_split('train', TRAIN_SEQUENCES)
    calib_rows, y_calib, calib_metas, calib_per_seq = merged_split('calib', CALIB_SEQUENCES)
    if len(train_rows) == 0:
        raise RuntimeError('merged train split has no proposals')
    if len(calib_rows) == 0:
        raise RuntimeError('merged calib split has no proposals')
    if int((y_train == 1).sum()) == 0 or int((y_train == 0).sum()) == 0:
        raise RuntimeError('merged train split lacks positive or negative proposals')
    if int((y_calib == 1).sum()) == 0 or int((y_calib == 0).sum()) == 0:
        raise RuntimeError('merged calib split lacks positive or negative proposals')

    test_meta = {seq: data[seq]['holdout']['meta'] for seq in TEST_SEQUENCES}
    for seq in TEST_SEQUENCES:
        if len(data[seq]['holdout']['rows']) == 0:
            raise RuntimeError(f'test sequence {seq} holdout has no proposals')

    variants_payload = {}
    checkpoint_meta = {}
    timing_variants = {}
    group_specs = {
        'seen_seq_holdouts': SEEN_HOLDOUT_SEQUENCES,
        'unseen_05': UNSEEN_SEQUENCES,
        'all': TEST_SEQUENCES,
        'prior_transfer_scope_04_05_09_10': ['MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN'],
        'prior_same_resolution_04_09_10': ['MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN'],
    }

    for variant in VARIANT_NAMES:
        variant_started = time.perf_counter()
        norm_desc = normalization_description(variant, seq_infos)
        X_train = np.concatenate([
            build_features(data[seq]['train']['rows'], variant, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
            for seq in TRAIN_SEQUENCES
        ])
        if len(X_train) != len(y_train):
            raise RuntimeError('train feature/label length mismatch')
        X_calib_parts = {
            seq: build_features(data[seq]['calib']['rows'], variant, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
            for seq in CALIB_SEQUENCES
        }
        X_calib = np.concatenate([X_calib_parts[seq] for seq in CALIB_SEQUENCES])
        if len(X_calib) != len(y_calib):
            raise RuntimeError('calib feature/label length mismatch')

        train_started = time.perf_counter()
        model, train_info = train_variant(X_train, y_train, seed, epochs, batch_size, dev)
        train_seconds = float(time.perf_counter() - train_started)

        calib_logits = predict_logits(model, X_calib, dev)
        temperature, calib_nll = select_temperature(calib_logits, y_calib)
        calib_probs = sigmoid(calib_logits / float(temperature))
        head_threshold, head_calib_stats = select_f1_threshold(calib_probs, y_calib)
        raw_calib_conf = X_calib[:, 0].astype(np.float64)
        raw_threshold, raw_calib_stats = select_f1_threshold(raw_calib_conf, y_calib)

        calibration_selection = {
            'note': 'Temperature, head threshold and raw detector threshold were each selected only on the merged calib split (MOT17-02 301-400, MOT17-04 701-900, MOT17-09 351-450, MOT17-10 401-500). Holdout/test frames (including all of MOT17-05) were never used for selection.',
            'calib_sequences': list(CALIB_SEQUENCES),
            'calib_split': {seq: split_cfg[seq]['calib'] for seq in CALIB_SEQUENCES},
            'calib_rows': int(len(y_calib)),
            'calib_positive_proposals': int((y_calib == 1).sum()),
            'calib_negative_proposals': int((y_calib == 0).sum()),
            'temperature': {
                'split': 'calib',
                'criterion': 'minimum NLL of sigmoid(logits / temperature) on merged calib; ties -> closer to 1.0',
                'grid': {'min': float(TEMPERATURE_GRID[0]), 'max': float(TEMPERATURE_GRID[-1]), 'points': int(len(TEMPERATURE_GRID)), 'spacing': 'uniform linspace'}, 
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
                'criterion': 'maximum F1 on grid using raw detector confidence; ties -> higher precision, then higher recall, then lower threshold',
                'grid': {'min': float(THRESHOLD_GRID[0]), 'max': float(THRESHOLD_GRID[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID))},
                'selected': float(raw_threshold),
                'calib': {k: raw_calib_stats[k] for k in ('precision', 'recall', 'f1', 'accuracy', 'tp', 'fp', 'fn', 'tn')},
            },
            'holdout_used_for_selection': False,
        }

        eval_started = time.perf_counter()
        per_sequence = {}
        seq_cache = {}
        for seq in TEST_SEQUENCES:
            rows = data[seq]['holdout']['rows']
            y = data[seq]['holdout']['y']
            meta = data[seq]['holdout']['meta']
            X = build_features(rows, variant, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
            logits = predict_logits(model, X, dev)
            probs = sigmoid(logits / float(temperature))
            raw_conf = X[:, 0].astype(np.float64)
            head_metrics = eval_metrics(probs, y, meta, head_threshold)
            raw_metrics = eval_metrics(raw_conf, y, meta, raw_threshold)
            head_auroc_indep = float(auroc(y, logits))
            raw_auroc_indep = float(auroc(y, raw_conf))
            info = seq_infos[seq]
            per_sequence[seq] = {
                'sequence': seq,
                'source': 'private MOT17 ' + seq + ' gt.txt, det.txt, seqinfo.ini',
                'imWidth': int(info['imWidth']),
                'imHeight': int(info['imHeight']),
                'frameRate': int(info['frameRate']),
                'frame_count': int(info['seqLength']),
                'evaluated_frames': [int(data[seq]['holdout']['frames'][0]), int(data[seq]['holdout']['frames'][1])],
                'resolution_differs_from_fixed1920': bool((info['imWidth'], info['imHeight']) != (int(FIXED_WIDTH), int(FIXED_HEIGHT))),
                'normalization_variant': variant,
                'proposal_count': int(meta['det_boxes']),
                'gt_count': int(meta['gt_boxes']),
                'matched_gt': int(meta['matched_gt']),
                'frame_gt_recall': float(meta['frame_gt_recall']),
                'positive_proposals': int((y == 1).sum()),
                'negative_proposals': int((y == 0).sum()),
                'head': head_metrics,
                'head_auroc_threshold_independent': head_auroc_indep,
                'raw_detector_baseline': raw_metrics,
                'raw_auroc_threshold_independent': raw_auroc_indep,
                'delta_head_minus_raw': metric_delta(core_metrics(head_metrics), core_metrics(raw_metrics), CORE_METRIC_KEYS),
            }
            seq_cache[seq] = {'y': y, 'meta': meta, 'probs': probs, 'raw_conf': raw_conf, 'logits': logits}

        aggregation = {}
        for group_name, names in group_specs.items():
            ys = [seq_cache[s]['y'] for s in names]
            metas_group = [seq_cache[s]['meta'] for s in names]
            pooled_head = pooled_eval([seq_cache[s]['probs'] for s in names], ys, metas_group, head_threshold)
            pooled_raw = pooled_eval([seq_cache[s]['raw_conf'] for s in names], ys, metas_group, raw_threshold)
            macro_head = mean_float_dicts([core_metrics(per_sequence[s]['head']) for s in names], CORE_METRIC_KEYS)
            macro_raw = mean_float_dicts([core_metrics(per_sequence[s]['raw_detector_baseline']) for s in names], CORE_METRIC_KEYS)
            aggregation[group_name] = {
                'sequences': list(names),
                'sequence_count': len(names),
                'pooled': {
                    'head': pooled_head,
                    'raw_detector_baseline': pooled_raw,
                    'delta_head_minus_raw': metric_delta(core_metrics(pooled_head), core_metrics(pooled_raw), CORE_METRIC_KEYS),
                },
                'macro': {
                    'head': macro_head,
                    'raw_detector_baseline': macro_raw,
                    'delta_head_minus_raw': metric_delta(core_metrics(macro_head), core_metrics(macro_raw), CORE_METRIC_KEYS),
                },
                'head_auroc_threshold_independent': {
                    'pooled': float(pooled_head['auroc']),
                    'macro': float(macro_head['auroc']),
                    'definition': 'AUROC computed from scores over all group proposals (pooled) or unweighted mean of per-sequence AUROCs (macro); independent of decision threshold and temperature.',
                },
            }
        eval_seconds = float(time.perf_counter() - eval_started)
        latency = measure_latency_ms(model, dev)

        out_dir = Path(out_dir)
        out_dir.mkdir(parents=True, exist_ok=True)
        ckpt_path = out_dir / ('result_' + variant + '.pt')
        state_dict = {k: v.detach().cpu() for k, v in model.state_dict().items()}
        torch.save({
            'schema': SCHEMA,
            'variant': variant,
            'state_dict': state_dict,
            'temperature': float(temperature),
            'threshold': float(head_threshold),
            'raw_threshold': float(raw_threshold),
            'seed': int(seed),
            'feature_names': FEATURE_NAMES,
            'normalization': norm_desc,
        }, ckpt_path)
        ckpt_bytes = int(ckpt_path.stat().st_size)
        ckpt_sha = sha256_file(ckpt_path)
        checkpoint_meta[variant] = {
            'file': ckpt_path.name,
            'bytes': ckpt_bytes,
            'sha256': ckpt_sha,
            'schema': SCHEMA,
            'seed': int(seed),
            'temperature': float(temperature),
            'threshold': float(head_threshold),
            'raw_threshold': float(raw_threshold),
            'feature_names': FEATURE_NAMES,
            'normalization': norm_desc,
        }
        timing_variants[variant] = {
            'train_seconds': train_seconds,
            'eval_seconds': eval_seconds,
            'latency_ms_head_only': latency,
        }
        variants_payload[variant] = {
            'variant': variant,
            'normalization': norm_desc,
            'checkpoint': checkpoint_meta[variant],
            'training': {
                'loss': 'weighted_bce',
                'positive_weight': train_info['positive_weight'],
                'train_positive_proposals': train_info['train_positive_proposals'],
                'train_negative_proposals': train_info['train_negative_proposals'],
                'train_loss_first_epoch': train_info['train_loss_first_epoch'],
                'train_loss_final_epoch': train_info['train_loss_final_epoch'],
                'temperature': float(temperature),
                'threshold': float(head_threshold),
                'raw_threshold': float(raw_threshold),
                'epochs': int(epochs),
                'batch_size': int(batch_size),
                'seed': int(seed),
                'optimizer': 'AdamW(lr=0.01, weight_decay=0.0001)',
                'feature_names': FEATURE_NAMES,
                'train_sequences': list(TRAIN_SEQUENCES),
                'calib_sequences': list(CALIB_SEQUENCES),
                'temperature_selection_split': 'merged calib',
                'threshold_selection_split': 'merged calib',
                'raw_threshold_selection_split': 'merged calib',
            },
            'calibration_selection': calibration_selection,
            'temperature': float(temperature),
            'threshold': float(head_threshold),
            'raw_threshold': float(raw_threshold),
            'metrics': {
                'per_sequence': per_sequence,
                'aggregation': aggregation,
            },
        }

    wall_seconds_total = float(time.perf_counter() - started)
    finished_unix = time.time()

    splits_payload = {
        'protocol': 'Per-sequence temporal frame splits; configurable via --split-config JSON. MOT17-05-FRCNN is completely held out (no train or calib frames).',
        'train_sequences': list(TRAIN_SEQUENCES),
        'calib_sequences': list(CALIB_SEQUENCES),
        'test_sequences': list(TEST_SEQUENCES),
        'seen_sequence_holdout_group': list(SEEN_HOLDOUT_SEQUENCES),
        'unseen_sequence_group': list(UNSEEN_SEQUENCES),
        'excluded_from_train_calib': ['MOT17-05-FRCNN'],
        'per_sequence': {
            seq: {
                'train': split_cfg[seq]['train'],
                'calib': split_cfg[seq]['calib'],
                'holdout': split_cfg[seq]['holdout'],
                'imWidth': int(seq_infos[seq]['imWidth']),
                'imHeight': int(seq_infos[seq]['imHeight']),
                'seqLength': int(seq_infos[seq]['seqLength']),
                'frameRate': int(seq_infos[seq]['frameRate']),
                'excluded_from_train_calib': bool(split_cfg[seq]['train'] is None and split_cfg[seq]['calib'] is None),
                'split_config_source': 'default' if split_config_path is None else 'override',
            } for seq in SEQUENCES
        },
        'train': {'merged': {'rows': int(len(y_train)), 'positive_proposals': int((y_train == 1).sum()), 'negative_proposals': int((y_train == 0).sum())}, 'per_sequence': train_per_seq},
        'calib': {'merged': {'rows': int(len(y_calib)), 'positive_proposals': int((y_calib == 1).sum()), 'negative_proposals': int((y_calib == 0).sum())}, 'per_sequence': calib_per_seq},
        'holdout_test': {'sequences': list(TEST_SEQUENCES), 'frames_total': int(sum(test_meta[s]['frame_count'] for s in TEST_SEQUENCES)), 'proposals_total': int(sum(test_meta[s]['det_boxes'] for s in TEST_SEQUENCES)), 'gt_total': int(sum(test_meta[s]['gt_boxes'] for s in TEST_SEQUENCES)), 'matched_gt_total': int(sum(test_meta[s]['matched_gt'] for s in TEST_SEQUENCES))},
        'holdout_used_for_training': False,
        'holdout_used_for_selection': False,
    }

    payload = {
        'schema': SCHEMA,
        'source': 'MOT17 FRCNN detector proposals (det.txt) and GT annotations (gt.txt) for 5 sequences; multi-sequence joint training with resolution-normalization controlled comparison',
        'sequence_list': list(SEQUENCES),
        'seed': int(seed),
        'seeds': [int(seed)],
        'variants': list(VARIANT_NAMES),
        'splits': splits_payload,
        'normalization_variants': {
            variant: normalization_description(variant, seq_infos) for variant in VARIANT_NAMES
        },
        'normalization_variant_note': 'native and fixed1920 share identical splits, proposal matching, labels, architecture, seed, optimization and calibration protocol; only geometric feature normalization differs. Aspect ratio w/h is identical in both.',
        'proposal_matching': {
            'iou_threshold': IOU_THRESHOLD,
            'gt_filter': 'class==1 and mark==1',
            'assignment': 'per-frame confidence-greedy; each GT matched at most once; duplicate/unmatched detections labeled 0 (FP)',
            'matching_level': 'single-frame; no tracking or association',
        },
        'training': {
            'model': 'ProposalCalibrator MLP 7->16->8->1',
            'architecture': ['Linear(7,16)', 'GELU', 'Linear(16,8)', 'GELU', 'Linear(8,1)'],
            'feature_names': FEATURE_NAMES,
            'loss': 'weighted_bce',
            'weighting': 'torch.nn.functional.binary_cross_entropy_with_logits with pos_weight=train_neg/train_pos computed separately for each normalization variant from its own train features (labels identical across variants)',
            'optimizer': 'AdamW(lr=0.01, weight_decay=0.0001)',
            'lr': 0.01,
            'weight_decay': 0.0001,
            'epochs': int(epochs),
            'batch_size': int(batch_size),
            'seed': int(seed),
            'seeding': 'random.seed + numpy.random.seed + torch.manual_seed (+ torch.cuda.manual_seed_all) reset to the seed before each normalization variant; paired seeding gives both variants the same initialization and shuffle streams as a controlled comparison',
            'per_variant': {variant: variants_payload[variant]['training'] for variant in VARIANT_NAMES},
            'train_positive_proposals': {variant: variants_payload[variant]['training']['train_positive_proposals'] for variant in VARIANT_NAMES},
            'train_negative_proposals': {variant: variants_payload[variant]['training']['train_negative_proposals'] for variant in VARIANT_NAMES},
            'positive_weight': {variant: variants_payload[variant]['training']['positive_weight'] for variant in VARIANT_NAMES},
            'temperature': {variant: variants_payload[variant]['temperature'] for variant in VARIANT_NAMES},
            'threshold': {variant: variants_payload[variant]['threshold'] for variant in VARIANT_NAMES},
            'raw_threshold': {variant: variants_payload[variant]['raw_threshold'] for variant in VARIANT_NAMES},
            'temperature_selection_split': 'merged calib',
            'threshold_selection_split': 'merged calib',
            'raw_threshold_selection_split': 'merged calib',
            'holdout_used_for_selection': False,
        },
        'calibration_selection': {variant: variants_payload[variant]['calibration_selection'] for variant in VARIANT_NAMES},
        'temperature': {variant: variants_payload[variant]['temperature'] for variant in VARIANT_NAMES},
        'threshold': {variant: variants_payload[variant]['threshold'] for variant in VARIANT_NAMES},
        'raw_threshold': {variant: variants_payload[variant]['raw_threshold'] for variant in VARIANT_NAMES},
        'checkpoint_bytes': {variant: checkpoint_meta[variant]['bytes'] for variant in VARIANT_NAMES},
        'checkpoint_sha256': {variant: checkpoint_meta[variant]['sha256'] for variant in VARIANT_NAMES},
        'checkpoints': checkpoint_meta,
        'variants_detail': variants_payload,
        'per_sequence_metrics': {
            variant: {
                seq: {
                    'head': variants_payload[variant]['metrics']['per_sequence'][seq]['head'],
                    'head_auroc_threshold_independent': variants_payload[variant]['metrics']['per_sequence'][seq]['head_auroc_threshold_independent'],
                    'raw_detector_baseline': variants_payload[variant]['metrics']['per_sequence'][seq]['raw_detector_baseline'],
                    'raw_auroc_threshold_independent': variants_payload[variant]['metrics']['per_sequence'][seq]['raw_auroc_threshold_independent'],
                } for seq in TEST_SEQUENCES
            } for variant in VARIANT_NAMES
        },
        'aggregation': {
            variant: variants_payload[variant]['metrics']['aggregation'] for variant in VARIANT_NAMES
        },
        'aggregation_definitions': {
            'groups': {
                'seen_seq_holdouts': list(SEEN_HOLDOUT_SEQUENCES),
                'unseen_05': list(UNSEEN_SEQUENCES),
                'all': list(TEST_SEQUENCES),
                'prior_transfer_scope_04_05_09_10': ['MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN'],
                'prior_same_resolution_04_09_10': ['MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN'],
                'note': 'The two prior_* groups match the scope of the quoted 02-only transfer aggregate (all_sequences and same_resolution_1920x1080) for apples-to-apples comparison; seen_seq_holdouts/unseen_05/all are the primary wave groups.',
            },
            'pooled': 'confusion counts summed across group sequences, then precision/recall/F1/accuracy recomputed; AUROC computed on concatenated scores; counts and meta sums pooled',
            'macro': 'unweighted mean of per-sequence metrics across the group sequences',
            'head_auroc_threshold_independent': 'AUROC is rank-based and computed independently of any decision threshold (and is invariant to positive temperature scaling); per-sequence values are in per_sequence_metrics and group values in aggregation',
        },
        'comparison_references': QUOTED_REFERENCES,
        'contract': dict(CONTRACT),
        'limitations': [
            'All temporal splits are derived from public MOT17 annotations (gt.txt) and detector detections (det.txt); raw frames, GT annotations and detector proposal files remain private and are not copied into any repository.',
            'MOT17-05-FRCNN (640x480, 837 frames) is completely held out: it never contributes train or calib frames or selection rows; it serves as an unseen-sequence + resolution-domain-shift test only.',
            'Split is a single fixed temporal train/calib/holdout partition per sequence; no cross-seed positional replacement or repeated split sampling is performed (seeds 431/432 vary initialization/shuffling only).',
            'Proposal matching is single-frame IoU>=0.5 with confidence-greedy one-to-one GT assignment; duplicate/unmatched detections are FP. Results do not measure tracking or association performance.',
            'Head metrics on calibration/test use temperature and thresholds selected once on the merged calib split; holdout/test frames are never used for temperature, threshold or model selection.',
            'Raw detector baseline uses detector confidence threshold selected on the same merged calib split; it is a per-proposal confidence baseline, not a full tracking baseline.',
            'MOT17-09-FRCNN has very few negative proposals, so its AUROC is high-variance and should be interpreted with counts and raw baseline alongside.',
            'The calibration head is advisory-only and effect-free; it cannot grant Trigger or execution permission, and no execution path is invoked by this training/evaluation wave.',
            'Existing 02-only transfer values in comparison_references are quoted from prior artifacts/public evidence and were not recomputed in this wave; they are marked quoted.',
            'Only 4 non-05 sequences provide training/calibration data in this wave; results apply to MOT17 FRCNN proposal classification in this protocol and do not establish generalization to other detectors, datasets, or tracking metrics.',
        ],
        'provenance': {
            'sequences': provenance,
            'raw_files_published': False,
            'private_data_policy': 'gt.txt/det.txt/seqinfo.ini were uploaded only to temporary remote GPUHub directories and cleaned afterward; only hashes, counts and metrics are recorded in this artifact.',
            'checkpoints': checkpoint_meta,
            'reference_artifact_sha256': {
                'transfer_aggregate': TRANSFER_AGG_SHA,
                'transfer_public_evidence': TRANSFER_EVIDENCE_SHA,
                'calibration_aggregate': CALIB_AGG_SHA,
            },
        },
        'timing': {
            'wall_seconds_total': wall_seconds_total,
            'started_unix': float(started_unix),
            'finished_unix': float(finished_unix),
            'per_variant': timing_variants,
        },
        'device': str(dev),
        'device_info': device_info,
    }
    payload['determinism'] = {
        'canonical_sha256': deterministic_digest(payload),
        'canonicalization': 'sha256 of json.dumps(sort_keys=True, separators=(comma, colon), ensure_ascii=False) after removing timing, device, device_info and determinism',
        'excluded_nondeterministic_fields': ['timing', 'device', 'device_info', 'determinism'],
    }

    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    result_path = out_dir / 'result.json'
    result_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')

    summary = {
        'schema': SCHEMA,
        'seed': int(seed),
        'checkpoints': {variant: {'file': checkpoint_meta[variant]['file'], 'bytes': checkpoint_meta[variant]['bytes'], 'sha256': checkpoint_meta[variant]['sha256']} for variant in VARIANT_NAMES},
        'temperature': payload['temperature'],
        'threshold': payload['threshold'],
        'raw_threshold': payload['raw_threshold'],
        'per_sequence': {
            variant: {
                seq: {
                    'head': {k: variants_payload[variant]['metrics']['per_sequence'][seq]['head'][k] for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc')},
                    'raw_detector_baseline': {k: variants_payload[variant]['metrics']['per_sequence'][seq]['raw_detector_baseline'][k] for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc')},
                } for seq in TEST_SEQUENCES
            } for variant in VARIANT_NAMES
        },
        'aggregation': {
            variant: {
                group: {
                    'head': {'pooled': {k: aggregation_v['pooled']['head'][k] for k in ('f1', 'auroc')}, 'macro': {k: aggregation_v['macro']['head'][k] for k in ('f1', 'auroc')}},
                    'raw_detector_baseline': {'pooled': {k: aggregation_v['pooled']['raw_detector_baseline'][k] for k in ('f1', 'auroc')}, 'macro': {k: aggregation_v['macro']['raw_detector_baseline'][k] for k in ('f1', 'auroc')}},
                } for group, aggregation_v in payload['aggregation'][variant].items()
            } for variant in VARIANT_NAMES
        },
        'determinism': payload['determinism'],
        'timing': payload['timing'],
        'device': payload['device'],
        'device_info': payload['device_info'],
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
    return payload


def build_parser():
    ap = argparse.ArgumentParser(description='MOT17 multi-sequence detector-proposal calibration head with native/fixed normalization controls')
    ap.add_argument('--data-root', type=Path, required=True)
    ap.add_argument('--out', type=Path, required=True)
    ap.add_argument('--seed', type=int, default=431)
    ap.add_argument('--device', default='cuda:0')
    ap.add_argument('--epochs', type=int, default=80)
    ap.add_argument('--batch-size', type=int, default=512)
    ap.add_argument('--split-config', type=Path, default=None)
    return ap


def main():
    args = build_parser().parse_args()
    if args.epochs < 1:
        raise SystemExit('--epochs must be >= 1')
    if args.batch_size < 1:
        raise SystemExit('--batch-size must be >= 1')
    run(args.data_root, args.out, args.seed, args.device, args.epochs, args.batch_size, args.split_config)


if __name__ == '__main__':
    main()
