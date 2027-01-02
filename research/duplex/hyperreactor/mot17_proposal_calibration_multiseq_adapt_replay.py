"""MOT17 multi-sequence proposal-calibration target-domain adaptation + seen replay wave.

Seeds 439/440; two variants replay2 and replay4. Both variants use the exact
adapt350 target-domain protocol: unchanged seen splits, MOT17-05 train [1,350],
common MOT17-05 calib [351,500] and holdout [501,837]. Only the sample weight
on seen-sequence (MOT17-02/04/09/10) training proposals differs: replay2 uses
2.0 and replay4 uses 4.0 (target 05 weight 1.0 in both). Weighted BCE:
per_example_i = BCEWithLogits(logits_i, labels_i, pos_weight=pos_weight, reduction="none");
loss_batch = sum_{i in batch}(w_i * per_example_i) / sum_{i in batch}(w_i).
pos_weight is computed globally from the merged training labels (train_neg/train_pos).
Temperature and head/raw thresholds are selected on the merged five-sequence
calib split; holdout frames never participate in selection.
"""
from __future__ import annotations

import argparse
import configparser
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

SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-adapt-replay/1'
WAVE = 'MOT17-PROPOSAL-CALIBRATION-ADAPT-REPLAY-WAVE-20270102'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
IOU_THRESHOLD = 0.5
FIXED_WIDTH = 1920.0
FIXED_HEIGHT = 1080.0
NORMALIZATION = 'fixed1920'
THRESHOLD_RULE = 'macro_f1_calib_5seq'
LOSS_NAME = 'weighted_bce_sample_weighted'
WEIGHTED_BCE_FORMULA = 'per_example_i = BCEWithLogits(logits_i, labels_i, pos_weight=pos_weight, reduction="none"); loss_batch = sum_{i in batch}(w_i * per_example_i) / sum_{i in batch}(w_i)'
POS_WEIGHT_DEFINITION = 'pos_weight = train_neg / train_pos computed globally from the merged unweighted training labels of all 5 sequences (4 seen train + 05 train [1,350]); same definition as adapt350; it enters only per-example BCEWithLogits'
SAMPLE_WEIGHT_ASSIGNMENT = 'w_i = seen_sequence_weight for every training proposal of MOT17-02/04/09/10; w_i = target_05_weight (=1.0) for every training proposal of MOT17-05 [1,350]'
SAMPLE_WEIGHT_NORMALIZATION = 'per-minibatch normalization by sum of sample weights (not by batch size); if all weights are scaled by the same constant the loss is unchanged; no other optimizer or regularization change'
VARIANT_NAMES = ['replay2', 'replay4']
VARIANT_SPECS = {
    'replay2': {
        'label': 'replay2',
        'hidden_sizes': [64, 32],
        'description': 'MLP 7->64->32->1',
        'target_train': [1, 350],
        'target_train_frame_count': 350,
        'target_train_unused': [],
        'seen_sequence_weight': 2.0,
        'target_05_weight': 1.0,
    },
    'replay4': {
        'label': 'replay4',
        'hidden_sizes': [64, 32],
        'description': 'MLP 7->64->32->1',
        'target_train': [1, 350],
        'target_train_frame_count': 350,
        'target_train_unused': [],
        'seen_sequence_weight': 4.0,
        'target_05_weight': 1.0,
    },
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
TRAIN_SEQUENCES = SEEN_SEQUENCES + [TARGET_SEQUENCE]
CALIB_SEQUENCES = SEEN_SEQUENCES + [TARGET_SEQUENCE]
TEST_SEQUENCES = SEQUENCES
SEEN_HOLDOUT_SEQUENCES = SEEN_SEQUENCES
TARGET_HOLDOUT_SEQUENCE = TARGET_SEQUENCE
EXPECTED_SEQINFO = {
    'MOT17-02-FRCNN': {'frame_count': 600, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-04-FRCNN': {'frame_count': 1050, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-05-FRCNN': {'frame_count': 837, 'imWidth': 640, 'imHeight': 480},
    'MOT17-09-FRCNN': {'frame_count': 525, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-10-FRCNN': {'frame_count': 654, 'imWidth': 1920, 'imHeight': 1080},
}
SEEN_SPLITS = {
    'MOT17-02-FRCNN': {'train': [1, 300], 'calib': [301, 400], 'holdout': [401, 600]},
    'MOT17-04-FRCNN': {'train': [1, 700], 'calib': [701, 900], 'holdout': [901, 1050]},
    'MOT17-09-FRCNN': {'train': [1, 350], 'calib': [351, 450], 'holdout': [451, 525]},
    'MOT17-10-FRCNN': {'train': [1, 400], 'calib': [401, 500], 'holdout': [501, 654]},
}
TARGET_CALIB_RANGE = [351, 500]
TARGET_HOLDOUT_RANGE = [501, 837]
TARGET_HOLDOUT_SEGMENTS = {
    'front_half': [501, 669],
    'back_half': [670, 837],
}
GROUP_SPECS = {
    'seen_seq_holdouts': SEEN_SEQUENCES,
    'target_05_holdout': [TARGET_SEQUENCE],
    'all': SEQUENCES,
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
PREV_ADAPT_AGG_PATH = 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/aggregate.json'
PREV_ADAPT_AGG_SHA = 'ce3aa64a3f985baa774cc4370b0025a1b997aec7167e5a90196cb815e21976b5'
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


def architecture_description(variant):
    spec = VARIANT_SPECS[variant]
    hidden = list(spec['hidden_sizes'])
    dims = [len(FEATURE_NAMES)] + hidden + [1]
    layers = []
    params = 0
    for i in range(len(dims) - 1):
        layers.append(f'Linear({dims[i]},{dims[i + 1]})')
        params += dims[i] * dims[i + 1] + dims[i + 1]
        if i < len(dims) - 2:
            layers.append('GELU')
    return {
        'variant': variant,
        'label': spec['label'],
        'description': spec['description'],
        'input_dim': len(FEATURE_NAMES),
        'hidden_sizes': hidden,
        'output_dim': 1,
        'activation': 'GELU',
        'layers': layers,
        'parameter_count': int(params),
    }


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


def normalization_description():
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
        'note': 'Only fixed1920 is trained in this wave. MOT17-02/04/09/10 are natively 1920x1080; target MOT17-05 is 640x480 and its geometry features are resolution-shifted under fixed1920 constants, matching the prior protocol.',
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


def pooled_calibration_stats(probs, y, threshold):
    out = confusion(probs, y, float(threshold))
    out['threshold'] = float(threshold)
    return out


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


def train_variant(Xtr, ytr, wtr, seed, epochs, batch_size, dev, hidden_sizes):
    # Per-variant seed reset: RNG is reset to the seed before each variant.
    set_seed(int(seed))
    model = ProposalCalibrator(hidden_sizes=hidden_sizes, d=len(FEATURE_NAMES)).to(dev)
    pos = int((ytr == 1).sum())
    neg = int(len(ytr) - pos)
    if pos == 0 or neg == 0:
        raise RuntimeError('train split lacks positive or negative proposals')
    if len(wtr) != len(ytr):
        raise RuntimeError('sample weights length mismatch')
    if not np.all(np.isfinite(wtr)) or float(wtr.min()) <= 0.0:
        raise RuntimeError('sample weights must be positive and finite')
    pos_weight = float(neg / max(1, pos))
    tx = torch.from_numpy(np.ascontiguousarray(Xtr)).to(dev)
    ty = torch.from_numpy(np.ascontiguousarray(ytr)).float().to(dev)
    tw = torch.from_numpy(np.ascontiguousarray(wtr)).float().to(dev)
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
            per_example = nn.functional.binary_cross_entropy_with_logits(
                logits, ty[idx], pos_weight=pos_weight_t, reduction='none'
            )
            w = tw[idx]
            loss = (w * per_example).sum() / w.sum()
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
        'sample_weight': {
            'loss_formula': WEIGHTED_BCE_FORMULA,
            'pos_weight_definition': POS_WEIGHT_DEFINITION,
            'assignment': SAMPLE_WEIGHT_ASSIGNMENT,
            'normalization': SAMPLE_WEIGHT_NORMALIZATION,
            'train_rows': int(len(wtr)),
            'weight_min': float(wtr.min()),
            'weight_max': float(wtr.max()),
            'weight_sum': float(wtr.sum()),
            'weighted_positive_mass': float(wtr[ytr == 1].sum()),
            'weighted_negative_mass': float(wtr[ytr == 0].sum()),
            'unique_weights': sorted({float(x) for x in np.unique(wtr)}),
        },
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


def variant_split_config(variant):
    cfg = {}
    for seq in SEEN_SEQUENCES:
        cfg[seq] = {key: list(SEEN_SPLITS[seq][key]) for key in ('train', 'calib', 'holdout')}
    spec = VARIANT_SPECS[variant]
    cfg[TARGET_SEQUENCE] = {
        'train': list(spec['target_train']),
        'calib': list(TARGET_CALIB_RANGE),
        'holdout': list(TARGET_HOLDOUT_RANGE),
    }
    return cfg


def validate_variant_splits(variant, cfg, seq_infos):
    if set(cfg.keys()) != set(SEQUENCES):
        raise RuntimeError(f'{variant}: split sequences mismatch')
    for seq in SEQUENCES:
        total = int(seq_infos[seq]['seqLength'])
        for key in ('train', 'calib', 'holdout'):
            rng = cfg[seq][key]
            if rng is None:
                raise RuntimeError(f'{variant}/{seq}/{key}: split must be defined')
            if len(rng) != 2:
                raise RuntimeError(f'{variant}/{seq}/{key}: split must be [start, end]')
            a, b = int(rng[0]), int(rng[1])
            if not (1 <= a <= b <= total):
                raise RuntimeError(f'{variant}/{seq}/{key}: out of range 1..{total}: {rng!r}')
        keys = ('train', 'calib', 'holdout')
        for i in range(len(keys)):
            for j in range(i + 1, len(keys)):
                a1, b1 = cfg[seq][keys[i]]
                a2, b2 = cfg[seq][keys[j]]
                if not (b1 < a2 or b2 < a1):
                    raise RuntimeError(f'{variant}/{seq}: split ranges overlap: {keys[i]}={cfg[seq][keys[i]]} {keys[j]}={cfg[seq][keys[j]]}')
    for seq in SEEN_SEQUENCES:
        for key in ('train', 'calib', 'holdout'):
            if cfg[seq][key] != SEEN_SPLITS[seq][key]:
                raise RuntimeError(f'{variant}: seen split changed for {seq}/{key}')
    target = cfg[TARGET_SEQUENCE]
    if target['calib'] != TARGET_CALIB_RANGE:
        raise RuntimeError(f'{variant}: target calib range changed')
    if target['holdout'] != TARGET_HOLDOUT_RANGE:
        raise RuntimeError(f'{variant}: target holdout range changed')
    spec = VARIANT_SPECS[variant]
    if target['train'] != spec['target_train']:
        raise RuntimeError(f'{variant}: target train range mismatch')
    if target['holdout'][1] - target['holdout'][0] + 1 != 337:
        raise RuntimeError('target holdout must be 337 frames [501,837]')
    if target['calib'][1] - target['calib'][0] + 1 != 150:
        raise RuntimeError('target calib must be 150 frames [351,500]')
    if target['train'] != [1, 350] or target['train'][1] + 1 != target['calib'][0]:
        raise RuntimeError(f'{variant}: replay variant must use 05 train [1,350] contiguous with calib [351,500]')
    if any(target['calib'][0] <= fr <= target['calib'][1] or target['holdout'][0] <= fr <= target['holdout'][1] for fr in range(target['train'][0], target['train'][1] + 1)):
        raise RuntimeError(f'{variant}: target train overlaps calib/holdout')
    return True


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
            'files': {'gt.txt': seq + '/gt.txt', 'det.txt': seq + '/det.txt', 'seqinfo.ini': seq + '/seqinfo.ini'},
            'gt_sha256': sha256_file(seq_dir / 'gt.txt'),
            'det_sha256': sha256_file(seq_dir / 'det.txt'),
            'seqinfo_sha256': sha256_file(seq_dir / 'seqinfo.ini'),
        }
    return seq_infos, gts, dets, provenance


def deterministic_view(payload):
    view = json.loads(json.dumps(payload))
    for key in ('timing', 'device', 'device_info', 'determinism'):
        view.pop(key, None)
    return view


def deterministic_digest(payload):
    canonical = json.dumps(deterministic_view(payload), sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    return hashlib.sha256(canonical.encode('utf-8')).hexdigest()


def run(data_root, out_dir, seed, device, epochs, batch_size):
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
    split_cfgs = {variant: variant_split_config(variant) for variant in VARIANT_NAMES}
    for variant in VARIANT_NAMES:
        validate_variant_splits(variant, split_cfgs[variant], seq_infos)
    for seq in SEEN_SEQUENCES:
        for key in ('train', 'calib', 'holdout'):
            if split_cfgs['replay2'][seq][key] != split_cfgs['replay4'][seq][key]:
                raise RuntimeError(f'variants differ on seen split {seq}/{key}')
    for key in ('train', 'calib', 'holdout'):
        if split_cfgs['replay2'][TARGET_SEQUENCE][key] != split_cfgs['replay4'][TARGET_SEQUENCE][key]:
            raise RuntimeError(f'variants differ on target shared {key} split')
    if not (split_cfgs['replay2'][TARGET_SEQUENCE]['train'] == [1, 350] == split_cfgs['replay4'][TARGET_SEQUENCE]['train']):
        raise RuntimeError('replay variants must both use target 05 train [1,350] (adapt350 protocol)')
    if not (
        float(VARIANT_SPECS['replay2']['seen_sequence_weight']) == 2.0
        and float(VARIANT_SPECS['replay4']['seen_sequence_weight']) == 4.0
        and float(VARIANT_SPECS['replay2']['target_05_weight']) == 1.0
        and float(VARIANT_SPECS['replay4']['target_05_weight']) == 1.0
    ):
        raise RuntimeError('replay sample weight specification mismatch')
    norm_desc = normalization_description()
    architectures = {variant: architecture_description(variant) for variant in VARIANT_NAMES}
    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    row_cache = {}
    def get_split(seq, rng):
        key = (seq, int(rng[0]), int(rng[1]))
        if key not in row_cache:
            rows, meta = build_split_rows(dets[seq], gts[seq], int(rng[0]), int(rng[1]), IOU_THRESHOLD)
            row_cache[key] = {'rows': rows, 'y': labels_from_rows(rows), 'meta': meta, 'frames': [int(rng[0]), int(rng[1])]}
        return row_cache[key]

    variants_payload = {}
    checkpoint_meta = {}
    timing_variants = {}
    variant_split_stats = {}
    raw_threshold_reference = None
    raw_metrics_reference = None
    grid_payload = {
        'min': float(THRESHOLD_GRID[0]),
        'max': float(THRESHOLD_GRID[-1]),
        'step': 0.01,
        'points': int(len(THRESHOLD_GRID)),
    }
    temperature_grid_payload = {
        'min': float(TEMPERATURE_GRID[0]),
        'max': float(TEMPERATURE_GRID[-1]),
        'points': int(len(TEMPERATURE_GRID)),
        'spacing': 'uniform linspace',
    }

    for variant in VARIANT_NAMES:
        variant_started = time.perf_counter()
        splits = split_cfgs[variant]
        architecture = architectures[variant]
        data = {seq: {sk: get_split(seq, splits[seq][sk]) for sk in ('train', 'calib', 'holdout')} for seq in SEQUENCES}
        def merged_split(split_key, seq_names):
            rows = []
            ys = []
            metas = {}
            per_seq = {}
            for seq in seq_names:
                entry = data[seq][split_key]
                rows.extend(entry['rows'])
                ys.append(entry['y'])
                metas[seq] = entry['meta']
                per_seq[seq] = {
                    'frames': entry['meta']['frames'],
                    'frame_count': entry['meta']['frame_count'],
                    'proposal_count': int(entry['meta']['det_boxes']),
                    'gt_count': int(entry['meta']['gt_boxes']),
                    'matched_gt': int(entry['meta']['matched_gt']),
                    'matched_proposals': int(entry['meta']['matched_proposals']),
                    'unmatched_proposals': int(entry['meta']['unmatched_proposals']),
                    'frame_gt_recall': float(entry['meta']['frame_gt_recall']),
                    'positive_proposals': int((entry['y'] == 1).sum()),
                    'negative_proposals': int((entry['y'] == 0).sum()),
                }
            y_all = np.concatenate(ys) if ys else np.zeros((0,), dtype=np.int64)
            return rows, y_all, metas, per_seq

        train_rows, y_train, train_metas, train_per_seq = merged_split('train', TRAIN_SEQUENCES)
        calib_rows, y_calib, calib_metas, calib_per_seq = merged_split('calib', CALIB_SEQUENCES)
        seen_weight = float(VARIANT_SPECS[variant]['seen_sequence_weight'])
        target_weight = float(VARIANT_SPECS[variant]['target_05_weight'])
        weight_parts = []
        for seq in TRAIN_SEQUENCES:
            w_value = seen_weight if seq in SEEN_SEQUENCES else target_weight
            weight_parts.append(np.full(len(data[seq]['train']['y']), w_value, dtype=np.float64))
        w_train = np.concatenate(weight_parts)
        if len(w_train) != len(y_train):
            raise RuntimeError(f'{variant}: sample weight/label length mismatch')
        seen_train_rows = int(sum(len(data[seq]['train']['y']) for seq in SEEN_SEQUENCES))
        target_train_rows = int(len(data[TARGET_SEQUENCE]['train']['y']))
        if int(np.sum(w_train == seen_weight)) != seen_train_rows or int(np.sum(w_train == target_weight)) != target_train_rows:
            raise RuntimeError(f'{variant}: sample weight assignment count mismatch')
        variant_split_stats[variant] = {
            'train_per_seq': train_per_seq,
            'calib_per_seq': calib_per_seq,
            'train_rows': int(len(y_train)),
            'train_positive_proposals': int((y_train == 1).sum()),
            'train_negative_proposals': int((y_train == 0).sum()),
            'seen_sequence_weight': seen_weight,
            'target_05_weight': target_weight,
            'seen_train_rows': seen_train_rows,
            'target_05_train_rows': target_train_rows,
            'weight_sum': float(w_train.sum()),
            'weighted_positive_mass': float(w_train[y_train == 1].sum()),
            'weighted_negative_mass': float(w_train[y_train == 0].sum()),
            'weight_formula': WEIGHTED_BCE_FORMULA,
            'calib_rows': int(len(y_calib)),
            'calib_positive_proposals': int((y_calib == 1).sum()),
            'calib_negative_proposals': int((y_calib == 0).sum()),
        }
        if len(train_rows) == 0:
            raise RuntimeError(f'{variant}: merged train split has no proposals')
        if len(calib_rows) == 0:
            raise RuntimeError(f'{variant}: merged calib split has no proposals')
        if int((y_train == 1).sum()) == 0 or int((y_train == 0).sum()) == 0:
            raise RuntimeError(f'{variant}: merged train split lacks positive or negative proposals')
        if int((y_calib == 1).sum()) == 0 or int((y_calib == 0).sum()) == 0:
            raise RuntimeError(f'{variant}: merged calib split lacks positive or negative proposals')
        for seq in TEST_SEQUENCES:
            if len(data[seq]['holdout']['rows']) == 0:
                raise RuntimeError(f'{variant}: test sequence {seq} holdout has no proposals')
        if data[TARGET_SEQUENCE]['holdout']['meta']['frame_count'] != 337:
            raise RuntimeError('target holdout frame_count is not 337')

        train_feature_parts = {
            seq: build_features(data[seq]['train']['rows'], NORMALIZATION, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
            for seq in TRAIN_SEQUENCES
        }
        X_train = np.concatenate([train_feature_parts[seq] for seq in TRAIN_SEQUENCES])
        if len(X_train) != len(y_train):
            raise RuntimeError(f'{variant}: train feature/label length mismatch')
        calib_feature_parts = {
            seq: build_features(data[seq]['calib']['rows'], NORMALIZATION, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
            for seq in CALIB_SEQUENCES
        }
        X_calib = np.concatenate([calib_feature_parts[seq] for seq in CALIB_SEQUENCES])
        if len(X_calib) != len(y_calib):
            raise RuntimeError(f'{variant}: calib feature/label length mismatch')
        calib_y_by_seq = {seq: data[seq]['calib']['y'] for seq in CALIB_SEQUENCES}
        calib_raw_by_seq = {seq: calib_feature_parts[seq][:, 0].astype(np.float64) for seq in CALIB_SEQUENCES}
        calib_offsets = {}
        offset = 0
        for seq in CALIB_SEQUENCES:
            n = len(calib_y_by_seq[seq])
            calib_offsets[seq] = (offset, offset + n)
            offset += n
        if offset != len(y_calib):
            raise RuntimeError(f'{variant}: calib per-sequence label length mismatch')

        train_started = time.perf_counter()
        model, train_info = train_variant(
            X_train, y_train, w_train, seed, epochs, batch_size, dev, VARIANT_SPECS[variant]['hidden_sizes']
        )
        train_seconds = float(time.perf_counter() - train_started)

        calib_logits = predict_logits(model, X_calib, dev)
        temperature, calib_nll = select_temperature(calib_logits, y_calib)
        calib_probs = sigmoid(calib_logits / float(temperature))
        calib_probs_by_seq = {seq: calib_probs[a:b] for seq, (a, b) in calib_offsets.items()}
        head_threshold, head_macro_at_selected = select_macro_f1_threshold(
            calib_probs_by_seq, calib_y_by_seq, CALIB_SEQUENCES
        )
        raw_threshold, raw_macro_at_selected = select_macro_f1_threshold(
            calib_raw_by_seq, calib_y_by_seq, CALIB_SEQUENCES
        )
        if raw_threshold_reference is None:
            raw_threshold_reference = float(raw_threshold)
        elif abs(float(raw_threshold) - raw_threshold_reference) > 1e-12:
            raise RuntimeError('raw detector threshold differs across variants despite identical merged calib')
        pooled_head_threshold, pooled_head_calib_stats = select_f1_threshold(calib_probs, y_calib)
        pooled_raw_threshold, pooled_raw_calib_stats = select_f1_threshold(
            X_calib[:, 0].astype(np.float64), y_calib
        )
        pooled_head_macro_at_selected = macro_stats_at(
            calib_probs_by_seq, calib_y_by_seq, CALIB_SEQUENCES, pooled_head_threshold
        )
        pooled_raw_macro_at_selected = macro_stats_at(
            calib_raw_by_seq, calib_y_by_seq, CALIB_SEQUENCES, pooled_raw_threshold
        )
        head_pooled_calib_at_selected = pooled_calibration_stats(calib_probs, y_calib, head_threshold)
        raw_pooled_calib_at_selected = pooled_calibration_stats(
            X_calib[:, 0].astype(np.float64), y_calib, raw_threshold
        )
        calibration_selection = {
            'note': 'Temperature, head threshold and raw detector threshold were selected only on the merged five-sequence calib split (MOT17-02 301-400, MOT17-04 701-900, MOT17-09 351-450, MOT17-10 401-500, MOT17-05 351-500). Holdout/test frames, including MOT17-05 holdout [501,837], were never used for selection. Primary head and raw thresholds use unweighted mean of per-sequence F1 over the five calib sequences; pooled-F1 thresholds are recorded and evaluated as secondary controls only. This differs from prior four-sequence waves because 05 calib is now included by protocol.',
            'threshold_rule': THRESHOLD_RULE,
            'calib_sequences': list(CALIB_SEQUENCES),
            'calib_split': {seq: splits[seq]['calib'] for seq in CALIB_SEQUENCES},
            'calib_rows': int(len(y_calib)),
            'calib_positive_proposals': int((y_calib == 1).sum()),
            'calib_negative_proposals': int((y_calib == 0).sum()),
            'per_sequence_calib_rows': {
                seq: {
                    'frames': splits[seq]['calib'],
                    'rows': int(len(calib_y_by_seq[seq])),
                    'positive_proposals': int((calib_y_by_seq[seq] == 1).sum()),
                    'negative_proposals': int((calib_y_by_seq[seq] == 0).sum()),
                } for seq in CALIB_SEQUENCES
            },
            'temperature': {
                'split': 'merged calib (5 sequences: 4 seen + target 05 calib)',
                'criterion': 'minimum NLL of sigmoid(logits / temperature) on merged calib; ties -> closer to 1.0',
                'grid': temperature_grid_payload,
                'selected': float(temperature),
                'calib_nll': float(calib_nll),
            },
            'head_threshold': {
                'split': 'merged calib (5 sequences: 4 seen + target 05 calib)',
                'rule': THRESHOLD_RULE,
                'criterion': 'maximize macro F1 = unweighted mean of the 5 per-sequence calib F1 values at each threshold; ties -> higher macro precision, then higher macro recall, then lower threshold',
                'grid': grid_payload,
                'selected': float(head_threshold),
                'macro_calib': head_macro_at_selected,
                'pooled_calib_at_selected_threshold': head_pooled_calib_at_selected,
            },
            'raw_detector_threshold': {
                'split': 'merged calib (5 sequences: 4 seen + target 05 calib)',
                'rule': THRESHOLD_RULE,
                'criterion': 'maximize macro F1 = unweighted mean of the 5 per-sequence calib F1 values at each threshold using raw detector confidence; ties -> higher macro precision, then higher macro recall, then lower threshold',
                'grid': grid_payload,
                'selected': float(raw_threshold),
                'macro_calib': raw_macro_at_selected,
                'pooled_calib_at_selected_threshold': raw_pooled_calib_at_selected,
            },
            'pooled_f1_threshold_control': {
                'note': 'Secondary control only: pooled (micro) F1 threshold selection on the merged 5-sequence calib split. Never used for primary holdout metrics or checkpoint selection.',
                'head_threshold': {
                    'split': 'merged calib',
                    'criterion': 'maximum pooled F1 on grid; ties -> higher precision, then higher recall, then lower threshold',
                    'grid': grid_payload,
                    'selected': float(pooled_head_threshold),
                    'pooled_calib': pooled_head_calib_stats,
                    'macro_calib_at_selected_threshold': pooled_head_macro_at_selected,
                },
                'raw_detector_threshold': {
                    'split': 'merged calib',
                    'criterion': 'maximum pooled F1 on grid using raw detector confidence; ties -> higher precision, then higher recall, then lower threshold',
                    'grid': grid_payload,
                    'selected': float(pooled_raw_threshold),
                    'pooled_calib': pooled_raw_calib_stats,
                    'macro_calib_at_selected_threshold': pooled_raw_macro_at_selected,
                },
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
            X = build_features(rows, NORMALIZATION, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
            logits = predict_logits(model, X, dev)
            probs = sigmoid(logits / float(temperature))
            raw_conf = X[:, 0].astype(np.float64)
            head_metrics = eval_metrics(probs, y, meta, head_threshold)
            raw_metrics = eval_metrics(raw_conf, y, meta, raw_threshold)
            head_pooled_metrics = eval_metrics(probs, y, meta, pooled_head_threshold)
            raw_pooled_metrics = eval_metrics(raw_conf, y, meta, pooled_raw_threshold)
            head_auroc_indep = float(auroc(y, probs))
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
                'evaluated_frame_count': int(meta['frame_count']),
                'resolution_differs_from_fixed1920': bool((info['imWidth'], info['imHeight']) != (int(FIXED_WIDTH), int(FIXED_HEIGHT))),
                'target_domain_sequence': bool(seq == TARGET_SEQUENCE),
                'normalization': NORMALIZATION,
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
                'head_pooled_threshold_control': head_pooled_metrics,
                'raw_pooled_threshold_control': raw_pooled_metrics,
                'delta_head_minus_raw_pooled_threshold_control': metric_delta(core_metrics(head_pooled_metrics), core_metrics(raw_pooled_metrics), CORE_METRIC_KEYS),
                'delta_head_macro_minus_pooled_threshold_rule': metric_delta(core_metrics(head_metrics), core_metrics(head_pooled_metrics), CORE_METRIC_KEYS),
                'delta_raw_macro_minus_pooled_threshold_rule': metric_delta(core_metrics(raw_metrics), core_metrics(raw_pooled_metrics), CORE_METRIC_KEYS),
            }
            seq_cache[seq] = {'y': y, 'meta': meta, 'probs': probs, 'raw_conf': raw_conf, 'logits': logits}

        raw_snapshot = {
            seq: {
                key: per_sequence[seq]['raw_detector_baseline'][key]
                for key in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall')
            } for seq in TEST_SEQUENCES
        }
        if raw_metrics_reference is None:
            raw_metrics_reference = raw_snapshot
        else:
            for seq in TEST_SEQUENCES:
                for key in raw_snapshot[seq]:
                    if abs(float(raw_snapshot[seq][key]) - float(raw_metrics_reference[seq][key])) > 1e-12:
                        raise RuntimeError(f'raw baseline metric differs across variants: {seq}/{key}')

        segment_robustness = {}
        for seg_name, seg_rng in TARGET_HOLDOUT_SEGMENTS.items():
            seg = get_split(TARGET_SEQUENCE, seg_rng)
            sX = build_features(seg['rows'], NORMALIZATION, seq_infos[TARGET_SEQUENCE]['imWidth'], seq_infos[TARGET_SEQUENCE]['imHeight'])
            slogits = predict_logits(model, sX, dev)
            sprobs = sigmoid(slogits / float(temperature))
            sraw = sX[:, 0].astype(np.float64)
            sy = seg['y']
            smeta = seg['meta']
            shead = eval_metrics(sprobs, sy, smeta, head_threshold)
            srawm = eval_metrics(sraw, sy, smeta, raw_threshold)
            segment_robustness[seg_name] = {
                'frames': [int(seg_rng[0]), int(seg_rng[1])],
                'frame_count': int(smeta['frame_count']),
                'proposal_count': int(smeta['det_boxes']),
                'gt_count': int(smeta['gt_boxes']),
                'matched_gt': int(smeta['matched_gt']),
                'positive_proposals': int((sy == 1).sum()),
                'negative_proposals': int((sy == 0).sum()),
                'head': shead,
                'head_auroc_threshold_independent': float(shead['auroc']),
                'raw_detector_baseline': srawm,
                'raw_auroc_threshold_independent': float(srawm['auroc']),
                'delta_head_minus_raw': metric_delta(core_metrics(shead), core_metrics(srawm), CORE_METRIC_KEYS),
                'thresholds_reused_no_reselection': {
                    'temperature': float(temperature),
                    'head_threshold': float(head_threshold),
                    'raw_threshold': float(raw_threshold),
                },
            }
        per_sequence[TARGET_SEQUENCE]['holdout_segment_robustness_descriptive'] = {
            'note': 'Descriptive only: target 05 holdout [501,837] split into front/back frame halves; same temperature and thresholds reused with no reselection; not used in gate or model selection.',
            'split_definition': 'front_half=[501,669] (169 frames), back_half=[670,837] (168 frames)',
            'segments': segment_robustness,
        }

        aggregation = {}
        for group_name, names in GROUP_SPECS.items():
            ys = [seq_cache[s]['y'] for s in names]
            metas_group = [seq_cache[s]['meta'] for s in names]
            pooled_head = pooled_eval([seq_cache[s]['probs'] for s in names], ys, metas_group, head_threshold)
            pooled_raw = pooled_eval([seq_cache[s]['raw_conf'] for s in names], ys, metas_group, raw_threshold)
            macro_head = mean_float_dicts([core_metrics(per_sequence[s]['head']) for s in names], CORE_METRIC_KEYS)
            macro_raw = mean_float_dicts([core_metrics(per_sequence[s]['raw_detector_baseline']) for s in names], CORE_METRIC_KEYS)
            ctrl_pooled_head = pooled_eval([seq_cache[s]['probs'] for s in names], ys, metas_group, pooled_head_threshold)
            ctrl_pooled_raw = pooled_eval([seq_cache[s]['raw_conf'] for s in names], ys, metas_group, pooled_raw_threshold)
            ctrl_macro_head = mean_float_dicts([core_metrics(per_sequence[s]['head_pooled_threshold_control']) for s in names], CORE_METRIC_KEYS)
            ctrl_macro_raw = mean_float_dicts([core_metrics(per_sequence[s]['raw_pooled_threshold_control']) for s in names], CORE_METRIC_KEYS)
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
                'pooled_threshold_control': {
                    'note': 'secondary control using pooled-F1 thresholds; not primary',
                    'thresholds': {
                        'head_threshold': float(pooled_head_threshold),
                        'raw_detector_threshold': float(pooled_raw_threshold),
                    },
                    'pooled': {
                        'head': ctrl_pooled_head,
                        'raw_detector_baseline': ctrl_pooled_raw,
                        'delta_head_minus_raw': metric_delta(core_metrics(ctrl_pooled_head), core_metrics(ctrl_pooled_raw), CORE_METRIC_KEYS),
                    },
                    'macro': {
                        'head': ctrl_macro_head,
                        'raw_detector_baseline': ctrl_macro_raw,
                        'delta_head_minus_raw': metric_delta(core_metrics(ctrl_macro_head), core_metrics(ctrl_macro_raw), CORE_METRIC_KEYS),
                    },
                },
            }
        eval_seconds = float(time.perf_counter() - eval_started)
        latency = measure_latency_ms(model, dev)

        ckpt_path = out_dir / ('result_' + variant + '.pt')
        state_dict = {k: v.detach().cpu() for k, v in model.state_dict().items()}
        sample_weighting = {
            'variant': variant,
            'seen_sequence_weight': float(seen_weight),
            'target_05_weight': float(target_weight),
            'loss_name': LOSS_NAME,
            'loss_formula': WEIGHTED_BCE_FORMULA,
            'pos_weight_definition': POS_WEIGHT_DEFINITION,
            'assignment': SAMPLE_WEIGHT_ASSIGNMENT,
            'normalization': SAMPLE_WEIGHT_NORMALIZATION,
            'seen_train_rows': int(seen_train_rows),
            'target_05_train_rows': int(target_train_rows),
            'train_rows': int(len(w_train)),
            'weight_sum': float(w_train.sum()),
            'weighted_positive_mass': float(w_train[y_train == 1].sum()),
            'weighted_negative_mass': float(w_train[y_train == 0].sum()),
            'unique_weights': sorted({float(x) for x in np.unique(w_train)}),
        }
        torch.save({
            'schema': SCHEMA,
            'variant': variant,
            'state_dict': state_dict,
            'temperature': float(temperature),
            'threshold': float(head_threshold),
            'raw_threshold': float(raw_threshold),
            'seed': int(seed),
            'feature_names': FEATURE_NAMES,
            'architecture': architecture,
            'normalization': norm_desc,
            'threshold_rule': THRESHOLD_RULE,
            'pooled_f1_head_threshold': float(pooled_head_threshold),
            'pooled_f1_raw_threshold': float(pooled_raw_threshold),
            'sample_weighting': sample_weighting,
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
            'architecture': architecture,
            'normalization': norm_desc,
            'threshold_rule': THRESHOLD_RULE,
            'pooled_f1_head_threshold': float(pooled_head_threshold),
            'pooled_f1_raw_threshold': float(pooled_raw_threshold),
            'sample_weighting': sample_weighting,
        }
        variant_training = {
            'variant': variant,
            'architecture': architecture,
            'loss': LOSS_NAME,
            'positive_weight': train_info['positive_weight'],
            'train_positive_proposals': train_info['train_positive_proposals'],
            'train_negative_proposals': train_info['train_negative_proposals'],
            'train_loss_first_epoch': train_info['train_loss_first_epoch'],
            'train_loss_final_epoch': train_info['train_loss_final_epoch'],
            'sample_weighting': sample_weighting,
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
            'target_train_frames': list(VARIANT_SPECS[variant]['target_train']),
            'target_train_frame_count': int(VARIANT_SPECS[variant]['target_train_frame_count']),
            'target_train_unused_frames': [list(r) for r in VARIANT_SPECS[variant]['target_train_unused']],
            'target_calib_frames': list(TARGET_CALIB_RANGE),
            'target_holdout_frames': list(TARGET_HOLDOUT_RANGE),
            'temperature_selection_split': 'merged calib (5 sequences: 4 seen + target 05 calib)',
            'threshold_selection_rule': THRESHOLD_RULE,
            'threshold_selection_split': 'merged calib (unweighted per-sequence macro F1 over 5 calib sequences)',
            'raw_threshold_selection_split': 'merged calib (unweighted per-sequence macro F1 over 5 calib sequences, raw detector confidence)',
            'holdout_used_for_selection': False,
            'identical_across_variants_except': ['seen_sequence_replay_weight'],
        }
        timing_variants[variant] = {
            'train_seconds': train_seconds,
            'eval_seconds': eval_seconds,
            'latency_ms_head_only': latency,
        }
        variants_payload[variant] = {
            'variant': variant,
            'architecture': architecture,
            'normalization': norm_desc,
            'checkpoint': checkpoint_meta[variant],
            'training': variant_training,
            'calibration_selection': calibration_selection,
            'temperature': float(temperature),
            'threshold': float(head_threshold),
            'raw_threshold': float(raw_threshold),
            'pooled_f1_threshold_control': {
                'head_threshold': float(pooled_head_threshold),
                'raw_detector_threshold': float(pooled_raw_threshold),
            },
            'metrics': {
                'per_sequence': per_sequence,
                'aggregation': aggregation,
                'target_05_segment_robustness_descriptive': {
                    'note': 'Descriptive only; same thresholds/temperature reused; no reselection; not used in gate.',
                    'split_definition': 'front_half=[501,669], back_half=[670,837]',
                    'segments': segment_robustness,
                },
                'pooled_threshold_control': {
                    'note': 'Secondary control only: thresholds selected by pooled (micro) F1 on the merged 5-sequence calib split; primary holdout metrics use 5-sequence macro-F1 thresholds.',
                    'thresholds': {
                        'head_threshold': float(pooled_head_threshold),
                        'raw_detector_threshold': float(pooled_raw_threshold),
                    },
                    'per_sequence': {
                        seq: {
                            'head': per_sequence[seq]['head_pooled_threshold_control'],
                            'raw_detector_baseline': per_sequence[seq]['raw_pooled_threshold_control'],
                        } for seq in TEST_SEQUENCES
                    },
                    'aggregation': {
                        grp: aggregation[grp]['pooled_threshold_control'] for grp in GROUP_SPECS
                    },
                },
            },
        }
        timing_variants[variant]['variant_seconds_total'] = float(time.perf_counter() - variant_started)

    wall_seconds_total = float(time.perf_counter() - started)
    finished_unix = time.time()

    splits_payload = {
        'protocol': 'Target-domain adaptation + seen-sequence replay weighting: seen-sequence splits (02/04/09/10) are unchanged from prior multi-sequence waves; MOT17-05 uses the exact adapt350 target-domain split: train [1,350], calib [351,500], holdout [501,837] for both variants. Both variants use identical splits and training data; only the sample weight on seen-sequence (02/04/09/10) training proposals differs (replay2=2.0, replay4=4.0; target 05 weight=1.0 in both). holdout never used for selection.',
        'seen_sequences': list(SEEN_SEQUENCES),
        'target_sequence': TARGET_SEQUENCE,
        'seen_splits_unchanged': {seq: {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')} for seq in SEEN_SEQUENCES},
        'target_common_calib': list(TARGET_CALIB_RANGE),
        'target_common_holdout': list(TARGET_HOLDOUT_RANGE),
        'target_holdout_frame_count': 337,
        'target_budgets': {
            variant: {
                'target_train': list(VARIANT_SPECS[variant]['target_train']),
                'target_train_frame_count': int(VARIANT_SPECS[variant]['target_train_frame_count']),
                'target_train_unused_frames': [list(r) for r in VARIANT_SPECS[variant]['target_train_unused']],
                'target_calib': list(TARGET_CALIB_RANGE),
                'target_holdout': list(TARGET_HOLDOUT_RANGE),
                'seen_sequence_weight': float(VARIANT_SPECS[variant]['seen_sequence_weight']),
                'target_05_weight': float(VARIANT_SPECS[variant]['target_05_weight']),
            } for variant in VARIANT_NAMES
        },
        'design_control': 'Both variants use identical splits (seen splits unchanged; 05 train [1,350], 05 calib [351,500], 05 holdout [501,837]), identical architecture, optimizer, epochs, batch size, seed-reset protocol and pos_weight definition; only seen-sequence replay weight differs (2.0 vs 4.0; target 05 weight 1.0 in both).',
        'train_sequences': list(TRAIN_SEQUENCES),
        'calib_sequences': list(CALIB_SEQUENCES),
        'test_sequences': list(TEST_SEQUENCES),
        'seen_sequence_holdout_group': list(SEEN_HOLDOUT_SEQUENCES),
        'target_holdout_group': [TARGET_SEQUENCE],
        'per_variant': {},
        'holdout_used_for_training': False,
        'holdout_used_for_selection': False,
    }
    for variant in VARIANT_NAMES:
        splits = split_cfgs[variant]
        stats = variant_split_stats[variant]
        splits_payload['per_variant'][variant] = {
            'per_sequence': {
                seq: {
                    'train': splits[seq]['train'],
                    'calib': splits[seq]['calib'],
                    'holdout': splits[seq]['holdout'],
                    'imWidth': int(seq_infos[seq]['imWidth']),
                    'imHeight': int(seq_infos[seq]['imHeight']),
                    'seqLength': int(seq_infos[seq]['seqLength']),
                    'frameRate': int(seq_infos[seq]['frameRate']),
                    'target_train_frames_used': bool(splits[seq]['train'] is not None),
                    'split_config_source': 'protocol_constants',
                } for seq in SEQUENCES
            },
            'train': {
                'merged': {
                    'rows': int(stats['train_rows']),
                    'positive_proposals': int(stats['train_positive_proposals']),
                    'negative_proposals': int(stats['train_negative_proposals']),
                    'seen_sequence_weight': float(stats['seen_sequence_weight']),
                    'target_05_weight': float(stats['target_05_weight']),
                    'seen_train_rows': int(stats['seen_train_rows']),
                    'target_05_train_rows': int(stats['target_05_train_rows']),
                    'weight_sum': float(stats['weight_sum']),
                    'weighted_positive_mass': float(stats['weighted_positive_mass']),
                    'weighted_negative_mass': float(stats['weighted_negative_mass']),
                    'weight_formula': stats['weight_formula'],
                },
                'per_sequence': stats['train_per_seq'],
            },
            'calib': {
                'merged': {
                    'rows': int(stats['calib_rows']),
                    'positive_proposals': int(stats['calib_positive_proposals']),
                    'negative_proposals': int(stats['calib_negative_proposals']),
                },
                'per_sequence': stats['calib_per_seq'],
            },
        }

    holdout_summary = {}
    for variant in VARIANT_NAMES:
        metrics_per_seq = variants_payload[variant]['metrics']['per_sequence']
        holdout_summary[variant] = {
            'frames_total': int(sum(metrics_per_seq[s]['evaluated_frame_count'] for s in TEST_SEQUENCES)),
            'proposals_total': int(sum(metrics_per_seq[s]['proposal_count'] for s in TEST_SEQUENCES)),
            'gt_total': int(sum(metrics_per_seq[s]['gt_count'] for s in TEST_SEQUENCES)),
            'matched_gt_total': int(sum(metrics_per_seq[s]['matched_gt'] for s in TEST_SEQUENCES)),
            'target_05_evaluated_frames': [int(metrics_per_seq[TARGET_SEQUENCE]['evaluated_frames'][0]), int(metrics_per_seq[TARGET_SEQUENCE]['evaluated_frames'][1])],
            'target_05_evaluated_frame_count': int(metrics_per_seq[TARGET_SEQUENCE]['evaluated_frame_count']),
        }
    splits_payload['holdout_test'] = {'sequences': list(TEST_SEQUENCES), 'per_variant': holdout_summary}

    training_payload = {
        'model_family': 'ProposalCalibrator MLP',
        'architecture_by_variant': {variant: architectures[variant] for variant in VARIANT_NAMES},
        'feature_names': FEATURE_NAMES,
        'loss': LOSS_NAME,
        'weighting': WEIGHTED_BCE_FORMULA + '; ' + POS_WEIGHT_DEFINITION + '; ' + SAMPLE_WEIGHT_ASSIGNMENT + '; ' + SAMPLE_WEIGHT_NORMALIZATION,
        'sample_weighting_formula': WEIGHTED_BCE_FORMULA,
        'pos_weight_definition': POS_WEIGHT_DEFINITION,
        'sample_weight_assignment': SAMPLE_WEIGHT_ASSIGNMENT,
        'sample_weight_normalization': SAMPLE_WEIGHT_NORMALIZATION,
        'sample_weights': {variant: {
            'seen_sequence_weight': float(VARIANT_SPECS[variant]['seen_sequence_weight']),
            'target_05_weight': float(VARIANT_SPECS[variant]['target_05_weight']),
        } for variant in VARIANT_NAMES},
        'weighted_rows_summary': {variant: {
            'seen_train_rows': int(variant_split_stats[variant]['seen_train_rows']),
            'target_05_train_rows': int(variant_split_stats[variant]['target_05_train_rows']),
            'train_rows': int(variant_split_stats[variant]['train_rows']),
            'weight_sum': float(variant_split_stats[variant]['weight_sum']),
            'weighted_positive_mass': float(variant_split_stats[variant]['weighted_positive_mass']),
            'weighted_negative_mass': float(variant_split_stats[variant]['weighted_negative_mass']),
        } for variant in VARIANT_NAMES},
        'optimizer': 'AdamW(lr=0.01, weight_decay=0.0001)',
        'lr': 0.01,
        'weight_decay': 0.0001,
        'epochs': int(epochs),
        'batch_size': int(batch_size),
        'seed': int(seed),
        'wave': WAVE,
        'variants': list(VARIANT_NAMES),
        'seeding': 'random.seed + numpy.random.seed + torch.manual_seed (+ torch.cuda.manual_seed_all) reset to the seed before constructing each variant model; per-variant seed reset; both variants identical except the seen-sequence replay sample weight (2.0 vs 4.0)',
        'variants_identical_except': ['seen_sequence_replay_weight'],
        'no_dropout_or_other_architecture_changes': True,
        'per_variant': {variant: variants_payload[variant]['training'] for variant in VARIANT_NAMES},
        'train_positive_proposals': {variant: variants_payload[variant]['training']['train_positive_proposals'] for variant in VARIANT_NAMES},
        'train_negative_proposals': {variant: variants_payload[variant]['training']['train_negative_proposals'] for variant in VARIANT_NAMES},
        'positive_weight': {variant: variants_payload[variant]['training']['positive_weight'] for variant in VARIANT_NAMES},
        'temperature': {variant: variants_payload[variant]['temperature'] for variant in VARIANT_NAMES},
        'threshold': {variant: variants_payload[variant]['threshold'] for variant in VARIANT_NAMES},
        'raw_threshold': {variant: variants_payload[variant]['raw_threshold'] for variant in VARIANT_NAMES},
        'temperature_selection_split': 'merged calib (5 sequences)',
        'threshold_selection_rule': THRESHOLD_RULE,
        'threshold_selection_split': 'merged calib (5 sequences; unweighted mean of per-sequence F1)',
        'raw_threshold_selection_split': 'merged calib (5 sequences; unweighted mean of per-sequence F1 on raw detector confidence)',
        'holdout_used_for_selection': False,
    }

    gate_seed = {
        'rule': 'Transparent post-hoc descriptive admission gate. Final per-variant status requires both seeds 439/440 and is computed in aggregate.json. Seed-level portion evaluates (a) 05 holdout F1 >= raw F1 and (b) 05 holdout AUROC >= raw AUROC for this seed; the aggregate gate additionally evaluates the predeclared seed-mean (a)/(b) and the per-seed F1 requirement of the separate hypothesis.',
        'seed': int(seed),
        'two_seed_checks_pending_aggregate': [
            '(c) seen-sequence holdout seed-mean head F1 >= raw F1 for each of 02/04/09/10',
            '(d) seen-sequence holdout seed-mean head AUROC > raw AUROC for each of 02/04/09/10',
            '(e) head threshold range across seeds 439/440 <= 0.05',
        ],
        'per_variant': {},
    }
    for variant in VARIANT_NAMES:
        ps05 = variants_payload[variant]['metrics']['per_sequence'][TARGET_SEQUENCE]
        h05 = ps05['head']
        r05 = ps05['raw_detector_baseline']
        checks = {
            'a_target_05_holdout_f1_ge_raw': bool(float(h05['f1']) >= float(r05['f1']) - 1e-12),
            'b_target_05_holdout_auroc_ge_raw': bool(float(h05['auroc']) >= float(r05['auroc']) - 1e-12),
        }
        failed = [k for k, ok in checks.items() if not ok]
        gate_seed['per_variant'][variant] = {
            'seed': int(seed),
            'seed_level_checks': checks,
            'seed_level_failed_checks': failed,
            'partial_status': 'diagnostic_only' if failed else 'pending_two_seed_aggregate',
            'evidence': {
                'target_05_evaluated_frames': [501, 837],
                'target_05_head_f1': float(h05['f1']),
                'target_05_raw_f1': float(r05['f1']),
                'target_05_head_auroc': float(h05['auroc']),
                'target_05_raw_auroc': float(r05['auroc']),
                'head_threshold': float(variants_payload[variant]['threshold']),
                'raw_threshold': float(variants_payload[variant]['raw_threshold']),
                'temperature': float(variants_payload[variant]['temperature']),
                'seen_sequence_weight': float(VARIANT_SPECS[variant]['seen_sequence_weight']),
                'target_05_weight': float(VARIANT_SPECS[variant]['target_05_weight']),
                'loss': LOSS_NAME,
                'noninferiority_tolerance': 1e-12,
            },
        }

    payload = {
        'schema': SCHEMA,
        'wave': WAVE,
        'seed': int(seed),
        'seeds': [int(seed)],
        'variants': list(VARIANT_NAMES),
        'source': 'MOT17 FRCNN detector proposals and GT annotations for 5 sequences; multi-sequence joint training with fixed1920 normalization; target-domain adaptation + seen replay weighting wave: replay2/replay4 large_macro MLP (7->64->32->1) on the adapt350 protocol (05 train [1,350], 05 calib [351,500], 05 holdout [501,837], unchanged seen splits) with per-example sample weights weighted BCE (seen weights 2.0/4.0, target 05 weight 1.0; per-minibatch weight-sum normalization; global pos_weight=train_neg/train_pos); 5-sequence macro-F1 threshold rule; advisory-only, effect-free',
        'sequence_list': list(SEQUENCES),
        'normalization': NORMALIZATION,
        'normalization_description': norm_desc,
        'normalization_policy_note': 'fixed1920 only in this wave (constants 1920x1080 for every sequence), identical to prior waves; target MOT17-05 640x480 geometry features are resolution-shifted under fixed1920 constants; no native branch is trained here.',
        'protocol': {
            'name': 'target_domain_adaptation_with_seen_sequence_replay_weighting',
            'hypothesis': 'Under the same adapt350 target-domain protocol, increasing the weight of seen-sequence (02/04/09/10) training proposals in the sample-weighted BCE (relative to 05 target proposals) may mitigate forgetting of seen sequences (especially MOT17-10) and stabilize the head threshold, while retaining target-domain 05 calibration gains.',
            'seen_sequences': list(SEEN_SEQUENCES),
            'target_sequence': TARGET_SEQUENCE,
            'seen_splits_unchanged': {seq: {k: list(SEEN_SPLITS[seq][k]) for k in ('train', 'calib', 'holdout')} for seq in SEEN_SEQUENCES},
            'target_common_calib': list(TARGET_CALIB_RANGE),
            'target_common_holdout': list(TARGET_HOLDOUT_RANGE),
            'target_holdout_frame_count': 337,
            'target_budgets': {variant: {
                'train': list(VARIANT_SPECS[variant]['target_train']),
                'train_frame_count': int(VARIANT_SPECS[variant]['target_train_frame_count']),
                'train_unused_frames': [list(r) for r in VARIANT_SPECS[variant]['target_train_unused']],
                'calib': list(TARGET_CALIB_RANGE),
                'holdout': list(TARGET_HOLDOUT_RANGE),
                'seen_sequence_weight': float(VARIANT_SPECS[variant]['seen_sequence_weight']),
                'target_05_weight': float(VARIANT_SPECS[variant]['target_05_weight']),
            } for variant in VARIANT_NAMES},
            'training_set': '4 seen train + target 05 train [1,350] (identical for both variants)',
            'calibration_set': '4 seen calib + target 05 calib [351,500] (same for both variants)',
            'design_control': 'Both variants use identical splits (seen splits unchanged; 05 train [1,350], 05 calib [351,500], 05 holdout [501,837]), identical architecture, optimizer, epochs, batch size, seed-reset protocol and global pos_weight definition; only seen-sequence replay weight differs (replay2=2.0, replay4=4.0; target 05 weight=1.0 in both).',
            'weighted_bce_formula': WEIGHTED_BCE_FORMULA,
            'pos_weight_definition': POS_WEIGHT_DEFINITION,
            'sample_weight_assignment': SAMPLE_WEIGHT_ASSIGNMENT,
            'sample_weight_normalization': SAMPLE_WEIGHT_NORMALIZATION,
            'holdout_used_for_temperature_threshold_model_selection': False,
            'threshold_temperature_rule': THRESHOLD_RULE,
            'target_05_not_previously_unseen': 'MOT17-05 is no longer completely unseen: its train budget and calib [351,500] are used by protocol; only holdout [501,837] is untouched by selection/training.',
        },
        'threshold_rule': {
            'name': THRESHOLD_RULE,
            'protocol_note': '5-sequence macro-F1 rule replaces prior 4-sequence rule because 05 calib [351,500] is included by protocol; 05 holdout [501,837] never used.',
            'primary_head_threshold': 'maximize unweighted mean of per-sequence F1 over the five calib sequences (02/04/09/10 + 05); ties -> higher macro precision, then higher macro recall, then lower threshold on grid [0.05,1.0] step 0.01',
            'primary_raw_threshold': 'same 5-sequence macro-F1 rule applied to raw detector confidence',
            'temperature': 'NLL grid on merged 5-sequence calib only; ties -> closer to 1.0',
            'pooled_f1_controls': 'recorded and evaluated as secondary controls only; not used for primary holdout metrics',
            'predeclared': True,
            'holdout_used_for_selection': False,
        },
        'splits': splits_payload,
        'proposal_matching': {
            'iou_threshold': IOU_THRESHOLD,
            'gt_filter': 'class==1 and mark==1',
            'assignment': 'per-frame confidence-greedy; each GT matched at most once; duplicate/unmatched detections labeled 0 (FP)',
            'matching_level': 'single-frame; no tracking or association',
        },
        'architecture': {variant: architectures[variant] for variant in VARIANT_NAMES},
        'training': training_payload,
        'calibration_selection': {variant: variants_payload[variant]['calibration_selection'] for variant in VARIANT_NAMES},
        'temperature': {variant: variants_payload[variant]['temperature'] for variant in VARIANT_NAMES},
        'threshold': {variant: variants_payload[variant]['threshold'] for variant in VARIANT_NAMES},
        'raw_threshold': {variant: variants_payload[variant]['raw_threshold'] for variant in VARIANT_NAMES},
        'pooled_f1_threshold_control': {variant: variants_payload[variant]['pooled_f1_threshold_control'] for variant in VARIANT_NAMES},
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
                    **({'holdout_segment_robustness_descriptive': variants_payload[variant]['metrics']['per_sequence'][seq]['holdout_segment_robustness_descriptive']} if seq == TARGET_SEQUENCE else {}),
                } for seq in TEST_SEQUENCES
            } for variant in VARIANT_NAMES
        },
        'aggregation': {variant: variants_payload[variant]['metrics']['aggregation'] for variant in VARIANT_NAMES},
        'aggregation_definitions': {
            'groups': {name: list(names) for name, names in GROUP_SPECS.items()},
            'pooled': 'confusion counts summed across group sequences, then precision/recall/F1/accuracy recomputed; AUROC computed on concatenated scores; counts and meta sums pooled',
            'macro': 'unweighted mean of per-sequence metrics across the group sequences',
            'head_auroc_threshold_independent': 'AUROC is rank-based and independent of decision threshold (and invariant to positive temperature scaling); per-sequence values are in per_sequence_metrics and group values in aggregation',
            'primary_threshold_rule': '5-sequence macro F1 (unweighted per-sequence F1 mean) for both head and raw confidence thresholds; temperature by NLL on merged 5-sequence calib',
            'pooled_threshold_control': 'secondary metrics recomputed with pooled-F1-selected thresholds on the merged 5-sequence calib split; primary metrics always use macro-F1 thresholds',
            'target_05_scope': 'MOT17-05 holdout metrics are evaluated only on frames [501,837] (337 frames); raw baseline uses same frame scope',
        },
        'raw_baseline': {
            'note': 'Raw detector confidence baseline uses the same 5-sequence macro-F1 threshold selected on merged calib (with 05 calib [351,500] included); raw threshold and raw holdout metrics are identical across replay2/replay4 and seeds and are verified to match the SHA-verified adapt-wave raw baseline exactly on the same 05 [501,837] scope; target 05 metrics are [501,837] only.',
            'threshold_rule': THRESHOLD_RULE,
            'raw_threshold_by_variant': {variant: variants_payload[variant]['raw_threshold'] for variant in VARIANT_NAMES},
            'target_05_segment_robustness_descriptive': {
                variant: variants_payload[variant]['metrics']['per_sequence'][TARGET_SEQUENCE]['holdout_segment_robustness_descriptive'] for variant in VARIANT_NAMES},
        },
        'target_05_segment_robustness': {
            variant: {
                'note': 'Descriptive front/back half robustness only; same thresholds/temperature reused; not used in gate or model selection.',
                'split_definition': 'front_half=[501,669] (169 frames), back_half=[670,837] (168 frames)',
                'segments': variants_payload[variant]['metrics']['target_05_segment_robustness_descriptive']['segments'],
            } for variant in VARIANT_NAMES
        },
        'comparison_references': {
            'quoted': True,
            'status': 'quoted_from_sha_verified_adapt_aggregate_not_recomputed_in_this_wave',
            'adapt_quoted': QUOTED_ADAPT_BASELINE,
            'frame_scope_caveat': 'Replay 05 metrics cover the same holdout [501,837] (337 frames) and use the same adapt350 splits/calibration protocol, so adapt350 is directly comparable apart from seen-sequence sample weighting; adapt150 used 05 train [1,150] and is quoted as historical context only. Quoted values are SHA-verified against the previous adapt-wave aggregate and were not recomputed in this wave.',
        },
        'gate': gate_seed,
        'contract': dict(CONTRACT),
        'limits': [
            'Target-domain adaptation + seen replay wave: MOT17-05 is not completely held out. Both variants use 05 train [1,350] and 05 calib [351,500] (identical to adapt350); only 05 holdout [501,837] is excluded from training and selection.',
            'Seen-sequence replay weighting changes only the per-example loss weights (replay2 seen weight 2.0, replay4 seen weight 4.0; target 05 weight 1.0 both); weighted BCE is normalized per minibatch by the sum of sample weights; pos_weight is still computed globally from the merged unweighted train labels; no dropout or other regularization/optimizer/epoch change is introduced.',
            'Only two new seeds (439/440) are run per variant on one fixed temporal split; seed mean/range is descriptive, not a confidence interval; no repeated splits, bootstrap, or cross-seed statistical test is performed.',
            '05 holdout metrics cover only [501,837] (337 frames); quoted adapt150/adapt350 values come from a SHA-verified previous aggregate and were not recomputed; adapt350 is protocol-aligned with replay2/replay4 except seen-sequence sample weighting, adapt150 differs in target train budget [1,150] and is historical context only.',
            'Raw detector baseline uses raw detector confidence with the 5-sequence macro-F1 threshold selected on merged calib including 05 calib [351,500]; it is a per-proposal confidence baseline, not a full tracking baseline; it was recomputed in this wave and must match the adapt-wave raw baseline exactly on the same 05 [501,837] scope.',
            'Thresholds use discrete grid [0.05,1.0] step 0.01 and macro-F1 weights each of the 5 calib sequences equally regardless of proposal count; temperature uses grid [0.5,3.0] 101 points; tie-breaks follow original rule (higher macro precision, then recall, then lower threshold; temperature tie closer to 1.0).',
            'Proposal matching is single-frame IoU>=0.5 confidence-greedy one-to-one GT assignment (class==1 and mark==1); duplicate/unmatched detections are FP; no tracking, association, temporal smoothing, or identity metrics are measured.',
            'MOT17-09-FRCNN has very few negative proposals, so its AUROC estimate is high-variance; interpret alongside counts and raw baseline.',
            'MOT17-05 is 640x480 while fixed1920 constants are used for every sequence; geometry features are resolution-shifted, and no native-resolution branch is trained.',
            'The front/back half split of 05 holdout is a simple descriptive robustness check with the same thresholds/temperature (no reselection); halves are not independent test sets and do not enter the gate or model selection.',
            'Gate is a transparent post-hoc descriptive admission summary for advisory-only research; passing does not authorize release, deployment, Trigger, or execution. No seed or rule is selected to make the gate pass.',
            'The predeclared adapt350_forgetting_mitigated hypothesis is recorded separately from the gate; passing it does not override the gate admission label, and failing it does not by itself fail the gate.',
            'The calibration head is advisory-only and effect-free; no execution path is invoked by this training/evaluation wave.',
            'Timing and latency are single-run measurements on the assigned GPUHub device, batch 1 for latency; they are not performance benchmarks and were not aggregated across repeated runs.',
            'Raw frames, GT annotations, and detector proposal files remain private and are not copied into the repository; they were uploaded only to temporary remote GPUHub /tmp directories and deleted afterward; only hashes, counts, and metrics are recorded. No GitHub publishing is performed by this wave.',
            'Results apply to MOT17 FRCNN proposal classification under this protocol and do not establish generalization to other detectors, datasets, resolutions, tracking metrics, or deployment authorization.',
        ],
        'provenance': {
            'sequences': provenance,
            'raw_files_published': False,
            'private_data_policy': 'gt.txt/det.txt/seqinfo.ini were uploaded only to temporary remote GPUHub /tmp directories and cleaned afterward; only SHA-256 hashes, counts, and metrics are recorded in this artifact. No local absolute paths are recorded.',
            'checkpoints': checkpoint_meta,
            'reference_artifact_sha256': {
                'previous_adapt_aggregate': PREV_ADAPT_AGG_SHA,
                'previous_adapt_aggregate_path': PREV_ADAPT_AGG_PATH,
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
    result_path = out_dir / 'result.json'
    result_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')

    summary = {
        'schema': SCHEMA,
        'seed': int(seed),
        'normalization': NORMALIZATION,
        'threshold_rule': THRESHOLD_RULE,
        'checkpoints': {
            variant: {
                'file': checkpoint_meta[variant]['file'],
                'bytes': checkpoint_meta[variant]['bytes'],
                'sha256': checkpoint_meta[variant]['sha256'],
            } for variant in VARIANT_NAMES
        },
        'temperature': payload['temperature'],
        'threshold': payload['threshold'],
        'raw_threshold': payload['raw_threshold'],
        'pooled_f1_threshold_control': payload['pooled_f1_threshold_control'],
        'per_sequence': {
            variant: {
                seq: {
                    'evaluated_frames': variants_payload[variant]['metrics']['per_sequence'][seq]['evaluated_frames'],
                    'head': {k: variants_payload[variant]['metrics']['per_sequence'][seq]['head'][k] for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold')},
                    'raw_detector_baseline': {k: variants_payload[variant]['metrics']['per_sequence'][seq]['raw_detector_baseline'][k] for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold')},
                } for seq in TEST_SEQUENCES
            } for variant in VARIANT_NAMES
        },
        'target_05_segment_robustness': payload['target_05_segment_robustness'],
        'aggregation': {
            variant: {
                group: {
                    'head': {
                        'pooled': {k: aggregation_v['pooled']['head'][k] for k in ('f1', 'auroc')},
                        'macro': {k: aggregation_v['macro']['head'][k] for k in ('f1', 'auroc')},
                    },
                    'raw_detector_baseline': {
                        'pooled': {k: aggregation_v['pooled']['raw_detector_baseline'][k] for k in ('f1', 'auroc')},
                        'macro': {k: aggregation_v['macro']['raw_detector_baseline'][k] for k in ('f1', 'auroc')},
                    },
                } for group, aggregation_v in payload['aggregation'][variant].items()
            } for variant in VARIANT_NAMES
        },
        'gate_seed_level': payload['gate'],
        'determinism': payload['determinism'],
        'timing': payload['timing'],
        'device': payload['device'],
        'device_info': payload['device_info'],
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
    return payload


def build_parser():
    ap = argparse.ArgumentParser(description='MOT17 multi-sequence detector-proposal calibration target-domain adaptation + seen replay wave (replay2/replay4, seeds 439/440): large_macro MLP 7->64->32->1, fixed1920, sample-weighted BCE with seen weights 2.0/4.0 and target 05 weight 1.0, 5-sequence macro-F1 threshold rule, common 05 holdout [501,837]')
    ap.add_argument('--data-root', type=Path, required=True)
    ap.add_argument('--out', type=Path, required=True)
    ap.add_argument('--seed', type=int, default=439)
    ap.add_argument('--device', default='cuda:0')
    ap.add_argument('--epochs', type=int, default=80)
    ap.add_argument('--batch-size', type=int, default=512)
    return ap


def main():
    args = build_parser().parse_args()
    if args.epochs < 1:
        raise SystemExit('--epochs must be >= 1')
    if args.batch_size < 1:
        raise SystemExit('--batch-size must be >= 1')
    run(args.data_root, args.out, args.seed, args.device, args.epochs, args.batch_size)


if __name__ == '__main__':
    main()
