from __future__ import annotations

import argparse
import configparser
import csv
import hashlib
import json
import time
from collections import defaultdict
from pathlib import Path

import numpy as np
import torch
from torch import nn

SCHEMA = 'hyperreactor.mot17.proposal-calibration-transfer/1'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
IMAGE_WIDTH = 1920.0
IMAGE_HEIGHT = 1080.0
IOU_THRESHOLD = 0.5
SEQUENCE_NAMES = ['MOT17-04-FRCNN', 'MOT17-05-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
SAME_RESOLUTION_SEQUENCES = ['MOT17-04-FRCNN', 'MOT17-09-FRCNN', 'MOT17-10-FRCNN']
EXPECTED_SEQINFO = {
    'MOT17-04-FRCNN': {'frame_count': 1050, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-05-FRCNN': {'frame_count': 837, 'imWidth': 640, 'imHeight': 480},
    'MOT17-09-FRCNN': {'frame_count': 525, 'imWidth': 1920, 'imHeight': 1080},
    'MOT17-10-FRCNN': {'frame_count': 654, 'imWidth': 1920, 'imHeight': 1080},
}
CORE_METRIC_KEYS = [
    'precision', 'recall', 'f1', 'accuracy', 'auroc',
    'tp', 'fp', 'fn', 'tn', 'threshold',
    'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall',
]
LATENCY_KEYS = ['p50_ms_head_only', 'p95_ms_head_only', 'p99_ms_head_only']
REFERENCE_LABELS = ['precision', 'recall', 'f1', 'accuracy', 'auroc']
LATENCY_SAMPLES = 300
LATENCY_WARMUP = 50
LATENCY_BATCH_SIZE = 1
PREDICT_BATCH_SIZE = 8192
CONTRACT = {
    'execution_authorized': False,
    'effect_invoked': False,
    'effect_free': True,
    'receipt_order_strict': True,
    'statuses': ['suggestion', 'defer', 'abstain'],
    'advisory_only': True,
}
KNOWN_02_HOLDOUT = {
    'source': 'Published MOT17 proposal calibration wave aggregate (seed mean over seeds 421/422)',
    'source_artifact': 'artifacts/MOT17-PROPOSAL-CALIBRATION-WAVE-20270102/aggregate.json',
    'source_scope': 'MOT17-02-FRCNN same-sequence temporal holdout frames 401-600; mean_metrics and mean_raw_detector_baseline',
    'head': {
        'precision': 0.9446697826810015,
        'recall': 0.9848552338530068,
        'f1': 0.9643439460711298,
        'accuracy': 0.9384875846501128,
        'auroc': 0.933947378354913,
    },
    'raw_detector_baseline': {
        'precision': 0.8617439120188531,
        'recall': 0.97728285077951,
        'f1': 0.9158839490711752,
        'accuracy': 0.8483822422874342,
        'auroc': 0.6050534682938141,
    },
    'quoted_only': True,
    'note': 'Quoted known 02 holdout means; neither reference nor target thresholds are re-selected in this transfer wave.',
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
        'tn': c['tn'],
        'threshold': float(threshold),
        'proposal_count': int(meta['det_boxes']),
        'gt_count': int(meta['gt_boxes']),
        'matched_gt': int(meta['matched_gt']),
        'frame_gt_recall': float(meta['frame_gt_recall']),
    }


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


def discover_seed_dirs(checkpoint_dir):
    root = Path(checkpoint_dir)
    dirs = []
    for child in sorted(root.iterdir()):
        if child.is_dir() and (child / 'result.pt').exists() and (child / 'result.json').exists():
            dirs.append(child)
    if not dirs:
        raise RuntimeError('no seed checkpoint dirs under ' + str(root))
    return dirs


def load_seed(seed_dir, dev):
    meta_path = seed_dir / 'result.json'
    ckpt_path = seed_dir / 'result.pt'
    meta = json.loads(meta_path.read_text(encoding='utf-8'))
    payload = torch.load(str(ckpt_path), map_location=dev, weights_only=True)
    if payload.get('schema') != 'hyperreactor.mot17.proposal-calibration-head/1':
        raise RuntimeError('unexpected checkpoint schema: ' + repr(payload.get('schema')))
    if list(payload.get('feature_names', [])) != FEATURE_NAMES:
        raise RuntimeError('checkpoint feature_names mismatch')
    if meta.get('schema') != 'hyperreactor.mot17.proposal-calibration-head/1':
        raise RuntimeError('unexpected result.json schema: ' + repr(meta.get('schema')))
    seed = int(payload['seed'])
    if seed != int(meta['seed']):
        raise RuntimeError('seed mismatch between checkpoint and result.json: ' + str(seed) + ' vs ' + str(meta['seed']))
    selection = meta.get('calibration_selection', {})
    temperature = float(selection.get('temperature', {}).get('selected', meta['training']['temperature']))
    threshold = float(selection.get('head_threshold', {}).get('selected', meta['training']['threshold']))
    raw_threshold = float(selection.get('raw_detector_threshold', {}).get('selected'))
    if abs(temperature - float(payload['temperature'])) > 1e-12:
        raise RuntimeError('temperature mismatch between checkpoint and result.json')
    if abs(threshold - float(payload['threshold'])) > 1e-12:
        raise RuntimeError('threshold mismatch between checkpoint and result.json')
    if abs(temperature - float(meta['training']['temperature'])) > 1e-12:
        raise RuntimeError('temperature mismatch between result.json selection and training block')
    if abs(threshold - float(meta['training']['threshold'])) > 1e-12:
        raise RuntimeError('threshold mismatch between result.json selection and training block')
    if selection.get('holdout_used_for_selection') is not False:
        raise RuntimeError('prior result.json does not confirm holdout_used_for_selection=false')
    model = ProposalCalibrator(len(FEATURE_NAMES)).to(dev)
    model.load_state_dict(payload['state_dict'])
    model.eval()
    info = {
        'seed': seed,
        'temperature': temperature,
        'threshold': threshold,
        'raw_threshold': raw_threshold,
        'checkpoint_schema': payload.get('schema'),
        'checkpoint_sha256': sha256_file(ckpt_path),
        'pretrained_result_json_sha256': sha256_file(meta_path),
        'source_sequence': meta.get('sequence'),
        'source': 'MOT17-02-FRCNN proposal calibration head (prior wave); temperature/threshold/raw_threshold taken from its 02 calib selection',
        'temperature_selection_split': 'MOT17-02-FRCNN calib (prior wave); not re-selected on target sequences',
        'threshold_selection_split': 'MOT17-02-FRCNN calib (prior wave); not re-selected on target sequences',
    }
    return model, info


def predict_probs(model, X, temperature, dev, batch_size=PREDICT_BATCH_SIZE):
    parts = []
    with torch.inference_mode():
        for start in range(0, len(X), batch_size):
            xb = torch.from_numpy(X[start:start + batch_size]).to(dev)
            parts.append(model(xb).detach().cpu().numpy().astype(np.float64))
    logits = np.concatenate(parts) if parts else np.zeros((0,), dtype=np.float64)
    return sigmoid(logits / float(temperature))


def measure_latency_ms(model, dev):
    '''Head-only latency: batch-size-1 forward pass, synchronized per call on CUDA.'''
    probe = torch.zeros((LATENCY_BATCH_SIZE, len(FEATURE_NAMES)), dtype=torch.float32, device=dev)
    with torch.inference_mode():
        for _ in range(LATENCY_WARMUP):
            model(probe)
    if dev.type == 'cuda':
        torch.cuda.synchronize()
    lat_ms = []
    with torch.inference_mode():
        for _ in range(LATENCY_SAMPLES):
            if dev.type == 'cuda':
                torch.cuda.synchronize()
            t0 = time.perf_counter_ns()
            model(probe)
            if dev.type == 'cuda':
                torch.cuda.synchronize()
            lat_ms.append((time.perf_counter_ns() - t0) / 1e6)
    p50, p95, p99 = (float(v) for v in np.percentile(np.asarray(lat_ms, dtype=np.float64), [50.0, 95.0, 99.0]))
    return {'p50_ms_head_only': p50, 'p95_ms_head_only': p95, 'p99_ms_head_only': p99}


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


def pooled_for_group(group_names, seq_arrays, seeds, seed_infos, raw_threshold):
    ys = [seq_arrays[name]['y'] for name in group_names]
    metas = [seq_arrays[name]['meta'] for name in group_names]
    head = {}
    for seed in seeds:
        probs_list = [seq_arrays[name]['probs'][seed] for name in group_names]
        head[seed] = pooled_eval(probs_list, ys, metas, seed_infos[seed]['threshold'])
    raw_confs = [seq_arrays[name]['raw_conf'] for name in group_names]
    raw_base = pooled_eval(raw_confs, ys, metas, raw_threshold)
    raw = {seed: dict(raw_base) for seed in seeds}
    return head, raw


def build_group(group_names, per_sequence, seeds, pooled_head, pooled_raw):
    per_seed = {}
    for seed in seeds:
        head_per_seq = [per_sequence[name]['seeds'][seed]['metrics'] for name in group_names]
        raw_per_seq = [per_sequence[name]['seeds'][seed]['raw_detector_baseline'] for name in group_names]
        macro_head = mean_float_dicts([core_metrics(m) for m in head_per_seq], CORE_METRIC_KEYS)
        macro_raw = mean_float_dicts([core_metrics(m) for m in raw_per_seq], CORE_METRIC_KEYS)
        pooled = core_metrics(pooled_head[seed])
        pooled_raw_metrics = core_metrics(pooled_raw[seed])
        per_seed[seed] = {
            'metrics': {'macro': macro_head, 'pooled': pooled},
            'raw_detector_baseline': {'macro': macro_raw, 'pooled': pooled_raw_metrics},
            'delta_head_minus_raw': {
                'macro': metric_delta(macro_head, macro_raw, CORE_METRIC_KEYS),
                'pooled': metric_delta(pooled, pooled_raw_metrics, CORE_METRIC_KEYS),
            },
        }
    seed_mean = {}
    for branch in ('metrics', 'raw_detector_baseline'):
        seed_mean[branch] = {}
        for agg in ('macro', 'pooled'):
            seed_mean[branch][agg] = mean_float_dicts([per_seed[s][branch][agg] for s in seeds], CORE_METRIC_KEYS)
    seed_mean['delta_head_minus_raw'] = {
        agg: metric_delta(seed_mean['metrics'][agg], seed_mean['raw_detector_baseline'][agg], CORE_METRIC_KEYS)
        for agg in ('macro', 'pooled')
    }
    return {
        'sequences': list(group_names),
        'sequence_count': len(group_names),
        'per_seed': per_seed,
        'seed_mean': seed_mean,
        'aggregation_definition': 'macro = unweighted mean of per-sequence metrics; pooled = confusion counts summed across sequences then metrics recomputed with AUROC on concatenated scores; seed_mean = unweighted mean over seeds 421 and 422.',
    }


def load_reference_02(path):
    if path is None:
        return json.loads(json.dumps(KNOWN_02_HOLDOUT))
    ref = json.loads(Path(path).read_text(encoding='utf-8'))
    for key in ('head', 'raw_detector_baseline'):
        if not isinstance(ref.get(key), dict):
            raise RuntimeError('reference-02 missing ' + key)
        for label in REFERENCE_LABELS:
            if label not in ref[key]:
                raise RuntimeError('reference-02 ' + key + ' missing ' + label)
    return ref


def reference_comparison(target_head, target_raw, reference):
    tgt_h = {k: float(target_head[k]) for k in REFERENCE_LABELS}
    tgt_r = {k: float(target_raw[k]) for k in REFERENCE_LABELS}
    ref_h = {k: float(reference['head'][k]) for k in REFERENCE_LABELS}
    ref_r = {k: float(reference['raw_detector_baseline'][k]) for k in REFERENCE_LABELS}
    return {
        'target_head': tgt_h,
        'target_raw_detector_baseline': tgt_r,
        'reference_head': ref_h,
        'reference_raw_detector_baseline': ref_r,
        'delta_head_minus_reference': {k: tgt_h[k] - ref_h[k] for k in REFERENCE_LABELS},
        'delta_raw_minus_reference': {k: tgt_r[k] - ref_r[k] for k in REFERENCE_LABELS},
    }


def _strip_latency(node):
    if isinstance(node, dict):
        for key in LATENCY_KEYS:
            node.pop(key, None)
        for value in node.values():
            _strip_latency(value)
    elif isinstance(node, list):
        for value in node:
            _strip_latency(value)


def deterministic_view(payload):
    '''Remove wall timings, device label and measured latency from a result payload.'''
    view = json.loads(json.dumps(payload))
    for key in ('timing', 'device', 'determinism'):
        view.pop(key, None)
    _strip_latency(view)
    return view


def deterministic_digest(payload):
    canonical = deterministic_view(payload)
    text = json.dumps(canonical, sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    return hashlib.sha256(text.encode('utf-8')).hexdigest()


def evaluate(checkpoint_dir, sequence_root, out_path, device, reference_path=None):
    started = time.perf_counter()
    started_unix = time.time()
    dev = torch.device(device)
    if dev.type == 'cuda' and not torch.cuda.is_available():
        raise RuntimeError('CUDA requested but torch.cuda.is_available() is false')
    sequence_root = Path(sequence_root)
    seed_infos = {}
    models = {}
    for seed_dir in discover_seed_dirs(checkpoint_dir):
        model, info = load_seed(seed_dir, dev)
        seed_key = str(info['seed'])
        if seed_key in models:
            raise RuntimeError('duplicate seed checkpoint: ' + seed_key)
        models[seed_key] = model
        seed_infos[seed_key] = info
        info['checkpoint_path'] = 'checkpoints/seed' + seed_key + '/result.pt'
        info['pretrained_result_json'] = 'checkpoints/seed' + seed_key + '/result.json'
    seeds = sorted(seed_infos, key=lambda s: int(s))
    if set(seeds) != {'421', '422'}:
        raise RuntimeError('expected exactly seeds 421 and 422, got ' + str(seeds))
    raw_thresholds = sorted(set(round(float(seed_infos[s]['raw_threshold']), 12) for s in seeds))
    if len(raw_thresholds) != 1:
        raise RuntimeError('raw thresholds differ across seeds: ' + str(raw_thresholds))
    raw_threshold = float(seed_infos[seeds[0]]['raw_threshold'])
    if abs(raw_threshold - 0.19) > 1e-9:
        raise RuntimeError('unexpected 02 calib raw threshold: ' + str(raw_threshold))
    reference = load_reference_02(reference_path)

    per_sequence = {}
    seq_arrays = {}
    per_sequence_wall = {}
    for seq_name in SEQUENCE_NAMES:
        seq_dir = sequence_root / seq_name
        for filename in ('gt.txt', 'det.txt', 'seqinfo.ini'):
            if not (seq_dir / filename).exists():
                raise FileNotFoundError('missing ' + seq_name + '/' + filename)
        seq_started = time.perf_counter()
        seqinfo = read_seqinfo(seq_dir / 'seqinfo.ini')
        expected = EXPECTED_SEQINFO[seq_name]
        actual = {
            'frame_count': seqinfo['seqLength'],
            'imWidth': seqinfo['imWidth'],
            'imHeight': seqinfo['imHeight'],
        }
        if actual != expected:
            raise RuntimeError(seq_name + ' seqinfo mismatch: actual=' + str(actual) + ' expected=' + str(expected))
        if seqinfo['name'] and seqinfo['name'] != seq_name:
            raise RuntimeError(seq_name + ' seqinfo name mismatch: ' + repr(seqinfo['name']))
        gt = parse_gt(seq_dir / 'gt.txt')
        det = parse_det(seq_dir / 'det.txt')
        X, y, meta = build_split(det, gt, 1, seqinfo['seqLength'], IOU_THRESHOLD)
        if len(X) == 0:
            raise RuntimeError(seq_name + ' has no proposals')
        if int((y == 1).sum()) == 0 or int((y == 0).sum()) == 0:
            raise RuntimeError(seq_name + ' lacks positive or negative proposals')
        differs = (seqinfo['imWidth'], seqinfo['imHeight']) != (int(IMAGE_WIDTH), int(IMAGE_HEIGHT))
        raw_conf = X[:, 0].astype(np.float64)
        raw_metrics = eval_metrics(raw_conf, y, meta, raw_threshold)
        seed_entries = {}
        seq_probs = {}
        for seed in seeds:
            info = seed_infos[seed]
            probs = predict_probs(models[seed], X, info['temperature'], dev)
            metrics = eval_metrics(probs, y, meta, info['threshold'])
            metrics.update(measure_latency_ms(models[seed], dev))
            seed_entries[seed] = {
                'seed': int(seed),
                'temperature': info['temperature'],
                'threshold': info['threshold'],
                'raw_threshold': raw_threshold,
                'metrics': metrics,
                'raw_detector_baseline': dict(raw_metrics),
            }
            seq_probs[seed] = probs
        seed_mean_metrics = mean_float_dicts([seed_entries[s]['metrics'] for s in seeds], CORE_METRIC_KEYS + LATENCY_KEYS)
        seed_mean_raw = mean_float_dicts([seed_entries[s]['raw_detector_baseline'] for s in seeds], CORE_METRIC_KEYS)
        per_sequence[seq_name] = {
            'sequence': seq_name,
            'source': 'private MOT17 target sequence files: ' + seq_name + '/gt.txt, det.txt, seqinfo.ini',
            'imWidth': seqinfo['imWidth'],
            'imHeight': seqinfo['imHeight'],
            'frameRate': seqinfo['frameRate'],
            'frame_count': seqinfo['seqLength'],
            'evaluated_frames': [1, seqinfo['seqLength']],
            'resolution_differs_from_fixed_training_normalization': differs,
            'normalization': {
                'fixed_training_width': IMAGE_WIDTH,
                'fixed_training_height': IMAGE_HEIGHT,
                'applied_width': IMAGE_WIDTH,
                'applied_height': IMAGE_HEIGHT,
                'native_width': seqinfo['imWidth'],
                'native_height': seqinfo['imHeight'],
                'resolution_domain_shift': differs,
                'note': 'Features are normalized with the fixed 1920x1080 training-script constants, matching the published 02 training script.',
            },
            'proposal_matching': {
                'iou_threshold': IOU_THRESHOLD,
                'gt_filter': 'class==1 and mark==1',
                'assignment': 'per-frame confidence-greedy; each GT matched at most once; duplicate/unmatched detections labeled 0 (FP)',
            },
            'proposal_count': int(meta['det_boxes']),
            'gt_count': int(meta['gt_boxes']),
            'matched_gt': int(meta['matched_gt']),
            'frame_gt_recall': float(meta['frame_gt_recall']),
            'all_frames_meta': meta,
            'seeds': seed_entries,
            'seed_mean': {
                'note': 'Unweighted mean across seeds 421 and 422.',
                'metrics': seed_mean_metrics,
                'raw_detector_baseline': seed_mean_raw,
            },
            'provenance': {
                'gt_sha256': sha256_file(seq_dir / 'gt.txt'),
                'det_sha256': sha256_file(seq_dir / 'det.txt'),
                'seqinfo_sha256': sha256_file(seq_dir / 'seqinfo.ini'),
                'files': {
                    'gt.txt': seq_name + '/gt.txt',
                    'det.txt': seq_name + '/det.txt',
                    'seqinfo.ini': seq_name + '/seqinfo.ini',
                },
            },
        }
        seq_arrays[seq_name] = {
            'X': X,
            'y': y,
            'meta': meta,
            'raw_conf': raw_conf,
            'probs': seq_probs,
        }
        per_sequence_wall[seq_name] = float(time.perf_counter() - seq_started)

    group_specs = {
        'same_resolution_1920x1080': SAME_RESOLUTION_SEQUENCES,
        'all_sequences': SEQUENCE_NAMES,
    }
    groups = {}
    for group_name, names in group_specs.items():
        pooled_head, pooled_raw = pooled_for_group(names, seq_arrays, seeds, seed_infos, raw_threshold)
        groups[group_name] = build_group(names, per_sequence, seeds, pooled_head, pooled_raw)

    seq05 = 'MOT17-05-FRCNN'
    seq05_seed_mean = per_sequence[seq05]['seed_mean']
    pooled_head_05, pooled_raw_05 = pooled_for_group([seq05], seq_arrays, seeds, seed_infos, raw_threshold)
    domain_shift = {
        'sequence': seq05,
        'imWidth': per_sequence[seq05]['imWidth'],
        'imHeight': per_sequence[seq05]['imHeight'],
        'frame_count': per_sequence[seq05]['frame_count'],
        'normalization': per_sequence[seq05]['normalization'],
        'seed_mean': seq05_seed_mean,
        'per_seed': {s: {
            'metrics': per_sequence[seq05]['seeds'][s]['metrics'],
            'raw_detector_baseline': per_sequence[seq05]['seeds'][s]['raw_detector_baseline'],
            'delta_head_minus_raw': metric_delta(core_metrics(per_sequence[seq05]['seeds'][s]['metrics']), core_metrics(per_sequence[seq05]['seeds'][s]['raw_detector_baseline']), CORE_METRIC_KEYS),
        } for s in seeds},
        'pooled_seed_mean': {
            'metrics': mean_float_dicts([core_metrics(pooled_head_05[s]) for s in seeds], CORE_METRIC_KEYS),
            'raw_detector_baseline': mean_float_dicts([core_metrics(pooled_raw_05[s]) for s in seeds], CORE_METRIC_KEYS),
        },
        'delta_head_minus_raw_seed_mean': metric_delta(seq05_seed_mean['metrics'], seq05_seed_mean['raw_detector_baseline'], CORE_METRIC_KEYS),
        'delta_vs_same_resolution_seed_mean': {
            'note': 'MOT17-05 seed-mean metrics minus same-resolution (04/09/10) group seed-mean macro metrics; negative indicates degradation.',
            'metrics': metric_delta(seq05_seed_mean['metrics'], groups['same_resolution_1920x1080']['seed_mean']['metrics']['macro'], CORE_METRIC_KEYS),
            'raw_detector_baseline': metric_delta(seq05_seed_mean['raw_detector_baseline'], groups['same_resolution_1920x1080']['seed_mean']['raw_detector_baseline']['macro'], CORE_METRIC_KEYS),
        },
    }

    all_sm = groups['all_sequences']['seed_mean']
    same_sm = groups['same_resolution_1920x1080']['seed_mean']
    comparison = {
        'reference': reference,
        'note': '02 holdout values are quoted from the prior published wave (see reference.source_scope); they were not recomputed in this wave and target sequences are not used to select temperature or thresholds. Delta = target minus 02 holdout.',
        'all_sequences_seed_mean': {
            'macro': reference_comparison(all_sm['metrics']['macro'], all_sm['raw_detector_baseline']['macro'], reference),
            'pooled': reference_comparison(all_sm['metrics']['pooled'], all_sm['raw_detector_baseline']['pooled'], reference),
        },
        'same_resolution_1920x1080_seed_mean': {
            'macro': reference_comparison(same_sm['metrics']['macro'], same_sm['raw_detector_baseline']['macro'], reference),
            'pooled': reference_comparison(same_sm['metrics']['pooled'], same_sm['raw_detector_baseline']['pooled'], reference),
        },
        'sequence_05_640x480_seed_mean': reference_comparison(seq05_seed_mean['metrics'], seq05_seed_mean['raw_detector_baseline'], reference),
    }

    payload = {
        'schema': SCHEMA,
        'source': 'MOT17 target detector proposals (det.txt) and GT annotations (gt.txt) for 4 FRCNN sequences; checkpoints trained on MOT17-02-FRCNN only',
        'sequence_list': list(SEQUENCE_NAMES),
        'seed_checkpoints': {s: dict(seed_infos[s]) for s in seeds},
        'evaluation_protocol': {
            'feature_names': FEATURE_NAMES,
            'normalization': {
                'width': IMAGE_WIDTH,
                'height': IMAGE_HEIGHT,
                'fixed_training_constants': True,
                'note': 'Applied to all target sequences unchanged even when native seqinfo resolution differs.',
            },
            'proposal_matching': {
                'iou_threshold': IOU_THRESHOLD,
                'gt_filter': 'class==1 and mark==1',
                'assignment': 'per-frame confidence-greedy; each GT matched at most once; duplicate/unmatched detections labeled 0 (FP)',
            },
            'threshold_policy': {
                'temperature': {s: seed_infos[s]['temperature'] for s in seeds},
                'head_threshold': {s: seed_infos[s]['threshold'] for s in seeds},
                'raw_detector_threshold': raw_threshold,
                'source': 'MOT17-02-FRCNN calib split selection in prior wave result.json (seed 421: T=1.575 thr=0.26; seed 422: T=1.825 thr=0.29; raw thr=0.19)',
                'target_sequence_reselection': False,
                'holdout_used_for_selection': False,
            },
            'metric_definitions': {
                'confusion': 'prediction = score >= threshold; tp/fp/fn/tn over all proposals of all frames in the sequence',
                'auroc': 'rank-based AUROC over all proposals in the sequence (or concatenated group for pooled)',
                'frame_gt_recall': 'matched_gt / gt_count (fraction of GT boxes matched by at least one proposal)',
                'latency': 'head-only batch-size-1 forward pass, warmup 50, samples 300, synchronized per call on CUDA',
            },
        },
        'sequences': [per_sequence[name] for name in SEQUENCE_NAMES],
        'seed_mean': {
            'note': 'Unweighted mean across seeds 421 and 422. Per-sequence entries average numeric metric dicts; group entries reproduce aggregation seed_mean.',
            'per_sequence': {name: per_sequence[name]['seed_mean'] for name in SEQUENCE_NAMES},
            'same_resolution_1920x1080': groups['same_resolution_1920x1080']['seed_mean'],
            'all_sequences': groups['all_sequences']['seed_mean'],
        },
        'aggregation': {
            'note': 'macro = unweighted mean of per-sequence metrics; pooled = confusion counts summed then metrics recomputed with AUROC on concatenated scores; seed_mean = unweighted mean over seeds 421 and 422.',
            'same_resolution_1920x1080': groups['same_resolution_1920x1080'],
            'all_sequences': groups['all_sequences'],
            'domain_shift_05_640x480': domain_shift,
        },
        'comparison_02_holdout': comparison,
        'contract': dict(CONTRACT),
        'limitations': [
            'Features are normalized with the fixed 1920x1080 image size from the published training script; target seqinfo is recorded per sequence and MOT17-05-FRCNN is natively 640x480, so its geometry features are resolution-shifted while 04/09/10 are natively 1920x1080.',
            'Temperature and decision thresholds are transferred from the MOT17-02-FRCNN 02 calib selection (seed 421: temperature=1.575, head_threshold=0.26; seed 422: temperature=1.825, head_threshold=0.29; raw detector threshold=0.19); no threshold or temperature was re-selected on target sequences.',
            'Proposal matching is single-frame IoU>=0.5 with confidence-greedy one-to-one GT assignment; duplicate/unmatched detections are labeled FP. Results do not establish tracking or association performance.',
            'The calibration head is advisory-only and effect-free; it cannot grant Trigger or execution permission, and no execution path is invoked by this evaluation.',
            'Raw frames, ground-truth annotations and detector proposal files remain private; only hashes, counts and aggregate metrics are written to this result.',
            'MOT17-02 holdout numbers are quoted from the prior published wave for comparison only and were not recomputed on target sequences in this wave.',
            'Cross-sequence transfer metrics are single-frame proposal classification metrics over all frames of each target sequence; no target-sequence calibration or fine-tuning is performed.',
        ],
        'provenance': {
            'raw_annotation_files': {name: per_sequence[name]['provenance'] for name in SEQUENCE_NAMES},
            'seed_checkpoints': {s: {
                'checkpoint_path': seed_infos[s]['checkpoint_path'],
                'checkpoint_sha256': seed_infos[s]['checkpoint_sha256'],
                'result_json_path': seed_infos[s]['pretrained_result_json'],
                'result_json_sha256': seed_infos[s]['pretrained_result_json_sha256'],
                'source_sequence': seed_infos[s]['source_sequence'],
            } for s in seeds},
            'raw_files_published': False,
        },
        'timing': {
            'wall_seconds_total': float(time.perf_counter() - started),
            'started_unix': float(started_unix),
            'finished_unix': float(time.time()),
            'per_sequence_wall_seconds': per_sequence_wall,
            'latency_ms_head_only': {
                'samples': LATENCY_SAMPLES,
                'warmup': LATENCY_WARMUP,
                'batch_size': LATENCY_BATCH_SIZE,
                'includes_cuda_sync': dev.type == 'cuda',
                'placement': 'per sequence and per seed in sequences[].seeds[].metrics and sequences[].seed_mean.metrics',
            },
            'evaluated_sequences': len(SEQUENCE_NAMES),
            'evaluated_seeds': len(seeds),
        },
        'device': str(dev),
    }
    payload['determinism'] = {
        'canonical_sha256': deterministic_digest(payload),
        'canonicalization': 'json.dumps(sort_keys=True, separators=(comma, colon), ensure_ascii=False) of deterministic_view(payload)',
        'excluded_nondeterministic_fields': [
            'timing',
            'device',
            'determinism',
            'sequences[].seeds[].metrics.p50_ms_head_only',
            'sequences[].seeds[].metrics.p95_ms_head_only',
            'sequences[].seeds[].metrics.p99_ms_head_only',
            'sequences[].seed_mean.metrics.p50_ms_head_only',
            'sequences[].seed_mean.metrics.p95_ms_head_only',
            'sequences[].seed_mean.metrics.p99_ms_head_only',
        ],
        'note': 'deterministic_view removes timing/device/determinism and measured latency fields before hashing; two GPUs running this script must produce the same canonical_sha256.',
    }
    out_path = Path(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')

    def _summary_metrics(metrics):
        return {k: metrics[k] for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'tp', 'fp', 'fn', 'tn', 'threshold', 'proposal_count', 'gt_count', 'matched_gt', 'frame_gt_recall')}

    summary = {
        'schema': SCHEMA,
        'seeds': {s: {
            'temperature': seed_infos[s]['temperature'],
            'threshold': seed_infos[s]['threshold'],
            'raw_threshold': seed_infos[s]['raw_threshold'],
            'checkpoint_sha256': seed_infos[s]['checkpoint_sha256'],
        } for s in seeds},
        'sequences': {name: {
            'imWidth': per_sequence[name]['imWidth'],
            'imHeight': per_sequence[name]['imHeight'],
            'frame_count': per_sequence[name]['frame_count'],
            'resolution_differs_from_fixed_training_normalization': per_sequence[name]['resolution_differs_from_fixed_training_normalization'],
            'seed_mean_metrics': _summary_metrics(per_sequence[name]['seed_mean']['metrics']),
            'seed_mean_raw_detector_baseline': _summary_metrics(per_sequence[name]['seed_mean']['raw_detector_baseline']),
        } for name in SEQUENCE_NAMES},
        'aggregation': {
            'same_resolution_1920x1080_seed_mean': {
                'metrics_macro': _summary_metrics(groups['same_resolution_1920x1080']['seed_mean']['metrics']['macro']),
                'metrics_pooled': _summary_metrics(groups['same_resolution_1920x1080']['seed_mean']['metrics']['pooled']),
                'raw_macro': _summary_metrics(groups['same_resolution_1920x1080']['seed_mean']['raw_detector_baseline']['macro']),
                'raw_pooled': _summary_metrics(groups['same_resolution_1920x1080']['seed_mean']['raw_detector_baseline']['pooled']),
            },
            'all_sequences_seed_mean': {
                'metrics_macro': _summary_metrics(groups['all_sequences']['seed_mean']['metrics']['macro']),
                'metrics_pooled': _summary_metrics(groups['all_sequences']['seed_mean']['metrics']['pooled']),
                'raw_macro': _summary_metrics(groups['all_sequences']['seed_mean']['raw_detector_baseline']['macro']),
                'raw_pooled': _summary_metrics(groups['all_sequences']['seed_mean']['raw_detector_baseline']['pooled']),
            },
        },
        'determinism': {'canonical_sha256': payload['determinism']['canonical_sha256']},
        'timing': {'wall_seconds_total': payload['timing']['wall_seconds_total']},
        'device': payload['device'],
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
    return payload


def build_parser():
    ap = argparse.ArgumentParser()
    ap.add_argument('--checkpoint-dir', type=Path, required=True)
    ap.add_argument('--sequences', type=Path, required=True)
    ap.add_argument('--out', type=Path, required=True)
    ap.add_argument('--device', default='cuda:0')
    ap.add_argument('--reference-02', type=Path, default=None)
    return ap


def main():
    args = build_parser().parse_args()
    evaluate(args.checkpoint_dir, args.sequences, args.out, args.device, args.reference_02)


if __name__ == '__main__':
    main()
