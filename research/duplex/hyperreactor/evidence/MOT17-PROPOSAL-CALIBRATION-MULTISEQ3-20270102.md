# MOT17 proposal-calibration large_macro seed replication seeds 435/436 and four-seed status review (2027-01-02)

Status: diagnostic. Same multi-sequence splits, fixed 1920x1080 normalization and macro-F1 threshold rule as the prior capacity wave; only large_macro (MLP 7->64->32->1) is retrained with seeds 435/436. Raw MOT17 det/gt files remain private and untracked. Proposal matching is per-frame IoU>=0.5 class==1/mark==1 greedy one-to-one; advisory/effect-free only.

Both new seeds fail the predeclared admission gate: seed435 MOT17-10 holdout F1 0.8720 is below raw 0.8838 (seed436 0.8855 is above raw), the seeds435/436 MOT17-10 mean 0.8787 is below raw, and the head threshold range across seeds435/436 is 0.07 (0.18/0.25) > 0.05. The combined four-seed 433-436 gate is also diagnostic_only: only 3/4 seeds exceed raw at MOT17-10 and the four-seed threshold range is .07 (0.20/0.22/0.18/0.25). Therefore seeds435/436 are diagnostic and the earlier seeds433/434 large_macro checkpoints are downgraded from advisory-candidate to diagnostic in the manifest; the prior two-seed evidence files remain unchanged as historical record. All four seeds are reported and no seed is selected.

| sequence (holdout frames) | raw F1 / AUROC | seeds433/434 F1 / AUROC | seeds435/436 F1 / AUROC | four-seed mean F1 / AUROC | four-seed F1 range |
| --- | ---: | ---: | ---: | ---: | ---: |
| MOT17-02-FRCNN ([401, 600]) | 0.9088 / 0.6051 | 0.9733 / 0.9694 | 0.9495 / 0.9651 | 0.9614 / 0.9673 | 0.0312 |
| MOT17-04-FRCNN ([901, 1050]) | 0.9576 / 0.4764 | 0.9955 / 0.9979 | 0.9863 / 0.9962 | 0.9909 / 0.9970 | 0.0188 |
| MOT17-09-FRCNN ([451, 525]) | 0.9783 / 0.9830 | 0.9909 / 0.9867 | 0.9849 / 0.9904 | 0.9879 / 0.9886 | 0.0131 |
| MOT17-10-FRCNN ([501, 654]) | 0.8838 / 0.6504 | 0.9014 / 0.8880 | 0.8787 / 0.7932 | 0.8901 / 0.8406 | 0.0377 |
| MOT17-05-FRCNN ([1, 837]) | 0.9620 / 0.9437 | 0.9783 / 0.8445 | 0.9746 / 0.8498 | 0.9765 / 0.8471 | 0.0066 |

MOT17-10 detail: per-seed F1 433 .8931 / 434 .9096 / 435 .8720 / 436 .8855 (raw .8838); four-seed mean 0.8901, range 0.0377 vs quoted seeds433/434 mean 0.9014, range 0.0165. Four-seed AUROC mean 0.8406 (range 0.1152) is above raw 0.6504, but seed435 and seed436 AUROC (0.7925/0.7938) fall well below seeds433/434 (0.8683/0.9077). Head thresholds and temperatures per seed: 433 .20/1.95, 434 .22/1.95, 435 .18/2.425, 436 .25/2.2; raw macro-F1 threshold is .62 for all seeds (unchanged from prior wave).

Seen holdouts (02/04/09): four-seed head F1 means .9614/.9909/.9879 (ranges .0312/.0188/.0131), all above raw F1; AUROC means .9673/.9970/.9886, above raw AUROC. Unseen MOT17-05 (640x480, 837 frames): raw F1/AUROC .9620/.9437; seeds435/436 head F1 0.9746 and four-seed mean 0.9765 (range 0.0066), all seeds at/above raw F1 minus .01; 05 AUROC four-seed mean 0.8471 remains below raw .9437. Four-seed means remaining above raw do not override the per-seed and threshold-stability failures: this is a negative seed-replication result showing the earlier two-seed candidate was seed-sensitive.

Gate detail (diagnostic_only for seeds435/436 and for four-seed 433-436): both assessments require fixes_mot17_10 on all evaluated seeds and head threshold range <= .05; both fail, and the seeds435/436 seen-holdout F1 non-inferiority mean check also fails because MOT17-10 mean is below raw. Artifact/returncode verification, seen-holdout AUROC improvement, unseen-05 F1 non-inferiority within .01 pass. Seeds433/434 are quoted from the previous capacity-wave aggregate (SHA-256 verified; see evidence JSON previous_source), not recomputed here. Single fixed split, no tracking/association claim, no holdout selection; private raw data not published.

Checkpoints

- `mot17-proposal-multiseq3-seed435-large_macro-20270102.pt` (14873 bytes, SHA-256 `58c41db6017695c97c824bb53107dfb4100dba7bcb195cbefda1ddc96b71dab2`, diagnostic)
- `mot17-proposal-multiseq3-seed436-large_macro-20270102.pt` (14873 bytes, SHA-256 `332c08224cd1f46a666f666330b7146a3edbc6ff7fdf526c20b5357e399021da`, diagnostic)
- `mot17-proposal-multiseq2-seed433-large_macro-20270102.pt` (14873 bytes, SHA-256 `3efe8ef1245bb782e6b8b0823adf48390d088332eee41b98b33b0988984f1b78`, diagnostic; downgraded from advisory-candidate)
- `mot17-proposal-multiseq2-seed434-large_macro-20270102.pt` (14873 bytes, SHA-256 `8fac74f7f8d059066a925b3d94c774d7c2a99c594563fe2ee0140e4ad9c24fd8`, diagnostic; downgraded from advisory-candidate)

Full per-sequence raw/quoted/new/four-seed metrics, per-seed AUROC/thresholds/temperatures, gate evidence, threshold-rule description, splits, queue and limitations are in [evidence/mot17-proposal-calibration-multiseq3-20270102.json](mot17-proposal-calibration-multiseq3-20270102.json). Reproduction scripts: `mot17_proposal_calibration_multiseq_large_seeds435.py` and `run_mot17_proposal_calibration_multiseq_large_seeds435.py`.
