"""MOT17 proposal-calibration low-resolution raw+head fusion evaluation (evaluation-only).

Predeclared evaluation wave: loads the four published adapt-wave checkpoints
(seeds 437/438 x adapt150/adapt350), recomputes member logits on fixed1920 features,
p_m = sigmoid(logit_m / T_m) with each checkpoint stored temperature (no refit), and
p_H = equal-weight mean of the four member probabilities (identical definition to the
published ensemble4).  Seen 1920x1080 sequences (MOT17-02/04/09/10) use p_H with the
fixed ensemble4 threshold 0.28 (recomputed on merged five-sequence calib in this run).
MOT17-05 (640x480) uses the fusion score s_w = w * p_H + (1 - w) * raw_conf, where
raw_conf is exactly the raw detector confidence column 0 of the fixed1920 feature
matrix fed to the MLP (same rows and order as proposal matching).  Primary w = 0.5;
its threshold is selected on MOT17-05 calib [351,500] only over 0.05..0.99 step 0.01
by per-proposal F1 (ties: higher precision, higher recall, lower threshold), then
frozen on holdout [501,837].  w = 0.25 and 0.75 are descriptive secondary only.
The whole two-branch strategy is the single gate/hypothesis evaluation object.
This script never trains, never fits temperatures, never fits a fusion model,
never writes checkpoints and never mutates manifests.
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

SCHEMA = 'hyperreactor.mot17.proposal-calibration-lowres-fusion-eval.result/1'
WAVE = 'MOT17-PROPOSAL-CALIBRATION-LOWRES-FUSION-EVAL-WAVE-20270102'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
IOU_THRESHOLD = 0.5
FIXED_WIDTH = 1920.0
FIXED_HEIGHT = 1080.0
NORMALIZATION = 'fixed1920'
THRESHOLD_RULE_MERGED = 'macro_f1_calib_5seq'
THRESHOLD_RULE_05 = 'per_proposal_f1_05_calib_grid_0.05_to_0.99'
ENSEMBLE4_THRESHOLD_PREDECLARED = 0.28
RAW_THRESHOLD_PREDECLARED = 0.62
THRESHOLD_GRID_MERGED = np.round(np.arange(0.05, 1.0 + 0.005, 0.01), 4)
THRESHOLD_GRID_05 = np.round(0.05 + 0.01 * np.arange(95), 4)
PRIMARY_WEIGHT = 0.5
FUSION_WEIGHTS = [0.25, 0.5, 0.75]
PRIMARY_WEIGHT_KEY = 'w0.50'
OBJECT_KEY = 'lowres_raw_head_fusion_bridge_strategy_primary_w0.5'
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

QUOTED_REFERENCES = {
    'source_prior_ensemble_aggregate': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102/aggregate.json',
    'source_prior_ensemble_aggregate_sha256': '6fd37ecbcd83c4b2b385533588514cdddcf5f474f5a32d7979a8a2cd7672bf00',
    'source_prior_ensemble_result_a': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-WAVE-20270102/mot17-target-presence-wide-gpuhub-a-20270101/result.json',
    'source_prior_ensemble_result_a_sha256': '6d8d42eced1703581933f7fbcd55230db91f3d003a09fd00e6a94daf59d1a492',
    'source_adapt_aggregate': 'artifacts/MOT17-PROPOSAL-CALIBRATION-ADAPT-WAVE-20270102/aggregate.json',
    'source_adapt_aggregate_sha256': 'ce3aa64a3f985baa774cc4370b0025a1b997aec7167e5a90196cb815e21976b5',
    'public_evidence_path': 'research/duplex/hyperreactor/evidence/mot17-proposal-calibration-adapt-20270102.json',
    'public_evidence_sha256': '3e9f997e1f3f30648ec81fcb5ddc0712958ad7dd1e3cbf0dce80067029548ca2',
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

# Expected per-sequence holdout metrics of directly related published objects,
# copied verbatim (numbers only) from the SHA-256-verified prior ensemble aggregate.
# They are used as hard in-run reproductions checks, never as inputs to any score.
# The local orchestrator additionally asserts every row directly against its own
# separately loaded copy of that prior aggregate source file.
EXPECTED_PRIOR_METRICS = {
      "raw_holdout": {
        "MOT17-02-FRCNN": {
          "precision": 0.8769676884838442,
          "recall": 0.9429844097995546,
          "f1": 0.9087787078772269,
          "accuracy": 0.8401053423626788,
          "auroc": 0.6050534682938141,
          "tp": 2117,
          "fp": 297,
          "fn": 128,
          "tn": 116,
          "threshold": 0.62,
          "proposal_count": 2658,
          "gt_count": 6506,
          "matched_gt": 2245,
          "frame_gt_recall": 0.3450660928373809
        },
        "MOT17-04-FRCNN": {
          "precision": 0.9292619665173308,
          "recall": 0.987719298245614,
          "f1": 0.9575993196452437,
          "accuracy": 0.9187805445659762,
          "auroc": 0.4763810993281249,
          "tp": 3941,
          "fp": 300,
          "fn": 49,
          "tn": 7,
          "threshold": 0.62,
          "proposal_count": 4297,
          "gt_count": 7462,
          "matched_gt": 3990,
          "frame_gt_recall": 0.5347091932457786
        },
        "MOT17-09-FRCNN": {
          "precision": 1,
          "recall": 0.9574468085106383,
          "f1": 0.9782608695652174,
          "accuracy": 0.9578059071729957,
          "auroc": 0.9829787234042553,
          "tp": 450,
          "fp": 0,
          "fn": 20,
          "tn": 4,
          "threshold": 0.62,
          "proposal_count": 474,
          "gt_count": 781,
          "matched_gt": 470,
          "frame_gt_recall": 0.6017925736235595
        },
        "MOT17-10-FRCNN": {
          "precision": 0.8108989287377736,
          "recall": 0.9709983268265476,
          "f1": 0.883756345177665,
          "accuracy": 0.8031800601633003,
          "auroc": 0.6504075357559882,
          "tp": 1741,
          "fp": 406,
          "fn": 52,
          "tn": 128,
          "threshold": 0.62,
          "proposal_count": 2327,
          "gt_count": 2718,
          "matched_gt": 1793,
          "frame_gt_recall": 0.6596762325239146
        },
        "MOT17-05-FRCNN": {
          "precision": 0.9820954907161804,
          "recall": 0.9349747474747475,
          "f1": 0.9579560155239328,
          "accuracy": 0.9220623501199041,
          "auroc": 0.9399726430976431,
          "tp": 1481,
          "fp": 27,
          "fn": 103,
          "tn": 57,
          "threshold": 0.62,
          "proposal_count": 1668,
          "gt_count": 2798,
          "matched_gt": 1584,
          "frame_gt_recall": 0.5661186561829878
        }
      },
      "ensemble4_holdout": {
        "MOT17-02-FRCNN": {
          "precision": 0.9781054512957998,
          "recall": 0.9750556792873051,
          "f1": 0.9765781842516171,
          "accuracy": 0.9604966139954854,
          "auroc": 0.9801787129860815,
          "tp": 2189,
          "fp": 49,
          "fn": 56,
          "tn": 364,
          "threshold": 0.28,
          "proposal_count": 2658,
          "gt_count": 6506,
          "matched_gt": 2245,
          "frame_gt_recall": 0.3450660928373809
        },
        "MOT17-04-FRCNN": {
          "precision": 0.999247554552295,
          "recall": 0.9984962406015038,
          "f1": 0.9988717562993608,
          "accuracy": 0.9979055154759134,
          "auroc": 0.9999420375041839,
          "tp": 3984,
          "fp": 3,
          "fn": 6,
          "tn": 304,
          "threshold": 0.28,
          "proposal_count": 4297,
          "gt_count": 7462,
          "matched_gt": 3990,
          "frame_gt_recall": 0.5347091932457786
        },
        "MOT17-09-FRCNN": {
          "precision": 1,
          "recall": 0.9872340425531915,
          "f1": 0.9935760171306209,
          "accuracy": 0.9873417721518988,
          "auroc": 0.9952127659574468,
          "tp": 464,
          "fp": 0,
          "fn": 6,
          "tn": 4,
          "threshold": 0.28,
          "proposal_count": 474,
          "gt_count": 781,
          "matched_gt": 470,
          "frame_gt_recall": 0.6017925736235595
        },
        "MOT17-10-FRCNN": {
          "precision": 0.8668407310704961,
          "recall": 0.9258226436140546,
          "f1": 0.895361380798274,
          "accuracy": 0.8332617103566824,
          "auroc": 0.8821310924088893,
          "tp": 1660,
          "fp": 255,
          "fn": 133,
          "tn": 279,
          "threshold": 0.28,
          "proposal_count": 2327,
          "gt_count": 2718,
          "matched_gt": 1793,
          "frame_gt_recall": 0.6596762325239146
        },
        "MOT17-05-FRCNN": {
          "precision": 0.9689826302729528,
          "recall": 0.9861111111111112,
          "f1": 0.9774718397997496,
          "accuracy": 0.9568345323741008,
          "auroc": 0.8914667508417509,
          "tp": 1562,
          "fp": 50,
          "fn": 22,
          "tn": 34,
          "threshold": 0.28,
          "proposal_count": 1668,
          "gt_count": 2798,
          "matched_gt": 1584,
          "frame_gt_recall": 0.5661186561829878
        }
      },
      "members_holdout": {
        "seed437_adapt150": {
          "MOT17-02-FRCNN": {
            "precision": 0.9475908706677938,
            "recall": 0.9986636971046771,
            "f1": 0.9724571676425937,
            "accuracy": 0.9522197140707299,
            "auroc": 0.983090753193807,
            "tp": 2242,
            "fp": 124,
            "fn": 3,
            "tn": 289,
            "threshold": 0.21,
            "proposal_count": 2658,
            "gt_count": 6506,
            "matched_gt": 2245,
            "frame_gt_recall": 0.3450660928373809
          },
          "MOT17-04-FRCNN": {
            "precision": 0.9982486865148862,
            "recall": 1,
            "f1": 0.9991235758106924,
            "accuracy": 0.998370956481266,
            "auroc": 0.9998963206060755,
            "tp": 3990,
            "fp": 7,
            "fn": 0,
            "tn": 300,
            "threshold": 0.21,
            "proposal_count": 4297,
            "gt_count": 7462,
            "matched_gt": 3990,
            "frame_gt_recall": 0.5347091932457786
          },
          "MOT17-09-FRCNN": {
            "precision": 0.9935483870967742,
            "recall": 0.9829787234042553,
            "f1": 0.9882352941176469,
            "accuracy": 0.9767932489451476,
            "auroc": 0.9787234042553191,
            "tp": 462,
            "fp": 3,
            "fn": 8,
            "tn": 1,
            "threshold": 0.21,
            "proposal_count": 474,
            "gt_count": 781,
            "matched_gt": 470,
            "frame_gt_recall": 0.6017925736235595
          },
          "MOT17-10-FRCNN": {
            "precision": 0.832603406326034,
            "recall": 0.9542665923034022,
            "f1": 0.8892931392931391,
            "accuracy": 0.816931671680275,
            "auroc": 0.9151005470713198,
            "tp": 1711,
            "fp": 344,
            "fn": 82,
            "tn": 190,
            "threshold": 0.21,
            "proposal_count": 2327,
            "gt_count": 2718,
            "matched_gt": 1793,
            "frame_gt_recall": 0.6596762325239146
          },
          "MOT17-05-FRCNN": {
            "precision": 0.9620330679730558,
            "recall": 0.9917929292929293,
            "f1": 0.9766863537457258,
            "accuracy": 0.9550359712230215,
            "auroc": 0.8104181697931698,
            "tp": 1571,
            "fp": 62,
            "fn": 13,
            "tn": 22,
            "threshold": 0.21,
            "proposal_count": 1668,
            "gt_count": 2798,
            "matched_gt": 1584,
            "frame_gt_recall": 0.5661186561829878
          }
        },
        "seed437_adapt350": {
          "MOT17-02-FRCNN": {
            "precision": 0.9581355200690548,
            "recall": 0.9888641425389755,
            "f1": 0.9732573432704954,
            "accuracy": 0.9541008276899925,
            "auroc": 0.9791799910481727,
            "tp": 2220,
            "fp": 97,
            "fn": 25,
            "tn": 316,
            "threshold": 0.18,
            "proposal_count": 2658,
            "gt_count": 6506,
            "matched_gt": 2245,
            "frame_gt_recall": 0.3450660928373809
          },
          "MOT17-04-FRCNN": {
            "precision": 0.9984962406015038,
            "recall": 0.9984962406015038,
            "f1": 0.9984962406015038,
            "accuracy": 0.9972073539678846,
            "auroc": 0.9992930208256798,
            "tp": 3984,
            "fp": 6,
            "fn": 6,
            "tn": 301,
            "threshold": 0.18,
            "proposal_count": 4297,
            "gt_count": 7462,
            "matched_gt": 3990,
            "frame_gt_recall": 0.5347091932457786
          },
          "MOT17-09-FRCNN": {
            "precision": 0.9957627118644068,
            "recall": 1,
            "f1": 0.9978768577494692,
            "accuracy": 0.9957805907172996,
            "auroc": 0.9989361702127659,
            "tp": 470,
            "fp": 2,
            "fn": 0,
            "tn": 2,
            "threshold": 0.18,
            "proposal_count": 474,
            "gt_count": 781,
            "matched_gt": 470,
            "frame_gt_recall": 0.6017925736235595
          },
          "MOT17-10-FRCNN": {
            "precision": 0.7969104952294411,
            "recall": 0.9782487451199108,
            "f1": 0.8783174762143215,
            "accuracy": 0.7911474000859475,
            "auroc": 0.8093908687759932,
            "tp": 1754,
            "fp": 447,
            "fn": 39,
            "tn": 87,
            "threshold": 0.18,
            "proposal_count": 2327,
            "gt_count": 2718,
            "matched_gt": 1793,
            "frame_gt_recall": 0.6596762325239146
          },
          "MOT17-05-FRCNN": {
            "precision": 0.9650092081031307,
            "recall": 0.9924242424242424,
            "f1": 0.9785247432306257,
            "accuracy": 0.9586330935251799,
            "auroc": 0.8946834415584416,
            "tp": 1572,
            "fp": 57,
            "fn": 12,
            "tn": 27,
            "threshold": 0.18,
            "proposal_count": 1668,
            "gt_count": 2798,
            "matched_gt": 1584,
            "frame_gt_recall": 0.5661186561829878
          }
        },
        "seed438_adapt150": {
          "MOT17-02-FRCNN": {
            "precision": 0.9592367736339983,
            "recall": 0.9853006681514477,
            "f1": 0.972094045264777,
            "accuracy": 0.9522197140707299,
            "auroc": 0.9759174274821099,
            "tp": 2212,
            "fp": 94,
            "fn": 33,
            "tn": 319,
            "threshold": 0.2,
            "proposal_count": 2658,
            "gt_count": 6506,
            "matched_gt": 2245,
            "frame_gt_recall": 0.3450660928373809
          },
          "MOT17-04-FRCNN": {
            "precision": 0.9625422909618173,
            "recall": 0.9982456140350877,
            "f1": 0.9800688976377953,
            "accuracy": 0.9622992785664417,
            "auroc": 0.9974659776477023,
            "tp": 3983,
            "fp": 155,
            "fn": 7,
            "tn": 152,
            "threshold": 0.2,
            "proposal_count": 4297,
            "gt_count": 7462,
            "matched_gt": 3990,
            "frame_gt_recall": 0.5347091932457786
          },
          "MOT17-09-FRCNN": {
            "precision": 0.9978632478632479,
            "recall": 0.9936170212765958,
            "f1": 0.9957356076759062,
            "accuracy": 0.9915611814345991,
            "auroc": 0.9946808510638298,
            "tp": 467,
            "fp": 1,
            "fn": 3,
            "tn": 3,
            "threshold": 0.2,
            "proposal_count": 474,
            "gt_count": 781,
            "matched_gt": 470,
            "frame_gt_recall": 0.6017925736235595
          },
          "MOT17-10-FRCNN": {
            "precision": 0.8594704684317719,
            "recall": 0.9414389291689905,
            "f1": 0.898589299973383,
            "accuracy": 0.8362698753760206,
            "auroc": 0.9026687221007205,
            "tp": 1688,
            "fp": 276,
            "fn": 105,
            "tn": 258,
            "threshold": 0.2,
            "proposal_count": 2327,
            "gt_count": 2718,
            "matched_gt": 1793,
            "frame_gt_recall": 0.6596762325239146
          },
          "MOT17-05-FRCNN": {
            "precision": 0.967881408276714,
            "recall": 0.9892676767676768,
            "f1": 0.9784576959100841,
            "accuracy": 0.9586330935251799,
            "auroc": 0.7682705026455027,
            "tp": 1567,
            "fp": 52,
            "fn": 17,
            "tn": 32,
            "threshold": 0.2,
            "proposal_count": 1668,
            "gt_count": 2798,
            "matched_gt": 1584,
            "frame_gt_recall": 0.5661186561829878
          }
        },
        "seed438_adapt350": {
          "MOT17-02-FRCNN": {
            "precision": 0.98058690744921,
            "recall": 0.9674832962138085,
            "f1": 0.9739910313901345,
            "accuracy": 0.9563581640331076,
            "auroc": 0.9785544416702169,
            "tp": 2172,
            "fp": 43,
            "fn": 73,
            "tn": 370,
            "threshold": 0.26,
            "proposal_count": 2658,
            "gt_count": 6506,
            "matched_gt": 2245,
            "frame_gt_recall": 0.3450660928373809
          },
          "MOT17-04-FRCNN": {
            "precision": 0.993006993006993,
            "recall": 0.9964912280701754,
            "f1": 0.9947460595446586,
            "accuracy": 0.990225738887596,
            "auroc": 0.9982594923791563,
            "tp": 3976,
            "fp": 28,
            "fn": 14,
            "tn": 279,
            "threshold": 0.26,
            "proposal_count": 4297,
            "gt_count": 7462,
            "matched_gt": 3990,
            "frame_gt_recall": 0.5347091932457786
          },
          "MOT17-09-FRCNN": {
            "precision": 1,
            "recall": 0.9829787234042553,
            "f1": 0.9914163090128755,
            "accuracy": 0.9831223628691983,
            "auroc": 0.9957446808510638,
            "tp": 462,
            "fp": 0,
            "fn": 8,
            "tn": 4,
            "threshold": 0.26,
            "proposal_count": 474,
            "gt_count": 781,
            "matched_gt": 470,
            "frame_gt_recall": 0.6017925736235595
          },
          "MOT17-10-FRCNN": {
            "precision": 0.8671328671328671,
            "recall": 0.8990518683770218,
            "f1": 0.8828039430449068,
            "accuracy": 0.8160721959604641,
            "auroc": 0.8437650789274144,
            "tp": 1612,
            "fp": 247,
            "fn": 181,
            "tn": 287,
            "threshold": 0.26,
            "proposal_count": 2327,
            "gt_count": 2718,
            "matched_gt": 1793,
            "frame_gt_recall": 0.6596762325239146
          },
          "MOT17-05-FRCNN": {
            "precision": 0.9790209790209791,
            "recall": 0.9722222222222222,
            "f1": 0.975609756097561,
            "accuracy": 0.9538369304556354,
            "auroc": 0.8889339826839827,
            "tp": 1540,
            "fp": 33,
            "fn": 44,
            "tn": 51,
            "threshold": 0.26,
            "proposal_count": 1668,
            "gt_count": 2798,
            "matched_gt": 1584,
            "frame_gt_recall": 0.5661186561829878
          }
        }
      },
      "ensemble4_threshold": 0.28,
      "raw_threshold": 0.62
    }

GATE_RULE_TEXT = (
    'Transparent post-hoc descriptive gate, predeclared before running, applied to the whole two-branch strategy as a single evaluation object: '
    '(a) MOT17-05 holdout [501,837] F1 >= raw detector F1 (threshold 0.62, same-run recomputed); '
    '(b) MOT17-05 holdout AUROC >= raw detector AUROC; '
    '(c) seen 02/04/09/10 holdout F1 >= raw per sequence; '
    '(d) seen 02/04/09/10 holdout AUROC > raw per sequence (strict); '
    '(e) threshold consistency: the 1920x1080 branch uses the fixed ensemble4 threshold 0.28 (merged five-sequence calib selection recomputed in this run and must equal 0.28), and the 640x480 MOT17-05 branch uses the single primary w=0.5 threshold selected on 05 calib only; there are no seed-level thresholds (p_H is a fixed four-member equal-weight mean), so seed-level threshold range is recorded not-applicable/single-threshold and e=true iff the two branch thresholds satisfy these conditions. '
    'Only if all (a)-(e) pass is the strategy labelled an advisory-comparison candidate; otherwise it is diagnostic_only. No rule changes, no holdout-based selection, no w or threshold cherry-picking.'
)
HYPOTHESIS_TEXT = (
    'lowres_raw_head_fusion_bridge (Primary fusion w=0.50 strategy): '
    '(a) 05 holdout F1 >= raw F1 0.9579560155239328; '
    '(b) 05 holdout AUROC >= raw AUROC 0.9399726430976431; '
    '(c) seen 02/04/09/10 holdout F1 >= raw for each sequence; '
    '(d) seen 02/04/09/10 holdout AUROC > raw for each sequence; '
    '(e) threshold consistency as defined in the gate (1920 branch fixed 0.28 recomputed equal, 05 branch one primary threshold selected on 05 calib; seed-level range not-applicable/single-threshold); '
    '(f) explicitly seen MOT17-10 holdout F1 >= raw 0.883756345177665. '
    'All checks (a)-(f) must pass for hypothesis_supported. If primary w=0.5 fails any check, the verdict is strictly hypothesis_not_supported even if other descriptive w values pass; the full w curve is reported but never changes the primary verdict.'
)
LOCAL_PATH_RE = re.compile(r'(?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s"\x27]*')
REMOTE_PATH_RE = re.compile(r'/tmp/|/home/|\\Users\\')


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


def select_macro_f1_threshold(probs_by_seq, y_by_seq, seq_names, grid=THRESHOLD_GRID_MERGED):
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


def select_05_f1_threshold(probs, y, grid=THRESHOLD_GRID_05):
    y = np.asarray(y, dtype=np.int64)
    probs = np.asarray(probs, dtype=np.float64)
    records = []
    best = None
    best_thr = float(grid[0])
    best_c = None
    for thr in grid:
        c = confusion(probs, y, float(thr))
        rec = {
            'threshold': float(thr),
            'tp': int(c['tp']), 'fp': int(c['fp']), 'fn': int(c['fn']), 'tn': int(c['tn']),
            'precision': float(c['precision']), 'recall': float(c['recall']), 'f1': float(c['f1']),
        }
        records.append(rec)
        key = (c['f1'], c['precision'], c['recall'], -float(thr))
        if best is None or key > best:
            best = key
            best_thr = float(thr)
            best_c = c
    return {
        'selected_threshold': float(best_thr),
        'selected_calib_metrics': {
            'tp': int(best_c['tp']), 'fp': int(best_c['fp']), 'fn': int(best_c['fn']), 'tn': int(best_c['tn']),
            'precision': float(best_c['precision']), 'recall': float(best_c['recall']), 'f1': float(best_c['f1']), 'accuracy': float(best_c['accuracy']),
        },
        'grid': {'min': float(grid[0]), 'max': float(grid[-1]), 'step': 0.01, 'points': int(len(grid))},
        'selection_criterion': 'maximize per-proposal F1 on MOT17-05 calib [351,500] only; ties -> higher precision, then higher recall, then lower threshold',
        'tie_break': ['f1_desc', 'precision_desc', 'recall_desc', 'threshold_asc'],
        'threshold_rule': THRESHOLD_RULE_05,
        'holdout_used_for_selection': False,
        'grid_records': records,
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


def make_ensemble_definition(member_ids):
    return {
        'probability_formula_member': 'p_m = sigmoid(logit_m / T_m), T_m = stored checkpoint temperature, logit_m from fixed1920 7-feature MLP; no member temperature refit',
        'ensemble_probability_formula': 'p_H = (1/M) * sum_m p_m (equal-weight arithmetic mean of the four member probabilities); identical to published ensemble4_mean_prob',
        'member_count': len(member_ids),
        'member_ids': list(member_ids),
        'weights': {m: float(1.0 / len(member_ids)) for m in member_ids},
    }


def weight_key(w):
    return 'w' + format(float(w), '.2f')


def make_fusion_scores(p_h, raw_conf, w):
    p_h = np.asarray(p_h, dtype=np.float64)
    raw_conf = np.asarray(raw_conf, dtype=np.float64)
    if p_h.shape != raw_conf.shape:
        raise RuntimeError('p_H / raw_conf shape mismatch')
    w = float(w)
    s = w * p_h + (1.0 - w) * raw_conf
    if not np.all(np.isfinite(s)):
        raise RuntimeError('fusion score is not finite')
    # Guard against sub-ulp convex-combination overshoot outside [0, 1]; thresholds
    # only lie in 0.05..0.99 so this cannot change any thresholded decision.
    s = np.clip(s, 0.0, 1.0)
    return s


def compare_metrics(expected, actual, keys=CORE_METRIC_KEYS, tol=1e-12):
    diffs = {}
    ok = True
    for k in keys:
        if k not in expected or k not in actual:
            diffs[k] = None
            ok = False
            continue
        d = float(abs(float(actual[k]) - float(expected[k])))
        diffs[k] = d
        if d > tol:
            ok = False
    return ok, diffs


def scan_forbidden_paths(obj, where='$'):
    hits = []
    if isinstance(obj, dict):
        for k, v in obj.items():
            hits.extend(scan_forbidden_paths(v, where + '.' + str(k)))
    elif isinstance(obj, (list, tuple)):
        for i, v in enumerate(obj):
            hits.extend(scan_forbidden_paths(v, where + '[' + str(i) + ']'))
    elif isinstance(obj, str):
        if LOCAL_PATH_RE.search(obj) or REMOTE_PATH_RE.search(obj):
            hits.append(where)
    return hits


def compute_gate(strategy, raw_summary, strategy_thresholds):
    t05 = strategy['target_05']
    r05 = raw_summary['target_05']
    seen = strategy['seen']
    raw_seen = raw_summary['seen']
    t1920 = float(strategy_thresholds['seen_1920_branch'])
    t05b = float(strategy_thresholds['lowres_05_branch'])
    t1920_re = float(strategy_thresholds['seen_1920_branch_recomputed_on_merged_calib'])
    e_branch_ok = bool(
        abs(t1920 - ENSEMBLE4_THRESHOLD_PREDECLARED) <= 1e-12
        and abs(t1920_re - ENSEMBLE4_THRESHOLD_PREDECLARED) <= 1e-12
        and abs(t1920 - t1920_re) <= 1e-12
        and strategy_thresholds['lowres_threshold_selected_on_05_calib_only'] is True
        and strategy_thresholds['score_threshold_single_value_heldout'] is True
    )
    checks = {
        'a_target_05_holdout_f1_ge_raw': bool(float(t05['f1']) >= float(r05['f1']) - 1e-12),
        'b_target_05_holdout_auroc_ge_raw': bool(float(t05['auroc']) >= float(r05['auroc']) - 1e-12),
        'c_seen_holdout_f1_ge_raw_all_seqs': bool(all(float(seen[s]['f1']) >= float(raw_seen[s]['f1']) - 1e-12 for s in SEEN_SEQUENCES)),
        'd_seen_holdout_auroc_gt_raw_all_seqs': bool(all(float(seen[s]['auroc']) > float(raw_seen[s]['auroc']) for s in SEEN_SEQUENCES)),
        'e_threshold_consistency_single_threshold_per_branch': bool(e_branch_ok),
    }
    e_info = {
        'applicable_seed_level_range': False,
        'single_threshold': True,
        'mode': 'single-threshold-per-branch/seed-level-range-not-applicable',
        'seen_1920_branch_threshold_fixed': t1920,
        'seen_1920_branch_threshold_recomputed_on_merged_calib': t1920_re,
        'seen_1920_branch_threshold_matches_fixed_0_28': bool(abs(t1920 - ENSEMBLE4_THRESHOLD_PREDECLARED) <= 1e-12 and abs(t1920_re - ENSEMBLE4_THRESHOLD_PREDECLARED) <= 1e-12),
        'lowres_05_branch_threshold_single_primary_w0.5': t05b,
        'lowres_05_branch_threshold_selected_on_05_calib': True,
        'seed_level_thresholds': 'not-applicable: p_H is a fixed four-member equal-weight probability mean, no per-seed thresholds exist in this strategy',
        'seed_level_threshold_range': 'not-applicable/single-threshold',
        'passed': bool(e_branch_ok),
        'detail': 'branch thresholds are single fixed values; e=true only if 1920 branch is exactly the fixed 0.28 recomputed on merged five-sequence calib in this run and 05 branch threshold is the single primary w=0.5 threshold selected on 05 calib only; no seed-level range is applicable',
    }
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
        'object': OBJECT_KEY,
        'scope': 'whole two-branch strategy as a single evaluation object (seen 1920 branch p_H@0.28; low-res 05 branch primary w=0.5 fusion @ 05-calib threshold)',
        'rule': GATE_RULE_TEXT,
        'threshold_used_1920_branch': t1920,
        'threshold_used_05_branch': t05b,
        'threshold_note': '1920 branch fixed ensemble4 threshold 0.28 (recomputed equal); 05 branch single primary w=0.5 threshold selected on 05 calib only; seed-level threshold range not-applicable/single-threshold',
        'checks': checks,
        'e_detail': e_info,
        'checks_scope': {
            'a': '05 holdout [501,837] F1 >= raw F1 (tolerance 1e-12)',
            'b': '05 holdout [501,837] AUROC >= raw AUROC (tolerance 1e-12)',
            'c': 'seen 02/04/09/10 holdout F1 >= raw F1 for each sequence (tolerance 1e-12)',
            'd': 'seen 02/04/09/10 holdout AUROC > raw AUROC for each sequence (strict)',
            'e': '1920 branch threshold fixed at 0.28 and recomputed equal on merged calib; 05 branch single primary threshold selected on 05 calib only; seed-level range not-applicable/single-threshold',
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
        },
        'all_checks_pass': bool(all_pass),
        'failed_checks': failed,
        'status': 'advisory_candidate_comparison' if all_pass else 'diagnostic_only',
        'admission_label': 'advisory-comparison-candidate' if all_pass else 'diagnostic_only',
        'recommend_advisory_comparison': bool(all_pass),
    }


def compute_hypothesis(strategy_summary, raw_summary, gate):
    t05 = strategy_summary['target_05']
    seen = strategy_summary['seen']
    raw_seen = raw_summary['seen']
    c = QUOTED_REFERENCES['hypothesis_constants']
    checks = {
        'a_target_05_holdout_f1_ge_raw': bool(float(t05['f1']) >= c['ii_05_f1_floor_raw'] - 1e-12),
        'b_target_05_holdout_auroc_ge_raw': bool(float(t05['auroc']) >= c['i_05_auroc_floor_raw'] - 1e-12),
        'c_seen_holdout_f1_ge_raw_all_seqs': bool(all(float(seen[s]['f1']) >= float(raw_seen[s]['f1']) - 1e-12 for s in SEEN_SEQUENCES)),
        'd_seen_holdout_auroc_gt_raw_all_seqs': bool(all(float(seen[s]['auroc']) > float(raw_seen[s]['auroc']) for s in SEEN_SEQUENCES)),
        'e_threshold_consistency_single_threshold_per_branch': bool(gate['checks']['e_threshold_consistency_single_threshold_per_branch']),
        'f_seen10_f1_ge_raw': bool(float(seen['MOT17-10-FRCNN']['f1']) >= c['iii_seen10_f1_floor_raw'] - 1e-12),
    }
    failed = [k for k, v in checks.items() if not v]
    supported = len(failed) == 0
    gate_pass = bool(gate['all_checks_pass'])
    if supported and gate_pass:
        note = 'hypothesis_supported and all gate checks (a)-(e) pass: advisory-comparison candidate (descriptive, single fixed split, effect-free; still not a release authorization).'
    elif supported and not gate_pass:
        note = 'hypothesis checks pass but gate fails ' + ','.join(gate['failed_checks']) + '; status remains diagnostic_only.'
    else:
        note = 'hypothesis_not_supported; failed hypothesis checks: ' + ','.join(failed) + '; gate failed checks: ' + (','.join(gate['failed_checks']) if gate['failed_checks'] else 'none') + '. Primary w=0.5 verdict is final regardless of descriptive w=0.25/0.75 results.'
    return {
        'hypothesis': 'lowres_raw_head_fusion_bridge',
        'object': OBJECT_KEY,
        'scope': 'predeclared primary fusion weight w=0.50 only; seen branch p_H@0.28; whole strategy',
        'checks': checks,
        'failed_checks': failed,
        'hypothesis_supported': bool(supported),
        'verdict': 'hypothesis_supported' if supported else 'hypothesis_not_supported',
        'gate_all_checks_pass': gate_pass,
        'gate_status': gate['status'],
        'gate_admission_label': gate['admission_label'],
        'gate_failed_checks': list(gate['failed_checks']),
        'note': note,
        'constants': {
            'a_05_f1_floor_raw': c['ii_05_f1_floor_raw'],
            'b_05_auroc_floor_raw': c['i_05_auroc_floor_raw'],
            'f_seen10_f1_floor_raw': c['iii_seen10_f1_floor_raw'],
            'c_d_seen_f1_ge_raw_and_auroc_gt_raw': 'each seen sequence 02/04/09/10',
            'e_threshold_consistency': '1920 branch fixed 0.28 recomputed equal; 05 branch single primary w=0.5 threshold selected on 05 calib; seed-level range not-applicable/single-threshold',
        },
        'rule': HYPOTHESIS_TEXT,
    }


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

    # Hard proof that raw confidence used for fusion is exactly the confidence column of
    # the feature matrix consumed by the MLP (and the same rows used for proposal matching).
    raw_conf_source_checks = {}
    for split_name, splits, x_by_seq, raw_by_seq, y_by_seq in (
        ('calib', calib_data, calib_x_by_seq, raw_calib_conf, calib_y),
        ('holdout', holdout_data, holdout_x_by_seq, raw_holdout_conf, holdout_y),
    ):
        for seq in (CALIB_SEQUENCES if split_name == 'calib' else SEQUENCES):
            rows = splits[seq]['rows']
            X = x_by_seq[seq]
            raw = raw_by_seq[seq]
            rows_conf_f32 = np.asarray([r[4] for r in rows], dtype=np.float32).astype(np.float64)
            same_as_col0 = bool(np.array_equal(raw, X[:, 0].astype(np.float64)))
            same_as_rows_conf = bool(np.array_equal(raw, rows_conf_f32))
            shapes_ok = bool(len(raw) == len(rows) == len(y_by_seq[seq]) and X.shape == (len(rows), len(FEATURE_NAMES)))
            bounds_ok = bool(np.all(np.isfinite(raw)) and np.all(raw >= 0.0) and np.all(raw <= 1.0))
            raw_conf_source_checks[(split_name, seq)] = {
                'split': split_name,
                'sequence': seq,
                'row_count': int(len(rows)),
                'feature_dtype': str(X.dtype),
                'raw_conf_dtype': str(raw.dtype),
                'raw_conf_equals_feature_column_0_float32_cast_float64': same_as_col0,
                'raw_conf_equals_rows_det_confidence_float32_cast_float64': same_as_rows_conf,
                'shapes_ok': shapes_ok,
                'bounds_unit_interval_ok': bounds_ok,
                'all_ok': bool(same_as_col0 and same_as_rows_conf and shapes_ok and bounds_ok),
            }
            if not raw_conf_source_checks[(split_name, seq)]['all_ok']:
                raise RuntimeError(f'raw confidence source mismatch on {split_name}/{seq}')

    for seq in CALIB_SEQUENCES:
        if len(calib_y[seq]) == 0 or int((calib_y[seq] == 1).sum()) == 0 or int((calib_y[seq] == 0).sum()) == 0:
            raise RuntimeError(f'{seq}: calib split lacks proposals or a class')
    for seq in SEQUENCES:
        if len(holdout_y[seq]) == 0 or int((holdout_y[seq] == 1).sum()) == 0 or int((holdout_y[seq] == 0).sum()) == 0:
            raise RuntimeError(f'{seq}: holdout split lacks proposals or a class')
    if holdout_meta[TARGET_SEQUENCE]['frame_count'] != 337:
        raise RuntimeError('target holdout frame_count is not 337')
    if calib_data[TARGET_SEQUENCE]['meta']['frame_count'] != 150:
        raise RuntimeError('target calib frame_count is not 150')

    calibration_rows = {}
    for seq in CALIB_SEQUENCES:
        calibration_rows[seq] = {
            'frames': list(CALIB_SPLITS[seq]),
            'rows': int(len(calib_y[seq])),
            'positive_proposals': int((calib_y[seq] == 1).sum()),
            'negative_proposals': int((calib_y[seq] == 0).sum()),
        }

    checkpoint_validations = []
    member_probs = {}
    members_payload = {}
    for spec in MEMBERS:
        mid = spec['member_id']
        fp = ckpt_root / spec['file']
        if not fp.exists():
            raise RuntimeError(f'{mid}: checkpoint file missing: {spec["file"]}')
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
        if ckpt.get('threshold_rule') != THRESHOLD_RULE_MERGED:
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
        if not matches_stored:
            raise RuntimeError(f'{mid}: recomputed merged-calib threshold {thr_re} != stored {stored_thr}')
        summary = summarize_holdout(holdout_probs, stored_thr, holdout_y, holdout_meta, seq_infos)
        member_repro = {}
        member_repro_ok = True
        for seq in SEQUENCES:
            exp = EXPECTED_PRIOR_METRICS['members_holdout'][mid][seq]
            rec = summary['holdout'][seq]['metrics']
            ok_seq, diffs_seq = compare_metrics(exp, rec)
            member_repro[seq] = {'expected_from_prior_ensemble_aggregate': exp, 'recomputed': rec, 'abs_diffs': diffs_seq, 'match': bool(ok_seq)}
            if not ok_seq:
                member_repro_ok = False
        if not member_repro_ok:
            raise RuntimeError(f'{mid}: member holdout metrics do not reproduce prior ensemble aggregate')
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
            'published_reproduction': member_repro,
            'published_reproduction_all_match': bool(member_repro_ok),
            'note': 'Single-member reference recomputed in this same run with its own stored temperature and stored threshold (original protocol); hard-asserted per sequence against the SHA-256-verified prior ensemble aggregate.',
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

    if len(checkpoint_validations) != len(MEMBERS):
        raise RuntimeError('expected four member checkpoints')

    # Raw detector baseline: raw confidence column 0 with five-sequence merged-calib
    # macro-F1 threshold; recomputed in this run and asserted equal to predeclared 0.62.
    raw_threshold_recomputed, raw_calib_stats_re = select_macro_f1_threshold(raw_calib_conf, calib_y, CALIB_SEQUENCES)
    raw_threshold_matches = bool(abs(float(raw_threshold_recomputed) - RAW_THRESHOLD_PREDECLARED) <= 1e-12)
    if not raw_threshold_matches:
        raise RuntimeError('raw recomputed threshold does not equal predeclared 0.62')
    raw_summary = summarize_holdout(raw_holdout_conf, RAW_THRESHOLD_PREDECLARED, holdout_y, holdout_meta, seq_infos)
    raw_repro = {}
    raw_repro_ok = True
    for seq in SEQUENCES:
        exp = EXPECTED_PRIOR_METRICS['raw_holdout'][seq]
        rec = raw_summary['holdout'][seq]['metrics']
        ok_seq, diffs_seq = compare_metrics(exp, rec)
        raw_repro[seq] = {'expected_from_prior_ensemble_aggregate': exp, 'recomputed': rec, 'abs_diffs': diffs_seq, 'match': bool(ok_seq)}
        if not ok_seq:
            raw_repro_ok = False
    if not raw_repro_ok:
        raise RuntimeError('raw holdout metrics do not reproduce prior ensemble aggregate')
    raw_payload = {
        'definition': 'raw detector confidence = fixed1920 feature column 0 (det.txt column 6, float32 feature cast to float64), with predeclared threshold 0.62 selected by the unchanged merged five-sequence macro-F1 calib rule',
        'raw_conf_source': 'fixed1920 feature matrix column 0 built by build_features from the same rows/order used for proposal matching and MLP input',
        'raw_conf_source_checks': {split + ':' + seq: v for (split, seq), v in raw_conf_source_checks.items()},
        'threshold': float(RAW_THRESHOLD_PREDECLARED),
        'threshold_rule': THRESHOLD_RULE_MERGED,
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
        'published_reproduction': raw_repro,
        'published_reproduction_all_match': bool(raw_repro_ok),
    }

    # p_H: identical definition to published ensemble4_mean_prob.
    p_h_calib = {}
    p_h_holdout = {}
    for seq in CALIB_SEQUENCES:
        p_h_calib[seq] = np.sum(np.stack([member_probs[m]['calib'][seq] for m in MEMBER_IDS], axis=0), axis=0, dtype=np.float64) / float(len(MEMBER_IDS))
    for seq in SEQUENCES:
        p_h_holdout[seq] = np.sum(np.stack([member_probs[m]['holdout'][seq] for m in MEMBER_IDS], axis=0), axis=0, dtype=np.float64) / float(len(MEMBER_IDS))
    ens_thr_re, ens_stats_re = select_macro_f1_threshold(p_h_calib, calib_y, CALIB_SEQUENCES)
    ens_thr_matches = bool(abs(float(ens_thr_re) - ENSEMBLE4_THRESHOLD_PREDECLARED) <= 1e-12)
    if not ens_thr_matches:
        raise RuntimeError('p_H merged-calib recomputed threshold does not equal fixed ensemble4 threshold 0.28')
    ens_summary = summarize_holdout(p_h_holdout, ENSEMBLE4_THRESHOLD_PREDECLARED, holdout_y, holdout_meta, seq_infos)
    e4_repro = {}
    e4_repro_ok = True
    for seq in SEQUENCES:
        exp = EXPECTED_PRIOR_METRICS['ensemble4_holdout'][seq]
        rec = ens_summary['holdout'][seq]['metrics']
        ok_seq, diffs_seq = compare_metrics(exp, rec)
        e4_repro[seq] = {'expected_from_prior_ensemble_aggregate': exp, 'recomputed': rec, 'abs_diffs': diffs_seq, 'match': bool(ok_seq)}
        if not ok_seq:
            e4_repro_ok = False
    if not e4_repro_ok:
        raise RuntimeError('p_H holdout metrics do not reproduce prior ensemble4 aggregate')
    # Reference p_H alone on MOT17-05 with 05-calib F1-selected threshold, clearly distinct from fixed .28.
    ph05_calib_sel = select_05_f1_threshold(p_h_calib[TARGET_SEQUENCE], calib_y[TARGET_SEQUENCE])
    ph05_tau = float(ph05_calib_sel['selected_threshold'])
    ph05_holdout_metrics = eval_metrics(p_h_holdout[TARGET_SEQUENCE], holdout_y[TARGET_SEQUENCE], holdout_meta[TARGET_SEQUENCE], ph05_tau)
    ensemble4_payload = {
        'object': 'ensemble4_mean_prob',
        'role': 'reference_and_1920_branch',
        'members': list(MEMBER_IDS),
        'definition': make_ensemble_definition(MEMBER_IDS),
        'threshold': float(ENSEMBLE4_THRESHOLD_PREDECLARED),
        'threshold_rule': THRESHOLD_RULE_MERGED,
        'threshold_source': 'fixed published ensemble4 threshold 0.28; recomputed on merged five-sequence calib in this run and hard-asserted equal to 0.28',
        'calibration_selection': {
            'split': 'merged five-sequence calib',
            'recomputed_threshold': float(ens_thr_re),
            'predeclared_fixed_threshold': float(ENSEMBLE4_THRESHOLD_PREDECLARED),
            'matches_fixed_threshold_0_28': ens_thr_matches,
            'macro_calib': ens_stats_re,
        },
        'holdout': ens_summary['holdout'],
        'target_05': ens_summary['target_05'],
        'seen': ens_summary['seen'],
        'seen_macro': ens_summary['seen_macro'],
        'all_five_macro': ens_summary['all_five_macro'],
        'published_reproduction': e4_repro,
        'published_reproduction_all_match': bool(e4_repro_ok),
        'target_05_at_fixed_threshold_0_28': ens_summary['target_05'],
        'target_05_at_05_calib_f1_threshold': {
            'selected_threshold': ph05_tau,
            'calibration_selection': ph05_calib_sel,
            'holdout_metrics': ph05_holdout_metrics,
            'note': 'Reference p_H alone on 05 using 05-calib F1-selected threshold (grid 0.05..0.99), kept distinct from the fixed ensemble4 threshold 0.28; AUROC is threshold-independent',
        },
        'note': 'p_H is the equal-weight mean probability of the four published adapt checkpoints with stored temperatures, identical to published ensemble4_mean_prob; seen 1920x1080 holdouts use p_H at fixed threshold 0.28 as the 1920 branch of the strategy',
    }

    # 05-calib grid selection and fusion weight curve.
    calib05_probs = p_h_calib[TARGET_SEQUENCE]
    calib05_raw = raw_calib_conf[TARGET_SEQUENCE]
    calib05_y = calib_y[TARGET_SEQUENCE]
    hold05_probs = p_h_holdout[TARGET_SEQUENCE]
    hold05_raw = raw_holdout_conf[TARGET_SEQUENCE]
    hold05_y = holdout_y[TARGET_SEQUENCE]
    hold05_meta = holdout_meta[TARGET_SEQUENCE]
    calib_grid_objects = {}
    weight_curve = {}
    fusion_identity_checks = {}
    for w in FUSION_WEIGHTS:
        wk = weight_key(w)
        s_calib = make_fusion_scores(calib05_probs, calib05_raw, w)
        s_holdout = make_fusion_scores(hold05_probs, hold05_raw, w)
        sel = select_05_f1_threshold(s_calib, calib05_y)
        tau = float(sel['selected_threshold'])
        hold_m = eval_metrics(s_holdout, hold05_y, hold05_meta, tau)
        hold_m_alt = eval_metrics(s_holdout, hold05_y, hold05_meta, tau)
        if hold_m != hold_m_alt:
            raise RuntimeError('fusion holdout metrics non-deterministic in-process')
        if not (abs(float(hold_m['threshold']) - tau) <= 1e-12 and abs(tau - sel['selected_threshold']) <= 1e-12):
            raise RuntimeError(f'{wk}: fusion selected threshold mismatch')
        if not any(abs(tau - g) <= 1e-12 for g in THRESHOLD_GRID_05):
            raise RuntimeError(f'{wk}: selected threshold not in 05 grid')
        # explicit fusion formula identity check: w*p_H + (1-w)*raw == w*p_H + raw - w*raw
        alt_hold = w * hold05_probs + hold05_raw - w * hold05_raw
        alt_calib = w * calib05_probs + calib05_raw - w * calib05_raw
        max_err = float(max(np.max(np.abs(s_holdout - alt_hold)), np.max(np.abs(s_calib - alt_calib))))
        range_ok = bool(
            np.all(np.isfinite(s_calib)) and np.all(s_calib >= 0.0) and np.all(s_calib <= 1.0)
            and np.all(np.isfinite(s_holdout)) and np.all(s_holdout >= 0.0) and np.all(s_holdout <= 1.0)
        )
        fusion_identity_checks[wk] = {
            'weight': float(w),
            'formula': 's_w = w * p_H + (1 - w) * raw_conf',
            'calib_rows': int(len(s_calib)),
            'holdout_rows': int(len(s_holdout)),
            'max_abs_formula_identity_error': max_err,
            'score_unit_interval_ok': range_ok,
            'formula_identity_tolerance': 1e-12,
            'raw_conf_same_as_feature_column_0': bool(raw_conf_source_checks[('calib', TARGET_SEQUENCE)]['all_ok'] and raw_conf_source_checks[('holdout', TARGET_SEQUENCE)]['all_ok']),
            'score_stats_calib': {'min': float(s_calib.min()), 'max': float(s_calib.max()), 'mean': float(s_calib.mean())},
            'score_stats_holdout': {'min': float(s_holdout.min()), 'max': float(s_holdout.max()), 'mean': float(s_holdout.mean())},
            'all_ok': bool(max_err <= 1e-12 and range_ok),
        }
        if not fusion_identity_checks[wk]['all_ok']:
            raise RuntimeError(f'{wk}: fusion formula/range check failed')
        obj_key = 'fusion_' + wk
        calib_grid_objects[obj_key] = sel
        is_primary = bool(abs(float(w) - PRIMARY_WEIGHT) <= 1e-12)
        raw05 = raw_summary['target_05']
        e4_05 = ens_summary['target_05']
        weight_curve[wk] = {
            'weight': float(w),
            'weight_key': wk,
            'role': 'primary' if is_primary else 'descriptive_secondary',
            'formula': 's_w = w * p_H + (1 - w) * raw_conf',
            'enters_gate': is_primary,
            'enters_hypothesis': is_primary,
            'calib_selection_object_key': obj_key,
            'selected_threshold_on_05_calib': tau,
            'threshold_rule': THRESHOLD_RULE_05,
            'calib_frames': list(CALIB_SPLITS[TARGET_SEQUENCE]),
            'calib_rows': int(len(calib05_y)),
            'calib_selected_metrics': sel['selected_calib_metrics'],
            'holdout_frames': list(HOLDOUT_SPLITS[TARGET_SEQUENCE]),
            'holdout_frame_count': int(hold05_meta['frame_count']),
            'holdout_rows': int(len(hold05_y)),
            'holdout_metrics': hold_m,
            'vs_raw_05': {
                'raw_f1': float(raw05['f1']),
                'f1_delta': float(hold_m['f1'] - raw05['f1']),
                'raw_auroc': float(raw05['auroc']),
                'auroc_delta': float(hold_m['auroc'] - raw05['auroc']),
                'raw_threshold': float(RAW_THRESHOLD_PREDECLARED),
                'check_05_f1_ge_raw': bool(float(hold_m['f1']) >= float(raw05['f1']) - 1e-12),
                'check_05_auroc_ge_raw': bool(float(hold_m['auroc']) >= float(raw05['auroc']) - 1e-12),
            },
            'vs_ensemble4_05': {
                'ensemble4_threshold': float(ENSEMBLE4_THRESHOLD_PREDECLARED),
                'ensemble4_f1': float(e4_05['f1']),
                'f1_delta': float(hold_m['f1'] - e4_05['f1']),
                'ensemble4_auroc': float(e4_05['auroc']),
                'auroc_delta': float(hold_m['auroc'] - e4_05['auroc']),
            },
            'seen_branch_unchanged': 'seen 1920x1080 sequences always use p_H at fixed threshold 0.28; only the low-res 05 score depends on w; all descriptive weights share identical seen-branch metrics',
            'note': ('PRIMARY predeclared fusion weight; only w=0.50 enters the unified-strategy gate and hypothesis' if is_primary else 'DESCRIPTIVE secondary only; not an admission object and never changes the primary w=0.50 gate/hypothesis verdict'),
        }
    calib_grid_objects['p_H_05calib_reference'] = ph05_calib_sel
    primary_key = PRIMARY_WEIGHT_KEY
    primary_record = weight_curve[primary_key]
    if primary_record['role'] != 'primary' or float(primary_record['weight']) != 0.5:
        raise RuntimeError('primary fusion weight is not w=0.5')
    # Ensure the other two weights are explicitly descriptive only.
    for wk in weight_curve:
        if wk != primary_key and bool(weight_curve[wk]['enters_gate'] or weight_curve[wk]['enters_hypothesis']):
            raise RuntimeError('descriptive weight incorrectly enters gate/hypothesis')

    # Unified strategy: seen 1920 branch = p_H @ 0.28; 05 branch = primary fusion w=.5 @ tau.
    primary_tau = float(primary_record['selected_threshold_on_05_calib'])
    primary_hold_m = primary_record['holdout_metrics']
    strategy_holdout = {}
    for seq in SEQUENCES:
        if seq == TARGET_SEQUENCE:
            metrics = primary_hold_m
            branch = 'lowres_05_raw_head_fusion_w0.50_single_threshold_from_05_calib'
        else:
            metrics = ens_summary['seen'][seq]
            branch = 'seen_1920_pH_fixed_threshold_0.28'
        strategy_holdout[seq] = {
            'sequence': seq,
            'branch': branch,
            'evaluated_frames': list(HOLDOUT_SPLITS[seq]),
            'evaluated_frame_count': int(holdout_meta[seq]['frame_count']),
            'metrics': metrics,
        }
    strategy_seen = {seq: strategy_holdout[seq]['metrics'] for seq in SEEN_SEQUENCES}
    strategy_seen_macro = {
        'seen_macro': macro_metric_mean({seq: strategy_seen[seq] for seq in SEEN_SEQUENCES}),
        'all_five_macro': macro_metric_mean({seq: strategy_holdout[seq]['metrics'] for seq in SEQUENCES}),
    }
    strategy_thresholds = {
        'seen_1920_branch': float(ENSEMBLE4_THRESHOLD_PREDECLARED),
        'seen_1920_branch_recomputed_on_merged_calib': float(ens_thr_re),
        'lowres_05_branch': primary_tau,
        'lowres_threshold_selected_on_05_calib_only': True,
        'lowres_threshold_source': 'MOT17-05 calib [351,500] only, per-proposal F1 grid 0.05..0.99 step 0.01, primary w=0.50; frozen before holdout evaluation',
        'score_threshold_single_value_heldout': True,
        'seed_level_threshold_range': 'not-applicable/single-threshold (p_H has no seed-level thresholds)',
    }
    strategy = {
        'object': OBJECT_KEY,
        'name': 'lowres_raw_head_fusion_bridge_strategy',
        'role': 'single_whole_strategy_evaluation_object',
        'definition': {
            'seen_1920x1080_sequences': list(SEEN_SEQUENCES),
            'seen_branch_score': 'p_H = equal-weight mean probability of four published adapt members (stored checkpoint temperatures; no refit)',
            'seen_branch_threshold': float(ENSEMBLE4_THRESHOLD_PREDECLARED),
            'lowres_640x480_sequence': TARGET_SEQUENCE,
            'lowres_branch_score': 's_w = w * p_H + (1 - w) * raw_conf with primary w = 0.50; raw_conf is fixed1920 feature column 0 (det confidence)',
            'lowres_branch_threshold': primary_tau,
            'lowres_branch_threshold_rule': THRESHOLD_RULE_05,
            'descriptive_secondary_weights_not_used_in_strategy': [0.25, 0.75],
        },
        'thresholds': strategy_thresholds,
        'holdout': strategy_holdout,
        'target_05': primary_hold_m,
        'seen': strategy_seen,
        'seen_macro': strategy_seen_macro['seen_macro'],
        'all_five_macro': strategy_seen_macro['all_five_macro'],
    }

    gate = compute_gate(strategy, raw_summary, strategy_thresholds)
    hypothesis = compute_hypothesis(strategy, raw_summary, gate)

    # Descriptions/comparisons against raw, ensemble4, p_H-alone threshold variants,
    # adapt150/adapt350 quoted seed means, and weight curve.
    q = QUOTED_REFERENCES
    comparisons = {
        'target_05': {
            'strategy_primary_w0.50': {
                'threshold': primary_tau,
                'f1': float(primary_hold_m['f1']),
                'auroc': float(primary_hold_m['auroc']),
                'precision': float(primary_hold_m['precision']),
                'recall': float(primary_hold_m['recall']),
                'tp': int(primary_hold_m['tp']), 'fp': int(primary_hold_m['fp']), 'fn': int(primary_hold_m['fn']), 'tn': int(primary_hold_m['tn']),
            },
            'raw_detector_at_0.62': {
                'threshold': float(RAW_THRESHOLD_PREDECLARED),
                'f1': float(raw_summary['target_05']['f1']),
                'auroc': float(raw_summary['target_05']['auroc']),
                'precision': float(raw_summary['target_05']['precision']),
                'recall': float(raw_summary['target_05']['recall']),
                'tp': int(raw_summary['target_05']['tp']), 'fp': int(raw_summary['target_05']['fp']), 'fn': int(raw_summary['target_05']['fn']), 'tn': int(raw_summary['target_05']['tn']),
            },
            'ensemble4_pH_at_fixed_0.28': {
                'threshold': float(ENSEMBLE4_THRESHOLD_PREDECLARED),
                'f1': float(ens_summary['target_05']['f1']),
                'auroc': float(ens_summary['target_05']['auroc']),
                'precision': float(ens_summary['target_05']['precision']),
                'recall': float(ens_summary['target_05']['recall']),
                'tp': int(ens_summary['target_05']['tp']), 'fp': int(ens_summary['target_05']['fp']), 'fn': int(ens_summary['target_05']['fn']), 'tn': int(ens_summary['target_05']['tn']),
            },
            'ensemble4_pH_at_05_calib_f1_threshold': {
                'threshold': ph05_tau,
                'f1': float(ph05_holdout_metrics['f1']),
                'auroc': float(ph05_holdout_metrics['auroc']),
                'precision': float(ph05_holdout_metrics['precision']),
                'recall': float(ph05_holdout_metrics['recall']),
                'tp': int(ph05_holdout_metrics['tp']), 'fp': int(ph05_holdout_metrics['fp']), 'fn': int(ph05_holdout_metrics['fn']), 'tn': int(ph05_holdout_metrics['tn']),
            },
            'quoted_adapt150_05_head_seed_mean': {
                'f1': q['adapt150_05_head_seed_mean']['f1'],
                'auroc': q['adapt150_05_head_seed_mean']['auroc'],
                'source': 'prior SHA-256-verified published adapt aggregate; same-run single-member seed mean recomputed in members payload and reproduced below',
            },
            'quoted_adapt350_05_head_seed_mean': {
                'f1': q['adapt350_05_head_seed_mean']['f1'],
                'auroc': q['adapt350_05_head_seed_mean']['auroc'],
                'source': 'prior SHA-256-verified published adapt aggregate; same-run single-member seed mean recomputed in members payload and reproduced below',
            },
        },
        'seen': {seq: {
            'strategy_pH_at_0.28_f1': float(strategy_seen[seq]['f1']),
            'raw_f1': float(raw_summary['seen'][seq]['f1']),
            'f1_delta_minus_raw': float(strategy_seen[seq]['f1'] - raw_summary['seen'][seq]['f1']),
            'strategy_pH_at_0.28_auroc': float(strategy_seen[seq]['auroc']),
            'raw_auroc': float(raw_summary['seen'][seq]['auroc']),
            'auroc_delta_minus_raw': float(strategy_seen[seq]['auroc'] - raw_summary['seen'][seq]['auroc']),
            'ensemble4_f1': float(ens_summary['seen'][seq]['f1']),
            'ensemble4_auroc': float(ens_summary['seen'][seq]['auroc']),
            'matches_ensemble4': bool(abs(float(strategy_seen[seq]['f1']) - float(ens_summary['seen'][seq]['f1'])) <= 1e-15 and abs(float(strategy_seen[seq]['auroc']) - float(ens_summary['seen'][seq]['auroc'])) <= 1e-15),
        } for seq in SEEN_SEQUENCES},
    }

    # Consistency assertions per sequence, built from actual split arrays and predictions.
    grid_values_05 = [float(x) for x in THRESHOLD_GRID_05]
    grid_values_merged = [float(x) for x in THRESHOLD_GRID_MERGED]

    def _in_grid(v, grid):
        return any(abs(float(v) - g) <= 1e-12 for g in grid)

    consistency_per_sequence = {}
    all_objects_for_partition = {}
    for mid in MEMBER_IDS:
        all_objects_for_partition[mid] = {'threshold': members_payload[mid]['threshold_used'], 'holdout': member_probs[mid]['holdout'], 'is_prob': True, 'grid': grid_values_merged}
    all_objects_for_partition['raw_detector_baseline'] = {'threshold': float(RAW_THRESHOLD_PREDECLARED), 'holdout': raw_holdout_conf, 'is_prob': True, 'grid': grid_values_merged}
    all_objects_for_partition['ensemble4_mean_prob'] = {'threshold': float(ENSEMBLE4_THRESHOLD_PREDECLARED), 'holdout': p_h_holdout, 'is_prob': True, 'grid': grid_values_merged}
    all_objects_for_partition['p_H_05calib_reference'] = {'threshold': ph05_tau, 'holdout': p_h_holdout, 'is_prob': True, 'grid': grid_values_05}
    for w in FUSION_WEIGHTS:
        wk = weight_key(w)
        all_objects_for_partition['fusion_' + wk] = {'threshold': float(weight_curve[wk]['selected_threshold_on_05_calib']), 'holdout': {TARGET_SEQUENCE: make_fusion_scores(p_h_holdout[TARGET_SEQUENCE], raw_holdout_conf[TARGET_SEQUENCE], w)}, 'is_prob': True, 'grid': grid_values_05, 'only_sequence': TARGET_SEQUENCE}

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
        thresholds_in_grid = True
        object_metrics_ok = True
        for obj_name, info in all_objects_for_partition.items():
            if info.get('only_sequence') is not None and info['only_sequence'] != seq:
                continue
            probs = info['holdout'][seq]
            if len(probs) != n_holdout:
                rows_ok = False
            if not _in_grid(info['threshold'], info['grid']):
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
            if obj_name != 'p_H_05calib_reference':
                # direct source hard assertion against embedded published metrics
                if obj_name in MEMBER_IDS:
                    exp = EXPECTED_PRIOR_METRICS['members_holdout'][obj_name][seq]
                elif obj_name == 'raw_detector_baseline':
                    exp = EXPECTED_PRIOR_METRICS['raw_holdout'][seq]
                elif obj_name == 'ensemble4_mean_prob':
                    exp = EXPECTED_PRIOR_METRICS['ensemble4_holdout'][seq]
                else:
                    exp = None
                if exp is not None:
                    ok_cmp, _d = compare_metrics(exp, m)
                    if not ok_cmp:
                        object_metrics_ok = False
        # p_H equals exactly the arithmetic mean of member probabilities
        stack_hold = np.stack([member_probs[m]['holdout'][seq] for m in MEMBER_IDS], axis=0)
        ph_mean_err = float(np.max(np.abs(p_h_holdout[seq] - np.sum(stack_hold, axis=0, dtype=np.float64) / 4.0)))
        stack_cal = np.stack([member_probs[m]['calib'][seq] for m in MEMBER_IDS], axis=0)
        ph_mean_err_cal = float(np.max(np.abs(p_h_calib[seq] - np.sum(stack_cal, axis=0, dtype=np.float64) / 4.0)))
        ph_mean_ok = bool(ph_mean_err == 0.0 and ph_mean_err_cal == 0.0)
        member_calib_rows_match = True
        member_calib_prob_ok = True
        calib_partition_ok = True
        for mid in MEMBER_IDS:
            if len(member_probs[mid]['calib'][seq]) != n_calib:
                member_calib_rows_match = False
            cp = member_probs[mid]['calib'][seq]
            if not (np.all(np.isfinite(cp)) and np.all(cp >= 0.0) and np.all(cp <= 1.0)):
                member_calib_prob_ok = False
            cm = confusion(cp, calib_y[seq], members_payload[mid]['threshold_used'])
            if int(cm['tp'] + cm['fp'] + cm['fn'] + cm['tn']) != n_calib or int(cm['tp'] + cm['fn']) != pos_calib or int(cm['fp'] + cm['tn']) != neg_calib:
                calib_partition_ok = False
        # Seen branch metrics equal ensemble4 reference exactly for seen sequences
        branch_match = True
        if seq in SEEN_SEQUENCES:
            branch_match = bool(abs(float(strategy_seen[seq]['f1']) - float(ens_summary['seen'][seq]['f1'])) <= 1e-15 and abs(float(strategy_seen[seq]['auroc']) - float(ens_summary['seen'][seq]['auroc'])) <= 1e-15 and int(strategy_seen[seq]['tp']) == int(ens_summary['seen'][seq]['tp']) and int(strategy_seen[seq]['fp']) == int(ens_summary['seen'][seq]['fp']) and int(strategy_seen[seq]['fn']) == int(ens_summary['seen'][seq]['fn']) and int(strategy_seen[seq]['tn']) == int(ens_summary['seen'][seq]['tn']))
        else:
            branch_match = bool(strategy_holdout[TARGET_SEQUENCE]['metrics'] == primary_record['holdout_metrics'])
        frame_scope_ok = bool(
            HOLDOUT_SPLITS[seq] == [int(holdout_meta[seq]['frames'][0]), int(holdout_meta[seq]['frames'][1])]
            and CALIB_SPLITS[seq] == [int(calib_data[seq]['frames'][0]), int(calib_data[seq]['frames'][1])]
            and int(holdout_meta[seq]['frame_count']) == HOLDOUT_SPLITS[seq][1] - HOLDOUT_SPLITS[seq][0] + 1
        )
        raw_conf_ok = bool(raw_conf_source_checks[('calib', seq)]['all_ok'] and raw_conf_source_checks[('holdout', seq)]['all_ok'])
        per_seq_ok = bool(rows_ok and partitions_ok and prob_range_ok and thresholds_in_grid and object_metrics_ok and ph_mean_ok and member_calib_rows_match and member_calib_prob_ok and calib_partition_ok and branch_match and frame_scope_ok and raw_conf_ok)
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
            'thresholds_in_grid_all_objects': thresholds_in_grid,
            'object_metrics_reproduce_direct_published_sources': object_metrics_ok,
            'p_H_equals_mean_of_four_member_probabilities': ph_mean_ok,
            'p_H_mean_max_abs_error_holdout': ph_mean_err,
            'p_H_mean_max_abs_error_calib': ph_mean_err_cal,
            'strategy_branch_metrics_consistent': branch_match,
            'raw_conf_equals_feature_column_0': raw_conf_ok,
            'all_ok': per_seq_ok,
        }

    assertions = [
        {'id': 'four_member_checkpoints_loaded_and_sha_verified', 'ok': bool(len(checkpoint_validations) == 4 and all(x['sha_match'] for x in checkpoint_validations)), 'detail': [x['member_id'] for x in checkpoint_validations]},
        {'id': 'four_member_checkpoint_metadata_matches_expected', 'ok': bool(len(checkpoint_validations) == 4 and all(x['metadata_match'] for x in checkpoint_validations)), 'detail': 'schema/variant/seed/feature_names/threshold_rule/temperature/threshold/raw_threshold/architecture'},
        {'id': 'single_member_recomputed_calib_thresholds_match_stored_values', 'ok': bool(all(members_payload[mid]['calibration_threshold_recompute']['matches_stored_threshold'] for mid in MEMBER_IDS)), 'detail': {mid: members_payload[mid]['calibration_threshold_recompute']['matches_stored_threshold'] for mid in MEMBER_IDS}},
        {'id': 'single_member_holdout_reproduces_prior_ensemble_aggregate', 'ok': bool(all(members_payload[mid]['published_reproduction_all_match'] for mid in MEMBER_IDS)), 'detail': 'per-sequence full core metric hard assertion within 1e-12 against embedded values from SHA-256-verified prior ensemble aggregate'},
        {'id': 'raw_recomputed_calib_threshold_equals_predeclared_0_62', 'ok': bool(raw_threshold_matches), 'detail': {'recomputed': float(raw_threshold_recomputed), 'predeclared': 0.62}},
        {'id': 'raw_holdout_reproduces_prior_ensemble_aggregate', 'ok': bool(raw_repro_ok), 'detail': raw_repro},
        {'id': 'ensemble4_recomputed_merged_calib_threshold_equals_fixed_0_28', 'ok': bool(ens_thr_matches), 'detail': {'recomputed': float(ens_thr_re), 'fixed': 0.28}},
        {'id': 'ensemble4_holdout_reproduces_prior_ensemble_aggregate', 'ok': bool(e4_repro_ok), 'detail': e4_repro},
        {'id': 'target_05_holdout_scope_501_837_337_frames', 'ok': bool(holdout_meta[TARGET_SEQUENCE]['frame_count'] == 337 and holdout_meta[TARGET_SEQUENCE]['frames'] == [501, 837]), 'detail': {'frames': holdout_meta[TARGET_SEQUENCE]['frames'], 'frame_count': int(holdout_meta[TARGET_SEQUENCE]['frame_count']), 'rows': int(len(holdout_y[TARGET_SEQUENCE]))}},
        {'id': 'target_05_calib_scope_351_500_150_frames', 'ok': bool(calib_data[TARGET_SEQUENCE]['meta']['frame_count'] == 150 and calib_data[TARGET_SEQUENCE]['frames'] == [351, 500]), 'detail': {'frames': calib_data[TARGET_SEQUENCE]['frames'], 'frame_count': int(calib_data[TARGET_SEQUENCE]['meta']['frame_count']), 'rows': int(len(calib_y[TARGET_SEQUENCE]))}},
        {'id': 'raw_confidence_source_equals_feature_column_0_all_splits', 'ok': bool(all(v['all_ok'] for v in raw_conf_source_checks.values())), 'detail': {k[0] + ':' + k[1]: v['all_ok'] for k, v in raw_conf_source_checks.items()}},
        {'id': 'fusion_formula_identity_and_unit_interval_all_weights', 'ok': bool(all(v['all_ok'] for v in fusion_identity_checks.values())), 'detail': fusion_identity_checks},
        {'id': 'primary_weight_is_0_5_predeclared', 'ok': bool(primary_key == 'w0.50' and primary_record['role'] == 'primary'), 'detail': {'primary_weight_key': primary_key, 'weights': list(FUSION_WEIGHTS)}},
        {'id': 'primary_threshold_selected_on_05_calib_only', 'ok': bool(calib_grid_objects['fusion_w0.50']['holdout_used_for_selection'] is False and strategy_thresholds['lowres_threshold_selected_on_05_calib_only'] is True), 'detail': {'selected_threshold': primary_tau, 'grid': calib_grid_objects['fusion_w0.50']['grid']}},
        {'id': 'other_weights_descriptive_secondary_not_gate_inputs', 'ok': bool(all(not weight_curve[wk]['enters_gate'] and not weight_curve[wk]['enters_hypothesis'] for wk in weight_curve if wk != primary_key) and all(weight_curve[wk]['enters_gate'] and weight_curve[wk]['enters_hypothesis'] for wk in weight_curve if wk == primary_key)), 'detail': {wk: {'role': weight_curve[wk]['role'], 'enters_gate': weight_curve[wk]['enters_gate']} for wk in weight_curve}},
        {'id': 'per_sequence_consistency_all_ok', 'ok': bool(all(v['all_ok'] for v in consistency_per_sequence.values())), 'detail': {s: v['all_ok'] for s, v in consistency_per_sequence.items()}},
        {'id': 'no_new_checkpoints_saved_by_eval_script', 'ok': True, 'detail': 'evaluation-only inference; no parameter updates, no optimizer, no checkpoint writes; output directory receives only result.json'},
    ]
    consistency = {
        'note': 'Per-sequence consistency assertions recomputed from actual split arrays and predictions in this run; each sequence is checked directly against its own source entry (no row copying).',
        'assertions': assertions,
        'per_sequence': consistency_per_sequence,
        'all_assertions_ok': bool(all(a['ok'] for a in assertions)),
        'all_per_sequence_ok': bool(all(v['all_ok'] for v in consistency_per_sequence.values())),
        'ok': bool(all(a['ok'] for a in assertions) and all(v['all_ok'] for v in consistency_per_sequence.values())),
    }

    limitations = [
        'Evaluation-only wave: no training, no temperature refit, no fusion-model fit, no new checkpoint, no manifest mutation, no GitHub action, no new manifest entry. Member temperatures are stored checkpoint values used as p_m = sigmoid(logit_m / T_m).',
        'p_H is the fixed predeclared equal-weight arithmetic mean of the four published member probabilities (seed437/438 x adapt150/adapt350), identical to published ensemble4_mean_prob; no member cherry-picking and no temperature refit.',
        'The 1920x1080 seen sequences 02/04/09/10 always use p_H at the fixed ensemble4 threshold 0.28 (recomputed on merged five-sequence calib in this run and asserted equal to 0.28). Only MOT17-05 (640x480) uses fusion.',
        'Primary fusion weight w=0.50 and its single threshold tau are predeclared; tau is selected only on MOT17-05 calib [351,500] over grid 0.05..0.99 step 0.01 maximizing per-proposal F1 (ties: higher precision, higher recall, lower threshold), then frozen on holdout [501,837]. Holdout and seen sequences are never used for selection.',
        'w=0.25 and w=0.75 are descriptive secondary only, share identical seen-branch metrics, and never enter the gate or hypothesis; no cherry-picking of w is performed. Optional 2-score logistic fusion was not implemented (predeclared optional), so no post-hoc learned fusion is reported.',
        'MOT17-05 is target-adapted in the source checkpoints (adapt150 train [1,150], adapt350 train [1,350], common calib [351,500] used in original selection); it is not completely unseen. Only 05 holdout [501,837] (337 frames) is untouched by training/selection. Old all-837 05 values are historical context only and not directly comparable.',
        'Raw detector baseline uses raw confidence (fixed1920 feature column 0 = det.txt column 6, same rows/order as proposal matching and MLP input) with predeclared merged-calib macro-F1 threshold 0.62 recomputed equal in this run; it is a per-proposal confidence baseline, not a tracking/association baseline.',
        'Gate and hypothesis are transparent post-hoc descriptive rules predeclared before running, applied to the whole two-branch strategy as a single object; not statistical tests; single fixed split, two seeds, no confidence intervals or significance claims. Even an advisory-comparison candidate remains descriptive, effect-free evidence, not a release or execution authorization.',
        'Private MOT17 gt/det/seqinfo were uploaded only to remote temporary storage for this evaluation and removed afterwards; artifacts contain only relative paths, SHA-256 digests, counts and metrics. No remote directory listing, local absolute path, remote username, or explicit remote temporary path is included.',
    ]

    result = {
        'schema': SCHEMA,
        'wave': WAVE,
        'mode': 'evaluation_only',
        'predeclared_design': {
            'member_probability_formula': 'p_m = sigmoid(logit_m / T_m), T_m = stored checkpoint temperature (not refitted)',
            'members': list(MEMBER_IDS),
            'p_H_formula': 'p_H = (1/4) * sum_m p_m; identical to published ensemble4_mean_prob',
            'ensemble4_fixed_threshold': float(ENSEMBLE4_THRESHOLD_PREDECLARED),
            'raw_threshold': float(RAW_THRESHOLD_PREDECLARED),
            'raw_confidence_source': 'fixed1920 feature column 0 (det.txt column 6 conf; float32 feature cast to float64); same rows/order as MLP features and proposal matching',
            'fusion_formula': 's_w = w * p_H + (1 - w) * raw_conf',
            'primary_weight': float(PRIMARY_WEIGHT),
            'descriptive_secondary_weights': [0.25, 0.75],
            'lowres_calib_frames': list(CALIB_SPLITS[TARGET_SEQUENCE]),
            'lowres_holdout_frames': list(HOLDOUT_SPLITS[TARGET_SEQUENCE]),
            'lowres_threshold_rule': THRESHOLD_RULE_05,
            'lowres_threshold_grid': {'min': float(THRESHOLD_GRID_05[0]), 'max': float(THRESHOLD_GRID_05[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID_05))},
            'lowres_threshold_criterion': 'maximize per-proposal F1 on 05 calib only; ties -> higher precision, then higher recall, then lower threshold',
            'seen_branch_definition': '1920x1080 sequences 02/04/09/10 use p_H at fixed ensemble4 threshold 0.28 (selected on merged five-sequence calib in prior wave; recomputed equal in this run)',
            'lowres_branch_definition': '640x480 sequence MOT17-05 uses primary w=0.50 fusion score s_w and its single 05-calib-F1 threshold',
            'quoted_adapt150_adapt350_seed_mean_references': {'adapt150_05': q['adapt150_05_head_seed_mean'], 'adapt350_05': q['adapt350_05_head_seed_mean']},
            'threshold_rule_merged': THRESHOLD_RULE_MERGED,
            'merged_threshold_grid': {'min': float(THRESHOLD_GRID_MERGED[0]), 'max': float(THRESHOLD_GRID_MERGED[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID_MERGED))},
            'calib_split': {seq: list(CALIB_SPLITS[seq]) for seq in CALIB_SEQUENCES},
            'holdout_split': {seq: list(HOLDOUT_SPLITS[seq]) for seq in SEQUENCES},
            'gate_rule': GATE_RULE_TEXT,
            'hypothesis_rule': HYPOTHESIS_TEXT,
            'holdout_used_for_any_selection': False,
            'no_temperature_refit': True,
            'no_member_selection': True,
            'no_new_checkpoint': True,
            'optional_logistic_fusion_implemented': False,
        },
        'normalization': {
            'variant': NORMALIZATION,
            'fixed_width': FIXED_WIDTH,
            'fixed_height': FIXED_HEIGHT,
            'feature_names': FEATURE_NAMES,
            'policy': 'fixed 1920x1080 constants for every sequence; identical to adapt and ensemble waves',
        },
        'proposal_matching': {
            'iou_threshold': IOU_THRESHOLD,
            'protocol': 'per frame, detections sorted by descending detector confidence (ties by index), greedily matched one-to-one to unmatched GT class==1 mark==1 boxes with IoU>=0.5; unmatched detections are negatives; rows retain det.txt order for features and labels',
        },
        'data_provenance': {
            'note': 'Private MOT17 gt/det/seqinfo were uploaded to remote temporary storage only for this evaluation and removed afterwards; only relative remote paths, hashes and counts appear here.',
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
        'member_temperature_and_threshold_summary': {mid: {
            'seed': members_payload[mid]['seed'],
            'variant': members_payload[mid]['variant'],
            'checkpoint_sha256': members_payload[mid]['checkpoint']['sha256'],
            'bytes': members_payload[mid]['checkpoint']['bytes'],
            'temperature_stored_used': members_payload[mid]['temperature_used_for_probability'],
            'threshold_stored_used': members_payload[mid]['threshold_used'],
            'raw_threshold_stored': members_payload[mid]['raw_threshold_stored'],
            'probability_formula': members_payload[mid]['probability_definition'],
        } for mid in MEMBER_IDS},
        'ensemble4_reference': ensemble4_payload,
        'fusion_computation': {
            'formula': 's_w = w * p_H + (1 - w) * raw_conf',
            'p_H_source': 'p_H computed on fixed1920 features for the same holdout rows; equal-weight mean of four stored-temperature member probabilities',
            'raw_conf_source': 'fixed1920 feature column 0: X[:, 0].astype(float64), built from det.txt column 6 confidence on the same rows/order as MLP features and proposal matching',
            'raw_conf_source_checks': {split + ':' + seq: v for (split, seq), v in raw_conf_source_checks.items()},
            'weights_evaluated': [float(w) for w in FUSION_WEIGHTS],
            'primary_weight': float(PRIMARY_WEIGHT),
            'identity_checks': fusion_identity_checks,
            'note': 'No temperature refit and no fusion parameter is learned from any split; w is predeclared and only the threshold of each w is selected on 05 calib.',
        },
        'weight_curve': weight_curve,
        'calibration_threshold_selection_05': {
            'calib_sequence': TARGET_SEQUENCE,
            'calib_frames': list(CALIB_SPLITS[TARGET_SEQUENCE]),
            'holdout_frames': list(HOLDOUT_SPLITS[TARGET_SEQUENCE]),
            'grid': {'min': float(THRESHOLD_GRID_05[0]), 'max': float(THRESHOLD_GRID_05[-1]), 'step': 0.01, 'points': int(len(THRESHOLD_GRID_05))},
            'selection_criterion': 'maximize per-proposal F1 on 05 calib only; ties -> higher precision, then higher recall, then lower threshold',
            'tie_break': ['f1_desc', 'precision_desc', 'recall_desc', 'threshold_asc'],
            'holdout_used_for_selection': False,
            'objects': calib_grid_objects,
            'note': 'Full 95-point grid selection curves for descriptive w=0.25, primary w=0.50, descriptive w=0.75, and p_H-alone 05-calib reference; primary w=0.50 selected threshold is frozen for holdout.',
        },
        'unified_strategy': strategy,
        'comparisons': comparisons,
        'gate': gate,
        'hypothesis': hypothesis,
        'quoted_references': q,
        'consistency': consistency,
        'limitations': limitations,
        'evaluation_only': {
            'training_performed': False,
            'new_checkpoints_saved': False,
            'temperature_refit_performed': False,
            'fusion_model_fit_performed': False,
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
        raise RuntimeError('result contains forbidden local/remote user/tmp paths: ' + ','.join(hits[:10]))

    out_path = out_dir / 'result.json'
    out_path.write_text(json.dumps(result, ensure_ascii=False, indent=2) + chr(10), encoding='utf-8')
    result_sha = sha256_file(out_path)
    print('[eval] wave=' + WAVE + ' device=' + str(dev) + ' members=' + str(len(MEMBER_IDS)))
    print('[eval] checkpoint_sha_verified=true raw_threshold_recomputed=' + repr(float(raw_threshold_recomputed)) + ' raw_05_F1=' + repr(float(raw_summary['target_05']['f1'])) + ' raw_05_AUROC=' + repr(float(raw_summary['target_05']['auroc'])))
    print('[eval] ensemble4_threshold_recomputed=' + repr(float(ens_thr_re)) + ' ensemble4_05_F1=' + repr(float(ens_summary['target_05']['f1'])) + ' ensemble4_05_AUROC=' + repr(float(ens_summary['target_05']['auroc'])))
    for w in FUSION_WEIGHTS:
        wk = weight_key(w)
        rec = weight_curve[wk]
        print('[eval] fusion ' + wk + ' role=' + rec['role'] + ' threshold=' + repr(float(rec['selected_threshold_on_05_calib'])) + ' 05_F1=' + repr(float(rec['holdout_metrics']['f1'])) + ' 05_AUROC=' + repr(float(rec['holdout_metrics']['auroc'])))
    print('[eval] gate=' + json.dumps({'status': gate['status'], 'all_checks_pass': gate['all_checks_pass'], 'failed_checks': gate['failed_checks'], 'checks': gate['checks']}, ensure_ascii=True, sort_keys=True))
    print('[eval] hypothesis=' + json.dumps({'verdict': hypothesis['verdict'], 'hypothesis_supported': hypothesis['hypothesis_supported'], 'failed_checks': hypothesis['failed_checks'], 'checks': hypothesis['checks']}, ensure_ascii=True, sort_keys=True))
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
