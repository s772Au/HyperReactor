"""MOT17 multi-sequence large_macro replication wave (seeds 435/436).

Reuses schema hyperreactor.mot17.proposal-calibration-multiseq-capacity/1 and the
prior capacity-wave protocol; only the large_macro MLP (7->64->32->1, fixed1920)
is trained here: one checkpoint (result_large_macro.pt) per seed. Temperature and
head/raw thresholds are selected on the merged 4-sequence calib split by NLL and
macro-F1 respectively; holdouts (including all of MOT17-05) never participate.
"""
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

SCHEMA = 'hyperreactor.mot17.proposal-calibration-multiseq-capacity/1'
WAVE = 'MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-WAVE-20270102'
FEATURE_NAMES = ['confidence', 'x_norm', 'y_norm', 'w_norm', 'h_norm', 'area_norm', 'aspect']
IOU_THRESHOLD = 0.5
FIXED_WIDTH = 1920.0
FIXED_HEIGHT = 1080.0
NORMALIZATION = 'fixed1920'
THRESHOLD_RULE = 'macro_f1_calib_4seq'
VARIANT_NAMES = ['large_macro']
VARIANT_SPECS = {
    'large_macro': {'label': 'large', 'hidden_sizes': [64, 32], 'description': 'MLP 7->64->32->1'},
}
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
PREVIOUS_MULTISEQ_CAPACITY_AGG_PATH = 'artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102/aggregate.json'
PREVIOUS_MULTISEQ_CAPACITY_AGG_SHA = '60cffef43ec7300ce9b72d733a797b4cb21e257e13f31463207663c804b4bc77'
PREVIOUS_MULTISEQ_LARGE_SEEDS433_434 = json.loads(r'''{"quoted":true,"threshold_rule":"macro_f1_calib_4seq","scope":"previous multi-sequence capacity wave, fixed1920 normalization, seeds 433/434, large_macro (MLP 7->64->32->1), identical train/calib/holdout frames; quoted, not recomputed","source_artifact":{"path":"artifacts/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102/aggregate.json","sha256":"60cffef43ec7300ce9b72d733a797b4cb21e257e13f31463207663c804b4bc77","schema":"hyperreactor.mot17.proposal-calibration-multiseq-capacity.aggregate/1","wave":"MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102"},"previous_gate":{"variant":"large_macro","status":"advisory_candidate","checks":{"verified_artifacts_and_zero_returncodes":true,"fixes_mot17_10_both_seeds":true,"seen_holdout_f1_non_inferior_seed_mean":true,"seen_holdout_auroc_greater_seed_mean":true,"unseen_05_f1_non_inferior_within_0_01_seed_mean":true,"head_threshold_seed_range_le_0_05":true},"failed_checks":[]},"per_seed":{"433":{"temperature":1.95,"threshold":0.2,"raw_threshold":0.62,"pooled_f1_head_threshold":0.21,"pooled_f1_raw_threshold":0.23,"head_calib_macro_f1":0.9593258952316122,"raw_calib_macro_f1":0.9283868533602119,"checkpoint_sha256":"3efe8ef1245bb782e6b8b0823adf48390d088332eee41b98b33b0988984f1b78","checkpoint_bytes":14873,"per_sequence":{"MOT17-02-FRCNN":{"head":{"f1":0.9753005464480875,"auroc":0.9734044446361837,"precision":0.957510729613734,"recall":0.9937639198218263},"raw_detector_baseline":{"f1":0.9087787078772269,"auroc":0.6050534682938141,"precision":0.8769676884838442,"recall":0.9429844097995546}},"MOT17-04-FRCNN":{"head":{"f1":0.9967443025294265,"auroc":0.9990276995420146,"precision":0.995995995995996,"recall":0.9974937343358395},"raw_detector_baseline":{"f1":0.9575993196452437,"auroc":0.4763810993281249,"precision":0.9292619665173308,"recall":0.987719298245614}},"MOT17-09-FRCNN":{"head":{"f1":0.9893162393162392,"auroc":0.9813829787234043,"precision":0.9935622317596566,"recall":0.9851063829787234},"raw_detector_baseline":{"f1":0.9782608695652174,"auroc":0.9829787234042553,"precision":1,"recall":0.9574468085106383}},"MOT17-10-FRCNN":{"head":{"f1":0.893137768465165,"auroc":0.8682934675214264,"precision":0.8419753086419753,"recall":0.950920245398773},"raw_detector_baseline":{"f1":0.883756345177665,"auroc":0.6504075357559882,"precision":0.8108989287377736,"recall":0.9709983268265476}},"MOT17-05-FRCNN":{"head":{"f1":0.9784095480756336,"auroc":0.8348181325983167,"precision":0.9694392771724688,"recall":0.9875473741201949},"raw_detector_baseline":{"f1":0.9620393460792463,"auroc":0.9437337838122895,"precision":0.985244040862656,"recall":0.9399025446670276}}}},"434":{"temperature":1.95,"threshold":0.22,"raw_threshold":0.62,"pooled_f1_head_threshold":0.23,"pooled_f1_raw_threshold":0.23,"head_calib_macro_f1":0.9579545547601978,"raw_calib_macro_f1":0.9283868533602119,"checkpoint_sha256":"8fac74f7f8d059066a925b3d94c774d7c2a99c594563fe2ee0140e4ad9c24fd8","checkpoint_bytes":14873,"per_sequence":{"MOT17-02-FRCNN":{"head":{"f1":0.9713905522288755,"auroc":0.9654028052654001,"precision":0.9673144876325088,"recall":0.9755011135857461},"raw_detector_baseline":{"f1":0.9087787078772269,"auroc":0.6050534682938141,"precision":0.8769676884838442,"recall":0.9429844097995546}},"MOT17-04-FRCNN":{"head":{"f1":0.9942312515675947,"auroc":0.9967777750565339,"precision":0.9949799196787149,"recall":0.993483709273183},"raw_detector_baseline":{"f1":0.9575993196452437,"auroc":0.4763810993281249,"precision":0.9292619665173308,"recall":0.987719298245614}},"MOT17-09-FRCNN":{"head":{"f1":0.9925133689839573,"auroc":0.9920212765957447,"precision":0.9978494623655914,"recall":0.9872340425531915},"raw_detector_baseline":{"f1":0.9782608695652174,"auroc":0.9829787234042553,"precision":1,"recall":0.9574468085106383}},"MOT17-10-FRCNN":{"head":{"f1":0.9096418732782369,"auroc":0.907725841861087,"precision":0.8987479586281981,"recall":0.920803123257111},"raw_detector_baseline":{"f1":0.883756345177665,"auroc":0.6504075357559882,"precision":0.8108989287377736,"recall":0.9709983268265476}},"MOT17-05-FRCNN":{"head":{"f1":0.9782167501014748,"auroc":0.8541298982555073,"precision":0.9778198539356234,"recall":0.9786139685977261},"raw_detector_baseline":{"f1":0.9620393460792463,"auroc":0.9437337838122895,"precision":0.985244040862656,"recall":0.9399025446670276}}}}},"per_sequence_seed_mean":{"MOT17-02-FRCNN":{"head":{"precision":0.9624126086231214,"recall":0.9846325167037862,"f1":0.9733455493384815,"accuracy":0.9544770504138449,"auroc":0.9694036249507919,"tp":2210.5,"fp":86.5,"fn":34.5,"tn":326.5,"threshold":0.21000000000000002,"proposal_count":2658,"gt_count":6506,"matched_gt":2245,"frame_gt_recall":0.3450660928373809},"raw_detector_baseline":{"precision":0.8769676884838442,"recall":0.9429844097995546,"f1":0.9087787078772269,"accuracy":0.8401053423626788,"auroc":0.6050534682938141,"tp":2117,"fp":297,"fn":128,"tn":116,"threshold":0.62,"proposal_count":2658,"gt_count":6506,"matched_gt":2245,"frame_gt_recall":0.3450660928373809},"head_auroc_threshold_independent":0.9694036249507919,"raw_auroc_threshold_independent":0.6050534682938141,"head_per_seed":{"433":{"precision":0.957510729613734,"recall":0.9937639198218263,"f1":0.9753005464480875,"accuracy":0.9574868322046651,"auroc":0.9734044446361837,"tp":2231,"fp":99,"fn":14,"tn":314,"threshold":0.2,"proposal_count":2658,"gt_count":6506,"matched_gt":2245,"frame_gt_recall":0.3450660928373809},"434":{"precision":0.9673144876325088,"recall":0.9755011135857461,"f1":0.9713905522288755,"accuracy":0.9514672686230248,"auroc":0.9654028052654001,"tp":2190,"fp":74,"fn":55,"tn":339,"threshold":0.22,"proposal_count":2658,"gt_count":6506,"matched_gt":2245,"frame_gt_recall":0.3450660928373809}},"raw_detector_baseline_per_seed":{"433":{"precision":0.8769676884838442,"recall":0.9429844097995546,"f1":0.9087787078772269,"accuracy":0.8401053423626788,"auroc":0.6050534682938141,"tp":2117,"fp":297,"fn":128,"tn":116,"threshold":0.62,"proposal_count":2658,"gt_count":6506,"matched_gt":2245,"frame_gt_recall":0.3450660928373809},"434":{"precision":0.8769676884838442,"recall":0.9429844097995546,"f1":0.9087787078772269,"accuracy":0.8401053423626788,"auroc":0.6050534682938141,"tp":2117,"fp":297,"fn":128,"tn":116,"threshold":0.62,"proposal_count":2658,"gt_count":6506,"matched_gt":2245,"frame_gt_recall":0.3450660928373809}}},"MOT17-04-FRCNN":{"head":{"precision":0.9954879578373554,"recall":0.9954887218045112,"f1":0.9954877770485107,"accuracy":0.9916220619036538,"auroc":0.9979027372992743,"tp":3972,"fp":18,"fn":18,"tn":289,"threshold":0.21000000000000002,"proposal_count":4297,"gt_count":7462,"matched_gt":3990,"frame_gt_recall":0.5347091932457786},"raw_detector_baseline":{"precision":0.9292619665173308,"recall":0.987719298245614,"f1":0.9575993196452437,"accuracy":0.9187805445659762,"auroc":0.4763810993281249,"tp":3941,"fp":300,"fn":49,"tn":7,"threshold":0.62,"proposal_count":4297,"gt_count":7462,"matched_gt":3990,"frame_gt_recall":0.5347091932457786},"head_auroc_threshold_independent":0.9979027372992743,"raw_auroc_threshold_independent":0.4763810993281249,"head_per_seed":{"433":{"precision":0.995995995995996,"recall":0.9974937343358395,"f1":0.9967443025294265,"accuracy":0.9939492669304165,"auroc":0.9990276995420146,"tp":3980,"fp":16,"fn":10,"tn":291,"threshold":0.2,"proposal_count":4297,"gt_count":7462,"matched_gt":3990,"frame_gt_recall":0.5347091932457786},"434":{"precision":0.9949799196787149,"recall":0.993483709273183,"f1":0.9942312515675947,"accuracy":0.9892948568768909,"auroc":0.9967777750565339,"tp":3964,"fp":20,"fn":26,"tn":287,"threshold":0.22,"proposal_count":4297,"gt_count":7462,"matched_gt":3990,"frame_gt_recall":0.5347091932457786}},"raw_detector_baseline_per_seed":{"433":{"precision":0.9292619665173308,"recall":0.987719298245614,"f1":0.9575993196452437,"accuracy":0.9187805445659762,"auroc":0.4763810993281249,"tp":3941,"fp":300,"fn":49,"tn":7,"threshold":0.62,"proposal_count":4297,"gt_count":7462,"matched_gt":3990,"frame_gt_recall":0.5347091932457786},"434":{"precision":0.9292619665173308,"recall":0.987719298245614,"f1":0.9575993196452437,"accuracy":0.9187805445659762,"auroc":0.4763810993281249,"tp":3941,"fp":300,"fn":49,"tn":7,"threshold":0.62,"proposal_count":4297,"gt_count":7462,"matched_gt":3990,"frame_gt_recall":0.5347091932457786}}},"MOT17-09-FRCNN":{"head":{"precision":0.995705847062624,"recall":0.9861702127659575,"f1":0.9909148041500982,"accuracy":0.9820675105485233,"auroc":0.9867021276595744,"tp":463.5,"fp":2,"fn":6.5,"tn":2,"threshold":0.21000000000000002,"proposal_count":474,"gt_count":781,"matched_gt":470,"frame_gt_recall":0.6017925736235595},"raw_detector_baseline":{"precision":1,"recall":0.9574468085106383,"f1":0.9782608695652174,"accuracy":0.9578059071729957,"auroc":0.9829787234042553,"tp":450,"fp":0,"fn":20,"tn":4,"threshold":0.62,"proposal_count":474,"gt_count":781,"matched_gt":470,"frame_gt_recall":0.6017925736235595},"head_auroc_threshold_independent":0.9867021276595744,"raw_auroc_threshold_independent":0.9829787234042553,"head_per_seed":{"433":{"precision":0.9935622317596566,"recall":0.9851063829787234,"f1":0.9893162393162392,"accuracy":0.9789029535864979,"auroc":0.9813829787234043,"tp":463,"fp":3,"fn":7,"tn":1,"threshold":0.2,"proposal_count":474,"gt_count":781,"matched_gt":470,"frame_gt_recall":0.6017925736235595},"434":{"precision":0.9978494623655914,"recall":0.9872340425531915,"f1":0.9925133689839573,"accuracy":0.9852320675105485,"auroc":0.9920212765957447,"tp":464,"fp":1,"fn":6,"tn":3,"threshold":0.22,"proposal_count":474,"gt_count":781,"matched_gt":470,"frame_gt_recall":0.6017925736235595}},"raw_detector_baseline_per_seed":{"433":{"precision":1,"recall":0.9574468085106383,"f1":0.9782608695652174,"accuracy":0.9578059071729957,"auroc":0.9829787234042553,"tp":450,"fp":0,"fn":20,"tn":4,"threshold":0.62,"proposal_count":474,"gt_count":781,"matched_gt":470,"frame_gt_recall":0.6017925736235595},"434":{"precision":1,"recall":0.9574468085106383,"f1":0.9782608695652174,"accuracy":0.9578059071729957,"auroc":0.9829787234042553,"tp":450,"fp":0,"fn":20,"tn":4,"threshold":0.62,"proposal_count":474,"gt_count":781,"matched_gt":470,"frame_gt_recall":0.6017925736235595}}},"MOT17-10-FRCNN":{"head":{"precision":0.8703616336350868,"recall":0.9358616843279419,"f1":0.9013898208717009,"accuracy":0.8418564675547916,"auroc":0.8880096546912567,"tp":1678,"fp":253,"fn":115,"tn":281,"threshold":0.21000000000000002,"proposal_count":2327,"gt_count":2718,"matched_gt":1793,"frame_gt_recall":0.6596762325239146},"raw_detector_baseline":{"precision":0.8108989287377736,"recall":0.9709983268265476,"f1":0.883756345177665,"accuracy":0.8031800601633003,"auroc":0.6504075357559882,"tp":1741,"fp":406,"fn":52,"tn":128,"threshold":0.62,"proposal_count":2327,"gt_count":2718,"matched_gt":1793,"frame_gt_recall":0.6596762325239146},"head_auroc_threshold_independent":0.8880096546912567,"raw_auroc_threshold_independent":0.6504075357559882,"head_per_seed":{"433":{"precision":0.8419753086419753,"recall":0.950920245398773,"f1":0.893137768465165,"accuracy":0.8246669531585733,"auroc":0.8682934675214264,"tp":1705,"fp":320,"fn":88,"tn":214,"threshold":0.2,"proposal_count":2327,"gt_count":2718,"matched_gt":1793,"frame_gt_recall":0.6596762325239146},"434":{"precision":0.8987479586281981,"recall":0.920803123257111,"f1":0.9096418732782369,"accuracy":0.8590459819510099,"auroc":0.907725841861087,"tp":1651,"fp":186,"fn":142,"tn":348,"threshold":0.22,"proposal_count":2327,"gt_count":2718,"matched_gt":1793,"frame_gt_recall":0.6596762325239146}},"raw_detector_baseline_per_seed":{"433":{"precision":0.8108989287377736,"recall":0.9709983268265476,"f1":0.883756345177665,"accuracy":0.8031800601633003,"auroc":0.6504075357559882,"tp":1741,"fp":406,"fn":52,"tn":128,"threshold":0.62,"proposal_count":2327,"gt_count":2718,"matched_gt":1793,"frame_gt_recall":0.6596762325239146},"434":{"precision":0.8108989287377736,"recall":0.9709983268265476,"f1":0.883756345177665,"accuracy":0.8031800601633003,"auroc":0.6504075357559882,"tp":1741,"fp":406,"fn":52,"tn":128,"threshold":0.62,"proposal_count":2327,"gt_count":2718,"matched_gt":1793,"frame_gt_recall":0.6596762325239146}}},"MOT17-05-FRCNN":{"head":{"precision":0.9736295655540461,"recall":0.9830806713589605,"f1":0.9783131490885542,"accuracy":0.9581600831600832,"auroc":0.844474015426912,"tp":3631.5,"fp":98.5,"fn":62.5,"tn":55.5,"threshold":0.21000000000000002,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989},"raw_detector_baseline":{"precision":0.985244040862656,"recall":0.9399025446670276,"f1":0.9620393460792463,"accuracy":0.9287941787941788,"auroc":0.9437337838122895,"tp":3472,"fp":52,"fn":222,"tn":102,"threshold":0.62,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989},"head_auroc_threshold_independent":0.844474015426912,"raw_auroc_threshold_independent":0.9437337838122895,"head_per_seed":{"433":{"precision":0.9694392771724688,"recall":0.9875473741201949,"f1":0.9784095480756336,"accuracy":0.9581600831600832,"auroc":0.8348181325983167,"tp":3648,"fp":115,"fn":46,"tn":39,"threshold":0.2,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989},"434":{"precision":0.9778198539356234,"recall":0.9786139685977261,"f1":0.9782167501014748,"accuracy":0.9581600831600832,"auroc":0.8541298982555073,"tp":3615,"fp":82,"fn":79,"tn":72,"threshold":0.22,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989}},"raw_detector_baseline_per_seed":{"433":{"precision":0.985244040862656,"recall":0.9399025446670276,"f1":0.9620393460792463,"accuracy":0.9287941787941788,"auroc":0.9437337838122895,"tp":3472,"fp":52,"fn":222,"tn":102,"threshold":0.62,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989},"434":{"precision":0.985244040862656,"recall":0.9399025446670276,"f1":0.9620393460792463,"accuracy":0.9287941787941788,"auroc":0.9437337838122895,"tp":3472,"fp":52,"fn":222,"tn":102,"threshold":0.62,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989}}}},"aggregation_seed_mean":{"seen_seq_holdouts":{"sequences":["MOT17-02-FRCNN","MOT17-04-FRCNN","MOT17-09-FRCNN","MOT17-10-FRCNN"],"sequence_count":4,"pooled":{"head":{"precision":0.9587288710604912,"recall":0.9795245940221229,"f1":0.9689579137393046,"accuracy":0.9453157031570316,"auroc":0.9698856478340925,"tp":8324,"fp":359.5,"fn":174,"tn":898.5,"threshold":0.21000000000000002,"proposal_count":9756,"gt_count":17467,"matched_gt":8498,"frame_gt_recall":0.4865174328734184},"raw_detector_baseline":{"precision":0.8915910073497623,"recall":0.9706989879971758,"f1":0.9294647887323944,"accuracy":0.8716687166871668,"auroc":0.6131306122342075,"tp":8249,"fp":1003,"fn":249,"tn":255,"threshold":0.62,"proposal_count":9756,"gt_count":17467,"matched_gt":8498,"frame_gt_recall":0.4865174328734184}},"macro":{"head":{"precision":0.9559920117895468,"recall":0.9755382839005492,"f1":0.9652844878521978,"accuracy":0.9425057726052034,"auroc":0.9605045361502244,"tp":2081,"fp":89.875,"fn":43.5,"tn":224.625,"threshold":0.21000000000000002,"proposal_count":2439,"gt_count":4366.75,"matched_gt":2124.5,"frame_gt_recall":0.5353110230576584},"raw_detector_baseline":{"precision":0.9042821459347372,"recall":0.9647872108455886,"f1":0.9320988105663383,"accuracy":0.8799679635662377,"auroc":0.6787052066955457,"tp":2062.25,"fp":250.75,"fn":62.25,"tn":63.75,"threshold":0.62,"proposal_count":2439,"gt_count":4366.75,"matched_gt":2124.5,"frame_gt_recall":0.5353110230576584}},"head_auroc_threshold_independent":{"pooled":0.9698856478340925,"macro":0.9605045361502244}},"unseen_05":{"sequences":["MOT17-05-FRCNN"],"sequence_count":1,"pooled":{"head":{"precision":0.9736295655540461,"recall":0.9830806713589605,"f1":0.9783131490885542,"accuracy":0.9581600831600832,"auroc":0.844474015426912,"tp":3631.5,"fp":98.5,"fn":62.5,"tn":55.5,"threshold":0.21000000000000002,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989},"raw_detector_baseline":{"precision":0.985244040862656,"recall":0.9399025446670276,"f1":0.9620393460792463,"accuracy":0.9287941787941788,"auroc":0.9437337838122895,"tp":3472,"fp":52,"fn":222,"tn":102,"threshold":0.62,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989}},"macro":{"head":{"precision":0.9736295655540461,"recall":0.9830806713589605,"f1":0.9783131490885542,"accuracy":0.9581600831600832,"auroc":0.844474015426912,"tp":3631.5,"fp":98.5,"fn":62.5,"tn":55.5,"threshold":0.21000000000000002,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989},"raw_detector_baseline":{"precision":0.985244040862656,"recall":0.9399025446670276,"f1":0.9620393460792463,"accuracy":0.9287941787941788,"auroc":0.9437337838122895,"tp":3472,"fp":52,"fn":222,"tn":102,"threshold":0.62,"proposal_count":3848,"gt_count":6917,"matched_gt":3694,"frame_gt_recall":0.5340465519733989}},"head_auroc_threshold_independent":{"pooled":0.844474015426912,"macro":0.844474015426912}},"all":{"sequences":["MOT17-02-FRCNN","MOT17-04-FRCNN","MOT17-09-FRCNN","MOT17-10-FRCNN","MOT17-05-FRCNN"],"sequence_count":5,"pooled":{"head":{"precision":0.9632007118189809,"recall":0.9806020341207349,"f1":0.9717797738097419,"accuracy":0.9489488385768892,"auroc":0.9562672406742359,"tp":11955.5,"fp":458,"fn":236.5,"tn":954,"threshold":0.21000000000000002,"proposal_count":13604,"gt_count":24384,"matched_gt":12192,"frame_gt_recall":0.5},"raw_detector_baseline":{"precision":0.9174232936756418,"recall":0.9613681102362205,"f1":0.9388817686638898,"accuracy":0.8878271096736254,"auroc":0.6337993078636063,"tp":11721,"fp":1055,"fn":471,"tn":357,"threshold":0.62,"proposal_count":13604,"gt_count":24384,"matched_gt":12192,"frame_gt_recall":0.5}},"macro":{"head":{"precision":0.9595195225424467,"recall":0.9770467613922316,"f1":0.967890220099469,"accuracy":0.9456366347161793,"auroc":0.937298432005562,"tp":2391.1000000000004,"fp":91.6,"fn":47.3,"tn":190.8,"threshold":0.21000000000000002,"proposal_count":2720.8,"gt_count":4876.8,"matched_gt":2438.4,"frame_gt_recall":0.5350581288408065},"raw_detector_baseline":{"precision":0.920474524920321,"recall":0.9598102776098765,"f1":0.9380869176689199,"accuracy":0.889733206611826,"auroc":0.7317109221188944,"tp":2344.2,"fp":211,"fn":94.2,"tn":71.4,"threshold":0.62,"proposal_count":2720.8,"gt_count":4876.8,"matched_gt":2438.4,"frame_gt_recall":0.5350581288408065}},"head_auroc_threshold_independent":{"pooled":0.9562672406742359,"macro":0.937298432005562}},"prior_transfer_scope_04_05_09_10":{"sequences":["MOT17-04-FRCNN","MOT17-05-FRCNN","MOT17-09-FRCNN","MOT17-10-FRCNN"],"sequence_count":4,"pooled":{"head":{"precision":0.9633790517049716,"recall":0.9796923695586609,"f1":0.9714249365277356,"accuracy":0.9476064315731774,"auroc":0.9533735001715298,"tp":9745,"fp":371.5,"fn":202,"tn":627.5,"threshold":0.21000000000000002,"proposal_count":10946,"gt_count":17878,"matched_gt":9947,"frame_gt_recall":0.5563821456538762},"raw_detector_baseline":{"precision":0.9268480988226211,"recall":0.9655172413793104,"f1":0.945787581860259,"accuracy":0.8994153115293257,"auroc":0.6390697020535163,"tp":9604,"fp":758,"fn":343,"tn":241,"threshold":0.62,"proposal_count":10946,"gt_count":17878,"matched_gt":9947,"frame_gt_recall":0.5563821456538762}},"macro":{"head":{"precision":0.9587962510222781,"recall":0.9751503225643428,"f1":0.966526387789716,"accuracy":0.9434265307917629,"auroc":0.9292721337692543,"tp":2436.25,"fp":92.875,"fn":50.5,"tn":156.875,"threshold":0.21000000000000002,"proposal_count":2736.5,"gt_count":4469.5,"matched_gt":2486.75,"frame_gt_recall":0.5825561378416629},"raw_detector_baseline":{"precision":0.9313512340294401,"recall":0.9640167445624569,"f1":0.9454139701168431,"accuracy":0.9021401726741127,"auroc":0.7633752855751644,"tp":2401,"fp":189.5,"fn":85.75,"tn":60.25,"threshold":0.62,"proposal_count":2736.5,"gt_count":4469.5,"matched_gt":2486.75,"frame_gt_recall":0.5825561378416629}},"head_auroc_threshold_independent":{"pooled":0.9533735001715298,"macro":0.9292721337692543}},"prior_same_resolution_04_09_10":{"sequences":["MOT17-04-FRCNN","MOT17-09-FRCNN","MOT17-10-FRCNN"],"sequence_count":3,"pooled":{"head":{"precision":0.9574056578856824,"recall":0.9776907084599392,"f1":0.9673819691980174,"accuracy":0.9418850380388841,"auroc":0.9722776380946613,"tp":6113.5,"fp":273,"fn":139.5,"tn":572,"threshold":0.21000000000000002,"proposal_count":7098,"gt_count":10961,"matched_gt":6253,"frame_gt_recall":0.5704771462457805},"raw_detector_baseline":{"precision":0.896753436677391,"recall":0.980649288341596,"f1":0.9368268275914751,"accuracy":0.8834883065652297,"auroc":0.6122301531951054,"tp":6132,"fp":706,"fn":121,"tn":139,"threshold":0.62,"proposal_count":7098,"gt_count":10961,"matched_gt":6253,"frame_gt_recall":0.5704771462457805}},"macro":{"head":{"precision":0.953851812845022,"recall":0.9725068729661368,"f1":0.96259746735677,"accuracy":0.9385153466689895,"auroc":0.9575381732167019,"tp":2037.8333333333335,"fp":91,"fn":46.5,"tn":190.66666666666666,"threshold":0.21000000000000002,"proposal_count":2366,"gt_count":3653.6666666666665,"matched_gt":2084.3333333333335,"frame_gt_recall":0.5987259997977509},"raw_detector_baseline":{"precision":0.9133869650850347,"recall":0.9720548111942667,"f1":0.9398721781293754,"accuracy":0.8932555039674241,"auroc":0.7032557861627895,"tp":2044,"fp":235.33333333333334,"fn":40.333333333333336,"tn":46.333333333333336,"threshold":0.62,"proposal_count":2366,"gt_count":3653.6666666666665,"matched_gt":2084.3333333333335,"frame_gt_recall":0.5987259997977509}},"head_auroc_threshold_independent":{"pooled":0.9722776380946613,"macro":0.9575381732167019}}}}''')

QUOTED_REFERENCES = {
    'quoted': True,
    'status': 'quoted_from_previous_artifact_not_recomputed_in_this_wave',
    'note': 'Previous multi-sequence capacity wave large_macro results (seeds 433/434, fixed1920, macro-F1 calib thresholds, identical train/calib/holdout ranges) are quoted from the prior local aggregate artifact (SHA-256 60cffef43ec7300ce9b72d733a797b4cb21e257e13f31463207663c804b4bc77, verified by this wave runner) and were not recomputed here. This wave only adds seeds 435/436 for the same large_macro configuration; the previous wave also reported small_macro diagnostics which are not retrained or compared as primary evidence here.',
    'previous_multiseq_capacity_large_seeds433_434': PREVIOUS_MULTISEQ_LARGE_SEEDS433_434,
}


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


def build_features(rows, variant=NORMALIZATION, im_width=None, im_height=None):
    if variant != NORMALIZATION:
        raise ValueError('only fixed1920 normalization is supported in this wave; got ' + repr(variant))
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
        'note': 'Only fixed1920 is trained in this wave. MOT17-02/04/09/10 are natively 1920x1080; unseen MOT17-05 is 640x480 and its geometry features are resolution-shifted, matching the fixed1920 protocol where prior fixed1920 outweighed native normalization.',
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


def train_variant(Xtr, ytr, seed, epochs, batch_size, dev, hidden_sizes):
    # Reset RNG to the seed before each variant. Both variants share the same
    # labels and optimization protocol, but differing parameter shapes consume
    # different amounts of RNG during initialization; shuffle streams are
    # therefore not asserted identical across capacities.
    set_seed(int(seed))
    model = ProposalCalibrator(hidden_sizes=hidden_sizes, d=len(FEATURE_NAMES)).to(dev)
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
    norm_desc = normalization_description()
    architectures = {variant: architecture_description(variant) for variant in VARIANT_NAMES}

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

    # fixed1920 train/calib features are identical across variants; build once.
    X_train_parts = {
        seq: build_features(data[seq]['train']['rows'], NORMALIZATION, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
        for seq in TRAIN_SEQUENCES
    }
    X_train = np.concatenate([X_train_parts[seq] for seq in TRAIN_SEQUENCES])
    if len(X_train) != len(y_train):
        raise RuntimeError('train feature/label length mismatch')
    X_calib_parts = {
        seq: build_features(data[seq]['calib']['rows'], NORMALIZATION, seq_infos[seq]['imWidth'], seq_infos[seq]['imHeight'])
        for seq in CALIB_SEQUENCES
    }
    X_calib = np.concatenate([X_calib_parts[seq] for seq in CALIB_SEQUENCES])
    if len(X_calib) != len(y_calib):
        raise RuntimeError('calib feature/label length mismatch')
    calib_y_by_seq = {seq: data[seq]['calib']['y'] for seq in CALIB_SEQUENCES}
    calib_raw_by_seq = {seq: X_calib_parts[seq][:, 0].astype(np.float64) for seq in CALIB_SEQUENCES}
    if sum(len(v) for v in calib_y_by_seq.values()) != len(y_calib):
        raise RuntimeError('calib per-sequence label length mismatch')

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
        architecture = architectures[variant]
        train_started = time.perf_counter()
        model, train_info = train_variant(
            X_train, y_train, seed, epochs, batch_size, dev, VARIANT_SPECS[variant]['hidden_sizes']
        )
        train_seconds = float(time.perf_counter() - train_started)

        calib_logits = predict_logits(model, X_calib, dev)
        temperature, calib_nll = select_temperature(calib_logits, y_calib)
        calib_probs = sigmoid(calib_logits / float(temperature))
        calib_probs_by_seq = {}
        offset = 0
        for seq in CALIB_SEQUENCES:
            n = len(calib_y_by_seq[seq])
            calib_probs_by_seq[seq] = calib_probs[offset:offset + n]
            offset += n
        if offset != len(calib_probs):
            raise RuntimeError('calib per-sequence probability slicing length mismatch')

        head_threshold, head_macro_at_selected = select_macro_f1_threshold(
            calib_probs_by_seq, calib_y_by_seq, CALIB_SEQUENCES
        )
        raw_threshold, raw_macro_at_selected = select_macro_f1_threshold(
            calib_raw_by_seq, calib_y_by_seq, CALIB_SEQUENCES
        )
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
            'note': 'Temperature, head threshold and raw detector threshold were selected only on the merged calib split (MOT17-02 301-400, MOT17-04 701-900, MOT17-09 351-450, MOT17-10 401-500). Holdout/test frames (including all of MOT17-05) were never used for selection. The primary head and raw thresholds use macro F1 over the four calib sequences; pooled-F1 thresholds are recorded and evaluated as a secondary control only. Protocol identical to the previous capacity wave (seeds 433/434).',
            'threshold_rule': THRESHOLD_RULE,
            'calib_sequences': list(CALIB_SEQUENCES),
            'calib_split': {seq: split_cfg[seq]['calib'] for seq in CALIB_SEQUENCES},
            'calib_rows': int(len(y_calib)),
            'calib_positive_proposals': int((y_calib == 1).sum()),
            'calib_negative_proposals': int((y_calib == 0).sum()),
            'per_sequence_calib_rows': {
                seq: {
                    'frames': split_cfg[seq]['calib'],
                    'rows': int(len(calib_y_by_seq[seq])),
                    'positive_proposals': int((calib_y_by_seq[seq] == 1).sum()),
                    'negative_proposals': int((calib_y_by_seq[seq] == 0).sum()),
                } for seq in CALIB_SEQUENCES
            },
            'temperature': {
                'split': 'merged calib',
                'criterion': 'minimum NLL of sigmoid(logits / temperature) on merged calib; ties -> closer to 1.0',
                'grid': temperature_grid_payload,
                'selected': float(temperature),
                'calib_nll': float(calib_nll),
            },
            'head_threshold': {
                'split': 'calib',
                'rule': THRESHOLD_RULE,
                'criterion': 'maximize macro F1 = unweighted mean of the 4 per-sequence calib F1 values at each threshold; ties -> higher macro precision, then higher macro recall, then lower threshold',
                'grid': grid_payload,
                'selected': float(head_threshold),
                'macro_calib': head_macro_at_selected,
                'pooled_calib_at_selected_threshold': head_pooled_calib_at_selected,
            },
            'raw_detector_threshold': {
                'split': 'calib',
                'rule': THRESHOLD_RULE,
                'criterion': 'maximize macro F1 = unweighted mean of the 4 per-sequence calib F1 values at each threshold using raw detector confidence; ties -> higher macro precision, then higher macro recall, then lower threshold',
                'grid': grid_payload,
                'selected': float(raw_threshold),
                'macro_calib': raw_macro_at_selected,
                'pooled_calib_at_selected_threshold': raw_pooled_calib_at_selected,
            },
            'pooled_f1_threshold_control': {
                'note': 'Secondary control only: pooled (micro) F1 threshold selection on the merged calib split. Never used for primary holdout metrics or checkpoint selection.',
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

        aggregation = {}
        for group_name, names in group_specs.items():
            ys = [seq_cache[s]['y'] for s in names]
            metas_group = [seq_cache[s]['meta'] for s in names]
            pooled_head = pooled_eval([seq_cache[s]['probs'] for s in names], ys, metas_group, head_threshold)
            pooled_raw = pooled_eval([seq_cache[s]['raw_conf'] for s in names], ys, metas_group, raw_threshold)
            macro_head = mean_float_dicts([core_metrics(per_sequence[s]['head']) for s in names], CORE_METRIC_KEYS)
            macro_raw = mean_float_dicts([core_metrics(per_sequence[s]['raw_detector_baseline']) for s in names], CORE_METRIC_KEYS)
            ctrl_pooled_head = pooled_eval([seq_cache[s]['probs'] for s in names], ys, metas_group, pooled_head_threshold)
            ctrl_pooled_raw = pooled_eval([seq_cache[s]['raw_conf'] for s in names], ys, metas_group, pooled_raw_threshold)
            ctrl_macro_head = mean_float_dicts(
                [core_metrics(per_sequence[s]['head_pooled_threshold_control']) for s in names], CORE_METRIC_KEYS
            )
            ctrl_macro_raw = mean_float_dicts(
                [core_metrics(per_sequence[s]['raw_pooled_threshold_control']) for s in names], CORE_METRIC_KEYS
            )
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
            'architecture': architecture,
            'normalization': norm_desc,
            'threshold_rule': THRESHOLD_RULE,
            'pooled_f1_head_threshold': float(pooled_head_threshold),
            'pooled_f1_raw_threshold': float(pooled_raw_threshold),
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
        }
        variant_training = {
            'variant': variant,
            'architecture': architecture,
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
            'threshold_selection_rule': THRESHOLD_RULE,
            'threshold_selection_split': 'merged calib (per-sequence macro F1 over 4 calib sequences)',
            'raw_threshold_selection_split': 'merged calib (per-sequence macro F1 over 4 calib sequences, raw detector confidence)',
            'holdout_used_for_selection': False,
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
                'pooled_threshold_control': {
                    'note': 'Secondary control only: thresholds selected by pooled (micro) F1 on the merged calib split; primary holdout metrics above use macro-F1 thresholds.',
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
                        grp: aggregation[grp]['pooled_threshold_control'] for grp in group_specs
                    },
                },
            },
        }

    wall_seconds_total = float(time.perf_counter() - started)
    finished_unix = time.time()

    splits_payload = {
        'protocol': 'Per-sequence temporal frame splits, identical to the prior multi-sequence capacity wave (seeds 433/434). MOT17-05-FRCNN is completely held out (no train or calib frames).',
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
        'holdout_test': {
            'sequences': list(TEST_SEQUENCES),
            'frames_total': int(sum(test_meta[s]['frame_count'] for s in TEST_SEQUENCES)),
            'proposals_total': int(sum(test_meta[s]['det_boxes'] for s in TEST_SEQUENCES)),
            'gt_total': int(sum(test_meta[s]['gt_boxes'] for s in TEST_SEQUENCES)),
            'matched_gt_total': int(sum(test_meta[s]['matched_gt'] for s in TEST_SEQUENCES)),
        },
        'holdout_used_for_training': False,
        'holdout_used_for_selection': False,
    }

    training_payload = {
        'model_family': 'ProposalCalibrator MLP',
        'architecture_by_variant': {variant: architectures[variant] for variant in VARIANT_NAMES},
        'feature_names': FEATURE_NAMES,
        'loss': 'weighted_bce',
        'weighting': 'torch.nn.functional.binary_cross_entropy_with_logits with pos_weight=train_neg/train_pos computed once from the shared train split labels',
        'optimizer': 'AdamW(lr=0.01, weight_decay=0.0001)',
        'lr': 0.01,
        'weight_decay': 0.0001,
        'epochs': int(epochs),
        'batch_size': int(batch_size),
        'seed': int(seed),
        'wave': WAVE,
        'variants': list(VARIANT_NAMES),
        'seeding': 'random.seed + numpy.random.seed + torch.manual_seed (+ torch.cuda.manual_seed_all) reset to the seed before constructing the large_macro model, matching the previous capacity wave per-variant reset so seeds 435/436 use the same initialization and shuffle protocol as seeds 433/434',
        'per_variant': {variant: variants_payload[variant]['training'] for variant in VARIANT_NAMES},
        'train_positive_proposals': {variant: variants_payload[variant]['training']['train_positive_proposals'] for variant in VARIANT_NAMES},
        'train_negative_proposals': {variant: variants_payload[variant]['training']['train_negative_proposals'] for variant in VARIANT_NAMES},
        'positive_weight': {variant: variants_payload[variant]['training']['positive_weight'] for variant in VARIANT_NAMES},
        'temperature': {variant: variants_payload[variant]['temperature'] for variant in VARIANT_NAMES},
        'threshold': {variant: variants_payload[variant]['threshold'] for variant in VARIANT_NAMES},
        'raw_threshold': {variant: variants_payload[variant]['raw_threshold'] for variant in VARIANT_NAMES},
        'temperature_selection_split': 'merged calib',
        'threshold_selection_rule': THRESHOLD_RULE,
        'threshold_selection_split': 'calib (4 sequences; macro F1)',
        'raw_threshold_selection_split': 'calib (4 sequences; macro F1 on raw detector confidence)',
        'holdout_used_for_selection': False,
    }

    payload = {
        'schema': SCHEMA,
        'wave': WAVE,
        'replication_of': {
            'previous_wave': 'MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-WAVE-20270102',
            'previous_aggregate_sha256': PREVIOUS_MULTISEQ_CAPACITY_AGG_SHA,
            'variant': 'large_macro',
            'new_seeds': [int(seed)],
            'previous_seeds': [433, 434],
        },
        'source': 'MOT17 FRCNN detector proposals (det.txt) and GT annotations (gt.txt) for 5 sequences; multi-sequence joint training with fixed 1920x1080 normalization; large_macro MLP (7->64->32->1) seed-replication wave (seeds 435/436) under macro-F1 threshold selection on 4 calib sequences; advisory-only, effect-free',
        'sequence_list': list(SEQUENCES),
        'seed': int(seed),
        'seeds': [int(seed)],
        'variants': list(VARIANT_NAMES),
        'normalization': NORMALIZATION,
        'normalization_description': norm_desc,
        'normalization_policy_note': 'fixed1920 only in this wave (constants 1920x1080 for every sequence), identical to the previous capacity wave; no native branch is trained here.',
        'threshold_rule': {
            'name': THRESHOLD_RULE,
            'protocol_note': 'predeclared macro-F1 calib rule identical to the previous capacity wave (seeds 433/434); only the large_macro configuration is retrained with seeds 435/436',
            'primary_head_threshold': 'macro F1 over the 4 calib sequences (02/04/09/10 own calib frames), tie -> higher macro precision, then higher macro recall, then lower threshold',
            'primary_raw_threshold': 'same macro-F1 rule applied to raw detector confidence',
            'temperature': 'NLL grid on merged calib only',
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
            'head_auroc_threshold_independent': 'AUROC is rank-based and independent of decision threshold (and invariant to positive temperature scaling); per-sequence values are in per_sequence_metrics and group values in aggregation',
            'primary_threshold_rule': 'macro F1 over 4 calib sequences for both head and raw confidence thresholds; temperature by NLL on merged calib',
            'pooled_threshold_control': 'secondary metrics recomputed with pooled-F1-selected thresholds on the merged calib split; primary metrics always use macro-F1 thresholds',
        },
        'comparison_references': QUOTED_REFERENCES,
        'contract': dict(CONTRACT),
        'limitations': [
            'This is a seed-replication wave: only the large_macro MLP (7->64->32->1) is trained, with seeds 435/436 varying initialization and shuffling on the same single fixed temporal split; small_macro was not retrained and its prior diagnostic findings are unchanged.',
            'The macro-F1 threshold-selection rule (mean of per-sequence F1 over the four calib sequences 02/04/09/10, tie-break higher macro precision then recall then lower threshold) and temperature-by-NLL protocol are predeclared and identical to the previous capacity wave; pooled-F1 thresholds are secondary controls only. No holdout/test frame was used for temperature, threshold or model selection.',
            'MOT17-05-FRCNN (640x480, 837 frames) is completely held out: it never contributes train or calib frames or selection rows; it serves as an unseen-sequence and resolution-domain-shift test under fixed1920 normalization.',
            'Thresholds selected on 02/04/09/10 calib are transferred unchanged to all holdout sequences including unseen 05; no target-domain reselection is done.',
            'Proposal matching is single-frame IoU>=0.5 with confidence-greedy one-to-one GT assignment; duplicate/unmatched detections are FP. Results do not measure tracking or association performance.',
            'Raw detector baseline uses raw detector confidence with a threshold selected by the same macro-F1 rule on calib; it is a per-proposal confidence baseline, not a full tracking baseline.',
            'MOT17-09-FRCNN has very few negative proposals, so its AUROC is high-variance and should be interpreted alongside counts and raw baseline.',
            'Thresholds are chosen on a discrete grid [0.05, 1.0] step 0.01; the macro-F1 objective weights each calib sequence equally regardless of proposal count.',
            'Single fixed temporal train/calib/holdout split per sequence; new seeds 435/436 vary initialization and shuffling only; no repeated split sampling or cross-seed positional replacement is performed. Two prior seeds 433/434 are quoted, not re-trained.',
            'The calibration head is advisory-only and effect-free; it cannot grant Trigger or execution permission, and no execution path is invoked by this training/evaluation wave.',
            'Previous seeds 433/434 large_macro results in comparison_references are quoted from the prior local aggregate artifact (SHA-256 60cffef43ec7300ce9b72d733a797b4cb21e257e13f31463207663c804b4bc77) and were not recomputed in this wave; the prior wave also reported small_macro variants that are not part of this replication wave.',
            'Only 4 non-05 sequences provide training/calibration data; results apply to MOT17 FRCNN proposal classification in this protocol and do not establish generalization to other detectors, datasets, or tracking metrics.',
            'Raw frames, GT annotations and detector proposal files remain private and are not copied into any repository; only hashes, counts and metrics are recorded.',
        ],
        'provenance': {
            'sequences': provenance,
            'raw_files_published': False,
            'private_data_policy': 'gt.txt/det.txt/seqinfo.ini were uploaded only to temporary remote GPUHub directories and cleaned afterward; only hashes, counts and metrics are recorded in this artifact.',
            'checkpoints': checkpoint_meta,
            'reference_artifact_sha256': {
                'previous_multiseq_capacity_aggregate': PREVIOUS_MULTISEQ_CAPACITY_AGG_SHA,
                'previous_multiseq_capacity_aggregate_path': PREVIOUS_MULTISEQ_CAPACITY_AGG_PATH,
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
                    'head': {k: variants_payload[variant]['metrics']['per_sequence'][seq]['head'][k] for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold')},
                    'raw_detector_baseline': {k: variants_payload[variant]['metrics']['per_sequence'][seq]['raw_detector_baseline'][k] for k in ('precision', 'recall', 'f1', 'accuracy', 'auroc', 'threshold')},
                } for seq in TEST_SEQUENCES
            } for variant in VARIANT_NAMES
        },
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
        'determinism': payload['determinism'],
        'timing': payload['timing'],
        'device': payload['device'],
        'device_info': payload['device_info'],
    }
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
    return payload


def build_parser():
    ap = argparse.ArgumentParser(description='MOT17 multi-sequence detector-proposal calibration head: large_macro (7->64->32->1) seed replication wave with macro-F1 threshold selection under fixed1920 normalization')
    ap.add_argument('--data-root', type=Path, required=True)
    ap.add_argument('--out', type=Path, required=True)
    ap.add_argument('--seed', type=int, default=435)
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
