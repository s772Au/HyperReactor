# HyperReactor checkpoint bundle - 2027-01-01

This directory contains 272 small, non-empty Torch checkpoints from the GPUHub and local resource training runs, totaling 135,471,524 bytes. Every entry is listed in manifest.json with its source artifact, byte count, SHA-256 and review status.
## Intended use

Load these files only through the public HyperReactor source adapters. They are advisory artifacts for Harness replay, comparison and further training. A checkpoint never authorizes an effect, emits a device coordinate or bypasses Host freshness, rights, cancellation and receipt checks.

Inspect with the public checkpoint_loader.py, which verifies manifest bytes and SHA-256 and calls torch.load(path, map_location="cpu", weights_only=True). The public source code remains the contract. Use the Trigger, specialist-observation, optical-flow, speech/text, target and motion adapters together with their lifecycle tests.

## Review status

advisory-candidate marks a small head useful for Harness comparison. negative-control records a method that did not beat the selected baseline. diagnostic records a retry, subset or holdout artifact useful for regression analysis. None of these labels promotes a production policy model.

## Publication boundary

The bundle excludes Whisper and DistilBERT base-model snapshots, raw audio, video frames, parquet files, derived private datasets, the four approximately 77 MB Faster R-CNN detector checkpoints, zero-byte placeholders, credentials, tokens and local absolute paths. The base snapshots and heavy detector models remain only in the private GPUHub workspace.


The latest ASR head Pareto wave is documented in the public evidence files and source adapter under research/duplex/hyperreactor/.

The MOT17 target-presence Pareto wave is documented in the public evidence files and source adapter under research/duplex/hyperreactor/.

The MOT17 confidence-gate negative control is included with status negative-control for Harness regression.

The AMI partial/revision low-dropout comparison is included with status negative-control for Harness regression.


The corrected Whisper-small ASR robust-head wave is documented in `../evidence/HVB-ASR-ROBUST-SMALL-WAVE-20270101.md` and includes two advisory-candidate checkpoints.


The AMI Whisper-small real-head comparison is documented in `../evidence/AMI-REAL-HEAD-WHISPER-SMALL-WAVE-20270101.md` and is labeled `negative-control` because it did not improve the Whisper-tiny baseline.


The AMI Whisper-small partial/revision wave is documented in `../evidence/AMI-PARTIAL-REVISION-WHISPER-SMALL-WAVE-20270101.md` and is an advisory quality/latency Pareto candidate.


The MINDs14 Whisper-small paired fusion wave is documented in `../evidence/MINDS14-WHISPER-SMALL-FUSION-WAVE-20270101.md` and includes two advisory-candidate checkpoints.


The Speech Commands Whisper-small keyword wave is documented in `../evidence/SPEECH-COMMANDS-WHISPER-SMALL-WAVE-20270101.md` and includes two advisory-candidate checkpoints.

## AMI class-weight wave

The bundle now includes inverse-frequency and mild 1.5x query-weight AMI Whisper-small fusion-head runs. The inverse-frequency pair is retained as a negative control because its mean accuracy and macro-F1 regressed. The mild 1.5x pair is an advisory candidate with mean accuracy 0.794872, macro-F1 0.778510, non-overlap accuracy 0.773333 and head p95 0.134404 ms. Overlap rows remain forced to abstain and all outputs remain effect-free.

## AMI hidden-96 label-smoothed diagnostic

The hidden-96 label-smoothed AMI fusion pair is documented in `../evidence/AMI-REAL-DUPLEX-HIDDEN96-LS08-WAVE-20270101.md` and implemented by `../ami_duplex_real_head_hidden96_ls08.py`. The frozen Whisper-small plus DistilBERT head uses a 96-unit projection, dropout 0.15 and label smoothing 0.08. Mean accuracy is 0.766667 versus 0.784615 for the existing 192-unit AMI baseline, while mean head p95 is 0.117936 ms and each checkpoint is 606,153 bytes. Both files are marked `diagnostic` in `manifest.json`. They are retained for footprint/latency regression analysis and are not active or advisory candidates.

## AMI hidden-128 temperature-calibrated held-out diagnostic

The meeting-held-out hidden-128 AMI fusion pair is documented in `../evidence/AMI-REAL-DUPLEX-HIDDEN128-TEMPCAL-HELDOUT-WAVE-20270101.md` and implemented by `../ami_duplex_real_head_hidden128_tempcal_heldout.py`. Training uses ES2008a, scalar temperature and threshold calibration use IS1000a, and evaluation uses the disjoint ES2008b meeting. Mean held-out accuracy is 0.792308 and selective accuracy is 0.862290 at 0.363333 non-overlap coverage. Mean head p95 is 0.136984 ms and each checkpoint is 803,209 bytes. The pair is marked `diagnostic` in `manifest.json` because coverage is low, the mean all-row accuracy remains below the 192-unit comparison, and this head-only wave has no Trigger replay.

## AMI rank-32 temperature-calibrated held-out diagnostic

The compact rank-32 AMI fusion pair is documented in [../evidence/AMI-REAL-DUPLEX-RANK32-TEMPCAL-HELDOUT-WAVE-20270102.md](../evidence/AMI-REAL-DUPLEX-RANK32-TEMPCAL-HELDOUT-WAVE-20270102.md) and implemented by [../ami_duplex_real_head_rank32_tempcal_heldout.py](../ami_duplex_real_head_rank32_tempcal_heldout.py). Mean held-out accuracy is 0.797436 with non-overlap accuracy 0.773333 and selective accuracy 0.881957 at 0.310000 coverage. Mean head p95 is 0.124051 ms and each checkpoint is 212,169 bytes. Both files are marked `diagnostic` because quality and coverage trail the 192-unit baseline despite a latency/footprint gain. Outputs remain query/none-only, overlap-abstaining and execution-free.
\n\n## AMI rank-16 temperature-calibrated held-out diagnostic\n\nThe compact rank-16 AMI fusion pair is documented in [../evidence/AMI-REAL-DUPLEX-RANK16-TEMPCAL-HELDOUT-WAVE-20270102.md](../evidence/AMI-REAL-DUPLEX-RANK16-TEMPCAL-HELDOUT-WAVE-20270102.md) and implemented by [../ami_duplex_real_head_rank16_tempcal_heldout.py](../ami_duplex_real_head_rank16_tempcal_heldout.py). Mean held-out accuracy is 0.774359 with non-overlap accuracy 0.743333 and selective accuracy 0.881944 at 0.316667 coverage. Mean head p95 is 0.107726 ms and each checkpoint is 113,673 bytes. Both files are marked diagnostic because quality regresses materially versus rank32 and the 192-unit baseline despite a latency/footprint gain. Outputs remain query/none-only, overlap-abstaining and execution-free.\n\n\n## AMI rank-32 int8 weight-only held-out diagnostic\n\nThe rank-32 per-channel int8 AMI fusion pair is documented in [../evidence/AMI-REAL-DUPLEX-RANK32-INT8-TEMPCAL-HELDOUT-WAVE-20270102.md](../evidence/AMI-REAL-DUPLEX-RANK32-INT8-TEMPCAL-HELDOUT-WAVE-20270102.md) and implemented by [../ami_duplex_real_head_rank32_int8_tempcal_heldout.py](../ami_duplex_real_head_rank32_int8_tempcal_heldout.py). Mean held-out metrics match floating rank32: accuracy 0.797436, macro-F1 0.769840 and non-overlap accuracy 0.773333. Each checkpoint is 65,151 bytes, down 69.3% from floating rank32. The reference QuantLinear dequantizes on each forward, increasing mean head p95 to 0.171599 ms from 0.124051 ms, so both files are marked diagnostic and are not latency candidates. Outputs remain query/none-only, overlap-abstaining and execution-free.\n\n\n## AMI rank-32 int8 eager-dequant held-out diagnostic\n\nThe rank-32 per-channel int8 eager-dequant AMI fusion pair is documented in [../evidence/AMI-REAL-DUPLEX-RANK32-INT8-EAGER-TEMPCAL-HELDOUT-WAVE-20270102.md](../evidence/AMI-REAL-DUPLEX-RANK32-INT8-EAGER-TEMPCAL-HELDOUT-WAVE-20270102.md) and implemented by [../ami_duplex_real_head_rank32_int8_eager_tempcal_heldout.py](../ami_duplex_real_head_rank32_int8_eager_tempcal_heldout.py). Mean held-out quality matches floating rank32: accuracy 0.797436, macro-F1 0.769840 and non-overlap accuracy 0.773333. Each compressed checkpoint is 64,959 bytes, down 69.4% from floating rank32. Eager dequantization raises mean head p95 only to 0.132894 ms from 0.124051 ms, but runtime memory is fp32. Both files are marked diagnostic and are not quality or runtime-memory candidates. Outputs remain query/none-only, overlap-abstaining and execution-free.\n\n\n## AMI rank-32 packed int8 torch._int_mm held-out diagnostic\n\nThe true packed int8 AMI fusion pair is documented in [../evidence/AMI-REAL-DUPLEX-RANK32-INT8-PACKED-TEMPCAL-HELDOUT-WAVE-20270102.md](../evidence/AMI-REAL-DUPLEX-RANK32-INT8-PACKED-TEMPCAL-HELDOUT-WAVE-20270102.md) and implemented by [../ami_duplex_real_head_rank32_int8_packed_tempcal_heldout.py](../ami_duplex_real_head_rank32_int8_packed_tempcal_heldout.py). Both GPUHub runs used the 	orch._int_mm backend with dynamic per-row activation scales and M=17 singleton padding. Mean held-out accuracy is 0.787179 and non-overlap accuracy 0.763333, below floating rank32, while mean head p95 is 0.527244 ms, 325% above floating rank32. Each checkpoint is 65,151 bytes, down 69.3% from floating rank32. Both files are marked diagnostic; packed v1-v3 shape failures remain private. Outputs remain query/none-only, overlap-abstaining and execution-free.\n

## AMI rank-32 static BF16 held-out diagnostic

The static BF16 AMI fusion pair is documented in [../evidence/AMI-REAL-DUPLEX-RANK32-BF16-STATIC-TEMPCAL-HELDOUT-WAVE-20270102.md](../evidence/AMI-REAL-DUPLEX-RANK32-BF16-STATIC-TEMPCAL-HELDOUT-WAVE-20270102.md) and implemented by [../ami_duplex_real_head_rank32_bf16_static_tempcal_heldout.py](../ami_duplex_real_head_rank32_bf16_static_tempcal_heldout.py). Mean held-out accuracy is 0.797436, macro-F1 is 0.769840 and non-overlap accuracy is 0.773333, matching floating rank32 in this two-seed wave. Mean head p95 is 0.180420 ms, 45.4% above floating rank32, while each checkpoint is 113,545 bytes, 46.5% below floating rank32. Both files are marked diagnostic as a memory-oriented comparison and are not active latency candidates. Outputs remain query/none-only, overlap-abstaining and execution-free.


## MOT17 detector-proposal alpha95t6 holdout

The detector-proposal holdout uses public proposals with per-frame GT matching for evaluation. On frames 401-600 it has 2,020 valid windows, 35.34% proposal recall and 4,478 missing-history deferrals. Alpha95t6 improves ADE/FDE/p95 against constant velocity by 0.063666/0.087835/0.004547 px. This is advisory only and association remains an oracle condition.

## MOT17 detector-only association negative control

The detector-only greedy tracker uses proposal boxes and confidence only for history. It has 1,376 valid windows, 53 tracks and 75.65% mean identity consistency. Alpha95t6 leaves p95 unchanged and is retained as a negative control. Both GPU checkpoints are marked negative-control in manifest.json.


## AMI rank-32 coverage-constrained held-out diagnostic

This pair calibrates a threshold on IS1000a with target non-overlap coverage 0.50, then evaluates on disjoint ES2008b. Mean all-row accuracy is 0.797436, macro-F1 is 0.769840, non-overlap coverage is 0.683333 and selective accuracy is 0.865441. The seed thresholds diverge to 0.87 and 0.71, so both checkpoints are marked diagnostic in manifest.json rather than active candidates.


## MOT17 detector-only association gate comparison

The tuned proposal-only tracker uses confidence >= 0.2, a 60 px link distance and up to two missed frames. It produces 1,650 valid windows from 75 tracks with 87.61% mean identity consistency. Alpha95t6 leaves p95 unchanged, so both checkpoints are marked detector-association-gate-advisory-comparison in manifest.json.


## MOT17 detector-only association EMA candidate

The EMA alpha=.5 pair uses the tuned proposal-only association gate and produces 1,650 valid windows with 87.61% mean identity consistency. ADE/FDE/p95 improve to 10.650071/12.138110/47.616660 px. Both checkpoints are marked detector-association-ema-advisory-candidate in manifest.json. Outputs remain advisory-only and execution-free.


## ASR transcript-consistency augmentation advisory candidate

The fresh two-seed SLUE-HVB transcript-consistency wave is documented in [../evidence/SLUE-HVB-ASR-CONSISTENCY-AUG4-WAVE-20270101.md](../evidence/SLUE-HVB-ASR-CONSISTENCY-AUG4-WAVE-20270101.md) and implemented by [../hvb_asr_consistency_head.py](../hvb_asr_consistency_head.py). It trains three bounded decoder-transcript corruptions per row while keeping the frozen Whisper-small and DistilBERT encoders unchanged. Mean clean accuracy is 0.943750, corrupted accuracy is 0.925000, clean selective accuracy is 0.973088 at 0.956186 coverage and mean head p95 is 0.188317 ms. The two 1,197,xxx-byte files are marked advisory-candidate for Harness comparison. Overlap rows remain abstentions and execution is disabled.


## AMI/SLUE-HVB transcript-consistency variants=4 diagnostic

The four-variant SLUE-HVB consistency pair is documented in [../evidence/SLUE-HVB-ASR-CONSISTENCY-V4-WAVE-20270101.md](../evidence/SLUE-HVB-ASR-CONSISTENCY-V4-WAVE-20270101.md). It uses threshold 0.75 and remains diagnostic because corrupted accuracy is 0.914583, clean selective coverage is 0.935567 and head p95 is 0.254188 ms, all worse than the published three-variant seed wave. Both files are marked diagnostic in `manifest.json`.


## ASR consistency threshold-0.85 advisory candidate

The seed-191/192 threshold-0.85 wave is documented in `../evidence/SLUE-HVB-ASR-CONSISTENCY-T085-WAVE-20270101.md`. Mean clean accuracy/F1 are 0.950000/0.949991, corrupted accuracy/F1 are 0.922917/0.922889, clean selective coverage/accuracy are 0.899485/0.977077 and head p95 is 0.179074 ms. The pair is marked advisory-candidate for clean-quality and latency comparison, with explicit robustness and coverage caveats.



## Speech Commands Whisper-small compact96 advisory candidate

The speaker-disjoint ten-label Speech Commands wave reduces the frozen Whisper-small MLP head from 256 to 96 hidden units. Mean accuracy is 0.969055 and macro-F1 is 0.969777, compared with 0.974756 and 0.975024 for the 256-unit head. Mean head p95 is 0.138113 ms versus 0.154144 ms, and each checkpoint is 308,361 bytes versus 806,921 bytes. This is an advisory latency/footprint candidate. Source labels remain outside the HyperReactor four-way policy mapping and Trigger replay is effect-free.



## SLUE-HVB hidden64 weighted partial-revision candidate

The hidden64 weighted-final partial-revision pair is documented in ../evidence/SLUE-HVB-PARTIAL-REVISION-HIDDEN64-WEIGHTED-WAVE-20270101.md. It improves mean final accuracy from 0.914583 to 0.918750 versus the public compact96 head, reduces head p95 from 0.160483 to 0.153554 ms and shrinks each checkpoint from 606,985 to 409,737 bytes. Both files are marked advisory-candidate. Partial inputs defer, overlap rows abstain and execution remains effect-free.




The SLUE-HVB consistency reseed is documented in `../evidence/SLUE-HVB-ASR-CONSISTENCY-RESEED-NEGATIVE-20270101.md` and remains a negative-control regression.


The Whisper-small robust-small reseed is documented in `../evidence/HVB-ASR-ROBUST-SMALL-RESEED2-WAVE-20270101.md` and is an advisory candidate.



The Whisper-small hidden-128 robust-small wave is documented in `../evidence/HVB-ASR-ROBUST-SMALL-HIDDEN128-WAVE-20270101.md` and is an advisory quality/latency/footprint candidate. It keeps mean accuracy at 0.950000, lowers mean head p95 to 0.153156 ms and stores 803,145-byte checkpoints.



The MOT17 target-presence wide reseed (seeds351/352) is documented in `../evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED2-20270102.md`. It is an accuracy-oriented advisory candidate with mean accuracy 0.960876, F1 0.940722 and AUROC 0.992110, with mean head p95 0.279043 ms. It remains oracle-box crop evidence and effect-free.


## Curated archive wave - 2027-01-02

The curated archive adds two MINDs14 hidden-128 baseline checkpoints marked `diagnostic`, two MOT17 detector-proposal motion checkpoints marked `diagnostic` because the selected holdout produced zero valid windows, and two MOT17 velocity-smoothing gate checkpoints marked `advisory-candidate`. The gate improves ADE/FDE against constant velocity on the oracle-track comparison, with a p95 latency caveat. All six remain effect-free and advisory. See `../evidence/CURATED-CHECKPOINT-ARCHIVE-20270102.md` and `.json` for per-file SHA-256, metrics and provenance.


The MOT17 visual-motion residual wide-v3 wave is documented in `../evidence/MOT17-VISUAL-MOTION-RESIDUAL-WIDE-V3-20270102.md`. Both files are marked `negative-control` because the residual model regresses constant velocity on ADE, FDE and p95 FDE.




The MOT17 optical-flow reseed2 is documented in `../evidence/MOT17-OPTICAL-FLOW-RESEED2-20270102.md`. Both files are marked `negative-control` because calibrated flow remains worse than constant velocity on the oracle aggregate.



The MOT17 velocity-smoothing alpha95t6 reseed is documented in `../evidence/MOT17-VELOCITY-SMOOTHING-ALPHA95T6-RESEED2-20270102.md`. Both files are marked `pareto-advisory-candidate` with small oracle-track improvements and an annotation-only limitation.



## MOT17 target-motion confidence gate reseed3 diagnostic

The independent seeds-261/262 confidence-gate wave is documented in [evidence/MOT17-TARGET-MOTION-CONFIDENCE-GATE-RESEED3-20270102.md](evidence/MOT17-TARGET-MOTION-CONFIDENCE-GATE-RESEED3-20270102.md) and [evidence/mot17-target-motion-confidence-gate-reseed3-20270102.json](evidence/mot17-target-motion-confidence-gate-reseed3-20270102.json). The learned residual remains worse than constant velocity. At threshold >=0.50 the gate has zero model fraction and defers entirely to constant velocity, while thresholds 0.30 and 0.40 remain worse on aggregate. Both 175,677-byte checkpoints are `diagnostic-negative-control` artifacts. `target_presence_probe` is advisory-only and replay remains effect-free.



## MOT17 target-presence wide reseed3 advisory candidate

The independent seeds-361/362 target-presence wide wave is documented in [evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED3-20270102.md](evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED3-20270102.md) and [evidence/mot17-target-presence-wide-reseed3-20270102.json](evidence/mot17-target-presence-wide-reseed3-20270102.json). Mean focal accuracy is 0.963090, F1 0.944871 and AUROC 0.993796, with head-only p95 0.266479 ms. Relative to reseed2 seeds351/352, quality rises slightly and latency falls. The pair remains an oracle-box, effect-free advisory candidate.



## MOT17 target-presence wide reseed4 diagnostic

The independent seeds-371/372 wave is documented in [evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED4-20270102.md](evidence/MOT17-TARGET-PRESENCE-WIDE-RESEED4-20270102.md) and [evidence/mot17-target-presence-wide-reseed4-20270102.json](evidence/mot17-target-presence-wide-reseed4-20270102.json). Mean focal accuracy is 0.952732, F1 0.927093 and AUROC 0.989228, with head-only p95 0.272687 ms. Seed variance is large and both means regress reseed3, so both 123,321-byte checkpoints are `diagnostic-negative-control` artifacts.



## MOT17 geometry-motion reseed3 diagnostic

The independent seeds-381/382 geometry-motion wave is documented in [evidence/MOT17-GEOMETRY-MOTION-RESEED3-20270102.md](evidence/MOT17-GEOMETRY-MOTION-RESEED3-20270102.md) and [evidence/mot17-geometry-motion-reseed3-20270102.json](evidence/mot17-geometry-motion-reseed3-20270102.json). Mean ADE/FDE/p95 FDE are 38.078167/39.089746/116.442818 px versus constant velocity 1.498015/2.506389/9.302923 px. Both 55,551-byte checkpoints are `diagnostic-negative-control` artifacts because quality regresses sharply despite sub-millisecond head latency. Oracle-box and effect-free limitations remain explicit.



## MOT17 target-presence proposal-aware jitter calibration diagnostic

The proposal-aware crop-jitter and temperature-calibration wave is documented in [../evidence/MOT17-TARGET-PRESENCE-JITTER-CALIBRATED-20270102.md](../evidence/MOT17-TARGET-PRESENCE-JITTER-CALIBRATED-20270102.md) and [../evidence/MOT17-TARGET-PRESENCE-JITTER-CALIBRATED-20270102.json](../evidence/MOT17-TARGET-PRESENCE-JITTER-CALIBRATED-20270102.json). Mean original-dev accuracy/F1 are 0.951700/0.929003 and mean three-repeat jittered-dev accuracy/F1 are 0.949617/0.927089. Relative to target-presence reseed3, quality regresses, so both 36,237-byte checkpoints are marked diagnostic-negative-control. The wave remains oracle-box and effect-free.



## SLUE-HVB calibrated-small retry3 seeds 213/214

The calibrated Whisper-small plus multilingual DistilBERT wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-20270102.md) and [evidence/slue-hvb-asr-calibrated-small-retry3-seeds213-20270102.json](evidence/slue-hvb-asr-calibrated-small-retry3-seeds213-20270102.json). Mean accuracy/F1 are 0.954167/0.954160, selective accuracy 0.983691 at 0.948454 coverage and head-only p95 0.165804 ms. It is an advisory quality/latency/footprint candidate with per-seed threshold divergence, overlap abstention and effect-free Trigger contract.



## SLUE-HVB calibrated-small reseed4 seeds 215/216 diagnostic

The reseed4 wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RESEED4-SEEDS215-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-RESEED4-SEEDS215-20270102.md) and [evidence/slue-hvb-asr-calibrated-small-reseed4-seeds215-20270102.json](evidence/slue-hvb-asr-calibrated-small-reseed4-seeds215-20270102.json). Mean accuracy/F1 regress to 0.943750/0.943744 versus retry3 0.954167/0.954160, with p95 0.203151 ms. Both 1,197,129-byte checkpoints are diagnostic-negative-control artifacts with the same effect-free refusal contract.




## SLUE-HVB calibrated query-weight 1.0 seeds 217/218 diagnostic

The query-weight 1.0 wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT1-SEEDS217-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT1-SEEDS217-20270102.md) and [evidence/slue-hvb-asr-calibrated-queryweight1-seeds217-20270102.json](evidence/slue-hvb-asr-calibrated-queryweight1-seeds217-20270102.json). Mean accuracy/F1 are 0.937500/0.937495 with selective accuracy 0.981266 at 0.961340 coverage and p95 0.173696 ms. The pair is diagnostic-negative-control because quality regresses versus query-weight 1.25 retry3.




## SLUE-HVB calibrated query-weight 1.5 seeds 219/220 diagnostic

The query-weight 1.5 wave is documented in [evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT15-SEEDS219-20270102.md](evidence/SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT15-SEEDS219-20270102.md) and [evidence/slue-hvb-asr-calibrated-queryweight15-seeds219-20270102.json](evidence/slue-hvb-asr-calibrated-queryweight15-seeds219-20270102.json). Mean accuracy/F1 are 0.943750/0.943744 with selective accuracy 0.986336 at 0.940722 coverage and p95 0.183521 ms. Aggregate quality regresses versus retry3 query-weight 1.25, so both checkpoints are diagnostic-negative-control artifacts.



## SLUE-HVB consistency partial seeds 221/222 diagnostic

The partial-consistency wave is documented in [../evidence/SLUE-HVB-ASR-CONSISTENCY-PARTIAL-SEEDS221-20270102.md](../evidence/SLUE-HVB-ASR-CONSISTENCY-PARTIAL-SEEDS221-20270102.md) and [../evidence/slue-hvb-asr-consistency-partial-seeds221-20270102.json](../evidence/slue-hvb-asr-consistency-partial-seeds221-20270102.json). Mean clean/corrupt accuracy is 0.906250/0.902083, clean/corrupt selective accuracy is 0.936796/0.928046, and mean head-only p95 is 0.250638 ms. Both 899,145-byte checkpoints are diagnostic-negative-control artifacts with query/none, partial defer, overlap abstention and effect-free contracts.



## MOT17 target-presence mild jitter diagnostic

The mild proposal-aware crop-jitter wave is documented in [../evidence/MOT17-TARGET-PRESENCE-JITTER-MILD-20270102.md](../evidence/MOT17-TARGET-PRESENCE-JITTER-MILD-20270102.md) and its JSON evidence. Seeds 401/402 diverged sharply with calibrated temperatures 0.95/2.15. Mean original-dev accuracy/F1 are 0.918562/0.860851 and mean jittered-dev accuracy/F1 are 0.933311/0.893043. Both 36,237-byte checkpoints are diagnostic-negative-control, oracle-box and effect-free.



## SLUE-HVB hidden64 partial-revision stable-seed diagnostic

The seeds223/224 hidden64 partial-revision wave is documented in [../evidence/SLUE-HVB-PARTIAL-REVISION-HIDDEN64-STABLE-SEEDS223-20270102.md](../evidence/SLUE-HVB-PARTIAL-REVISION-HIDDEN64-STABLE-SEEDS223-20270102.md). Mean final accuracy/F1 are 0.906250/0.906154, selective accuracy/coverage are 0.951426/0.953608 and p95 is 0.118563 ms. Partial rows defer at rate 1.0 and overlap rows abstain. Both 409,737-byte checkpoints are diagnostic-negative-control and effect-free.



## SLUE-HVB calibrated-small stability diagnostic

The seeds225/226 stability wave is documented in [../evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-STABILITY-SEEDS225-20270102.md](../evidence/SLUE-HVB-ASR-CALIBRATED-SMALL-STABILITY-SEEDS225-20270102.md). Mean accuracy/F1 are 0.941667/0.941666, selective accuracy/coverage are 0.983468/0.935567 and p95 is 0.195861 ms. Per-seed thresholds diverge .80/.85, so both 1,197,129-byte checkpoints are diagnostic-negative-control, query/none-only and effect-free.




## MOT17 target-presence focal calibration diagnostic

The class-balanced focal-loss wave is documented in [../evidence/MOT17-TARGET-PRESENCE-FOCAL-CALIBRATED-20270102.md](../evidence/MOT17-TARGET-PRESENCE-FOCAL-CALIBRATED-20270102.md). Mean accuracy/F1 are 0.925205/0.876635 and crop-level proxy precision/recall are 0.933285/0.840576. Prepared crops lack detector proposal boxes, so these values are not true proposal recall and AUROC was not measured. Both 36,237-byte checkpoints are diagnostic-negative-control, oracle-box and effect-free.




## MOT17 detector-proposal calibration head

The detector-proposal calibration wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-20270102.md). Mean holdout precision/recall/F1/AUROC are 0.944670/0.984855/0.964344/0.933947 versus raw detector confidence 0.861744/0.977283/0.915884/0.605053; detector proposals cover 2245/6506 GT boxes (frame_gt_recall 0.345066). Both 3,977-byte checkpoints are advisory-candidate, same-sequence holdout and effect-free. Cross-sequence transfer on MOT17-04/05/09/10-FRCNN is mixed (see [../evidence/MOT17-PROPOSAL-CALIBRATION-TRANSFER-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-TRANSFER-20270102.md)); advisory-candidate status remains limited to same-sequence reuse.


## SLUE-HVB calibrated-head ensemble evaluation (no new checkpoint)

The evaluation-only ensemble wave is documented in [../evidence/HVB-ASR-CALIBRATED-ENSEMBLE-20270102.md](../evidence/HVB-ASR-CALIBRATED-ENSEMBLE-20270102.md). Fourteen existing 192-unit heads (two advisory-candidate, twelve diagnostic-negative-control) were compared as singles and predeclared ensembles under eval mode with corrupt seeds 701/702; the predeclared top6 three-family mean with average probabilities reaches clean accuracy/F1 0.958333/0.958330 and corrupt accuracy 0.925000/0.933333 at 7,182,774 bytes (~0.445 ms mean head-only p95) versus best single clean 0.954167. Historical published single-head metrics omitted head.eval(), so observed values differ by at most 2/240 rows (tolerance recorded). No new checkpoint or manifest entry is added; the bundle stays 208 checkpoints / 109,968,064 bytes and all outputs remain advisory and effect-free.

## SLUE-HVB compact hidden-128 consistency diagnostic

The seeds231/232 compact consistency wave is documented in [../evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-COMPACT-SEEDS231-20270102.md](../evidence/SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-COMPACT-SEEDS231-20270102.md). Mean clean accuracy/F1 are 0.941667/0.941653 and corrupt accuracy/F1 0.910417/0.910365; mean head p95 0.181170 ms. Both 803,145-byte checkpoints are diagnostic-negative-control artifacts because clean/corrupt quality and selective accuracy regress versus the 192-unit consistency wave and the prior hidden-128 robust wave, despite the 32.9% byte reduction; eval-mode, query/none-only, overlap-abstaining and effect-free.

## MOT17 proposal-calibration cross-sequence transfer evaluation (no new checkpoint)

The evaluation-only transfer wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-TRANSFER-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-TRANSFER-20270102.md). Existing seeds 421/422 heads evaluated unchanged on MOT17-04/05/09/10-FRCNN give head-vs-raw F1/AUROC 0.9711/0.8957 vs 0.9610/0.4688 (04), 0.8859/0.5243 vs 0.9723/0.9437 (05, 640x480 domain shift), 0.9960/0.5345 vs 0.9900/0.9668 (09, near-random head AUROC with 24 negatives), 0.8737/0.7769 vs 0.8968/0.7895 (10); same-resolution pooled F1 0.9522 vs 0.9492 but macro F1 0.9469 vs 0.9493. Transfer is partial and sequence-dependent; no new checkpoint or manifest entry is added.


## SLUE-HVB top6-ensemble distillation to a single head seeds 233/234 diagnostic

The distillation wave is documented in [../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS233-20270102.md](../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS233-20270102.md). A single 192-unit student head reaches mean clean accuracy/F1 0.954167/0.954160 and corrupt 0.916667/0.916574, mean head-only p95 0.176589 ms, 1,196,937 bytes each. Seed 233 approaches the top6 teacher (clean 0.954167 vs 0.958333; corrupt 0.920833 vs 0.925000) and exceeds best-clean-tied single consistency_228 corrupt accuracy; seed 234 is a corrupt negative control (0.912500 vs teacher 0.933333). Student p95 measured above same-run single teacher p95; no latency improvement claimed. Both checkpoints are diagnostic, eval-mode, query/none-only, overlap-abstaining and effect-free; controlled remeasurement/more seeds required before promotion.


## SLUE-HVB top6-ensemble distillation seeds 235/236 and controlled latency re-measurement (diagnostic)

The seeds235/236 continuation is documented in [../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS235-20270102.md](../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-SEEDS235-20270102.md). Seed235 matches teacher top6 clean (.958333) and is 1/240 row below teacher corrupt (.920833 vs .925000); seed236 is clean .954167 and corrupt .920833 (3/240 rows below teacher .933333). Four-seed mean clean .955208 vs teacher .958333, corrupt .918750 vs .929167; post-hoc stability => mixed_diagnostic. Controlled interleaved latency shows students and same-architecture single teachers approx equal within round noise (median-round p95 .0630-.0789 ms vs .0681-.0797 ms), resolving the earlier single-shot p95 artifact; top6 teacher is ~5.3-6x slower. Both 1,196,937-byte checkpoints are diagnostic, eval-mode, query/none-only, overlap-abstaining and effect-free.


## MOT17 proposal-calibration multi-sequence training and normalization comparison

The multi-sequence wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQUENCE-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQUENCE-20270102.md). Train on MOT17-02/04/09/10 with MOT17-05 (640x480) unseen; compare native per-sequence normalization vs fixed 1920x1080 (seeds 431/432). Multi-sequence training restores 05 F1 .9711/.9731 (raw .9710) and improves AUROC on all previously evaluated sequences, but seed432 F1 on 10 is .7239 vs seed431 .8480 and seed mean .7859 vs raw .8770; native normalization has no benefit over fixed1920. Only the 4,801-byte seed431-fixed1920 checkpoint is advisory-candidate; seed431-native (5,021B), seed432-fixed1920 (4,801B) and seed432-native (5,021B) are diagnostic. Advisory/effect-free and no tracking claim.


## MOT17 proposal-calibration multi-sequence capacity and macro-F1 threshold comparison

The capacity wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ2-20270102.md). Large MLP (7->64->32->1) seeds 433/434 under macro-F1 calib thresholds reach MOT17-10 holdout F1 .9014 (both seeds > raw .8838; previous .7859) and all-sequence pooled F1 .9718 vs raw .9389, with 10 F1 seed range .0165; small MLP seeds 433/434 stay diagnostic (10 seed434 .7894 < raw). 05 AUROC remains below raw. Only 14,873-byte large_macro checkpoints are advisory-candidate; 5,401-byte small_macro checkpoints are diagnostic; advisory/effect-free.


## SLUE-HVB top6-ensemble distillation variants=5 seeds 237/238 diagnostic

The variants=5 hypothesis wave is documented in [../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-V5-SEEDS237-20270102.md](../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-V5-SEEDS237-20270102.md). With 5 corruptions per training row (seeds237/238) the student matches teacher top6 clean accuracy (.958333/.958322 vs .958333/.958330) but corrupt mean .916667/.916588 remains below teacher .929167 (gap .0125 vs earlier 4-seed .010417); hypothesis rejected for corrupt robustness, classification mixed_diagnostic. Both 1,196,937-byte checkpoints are diagnostic, eval-mode, query/none-only, overlap-abstaining and effect-free.


## SLUE-HVB top6-ensemble distillation with wider single heads hidden 256/384 seeds 239/240 diagnostic

The wide-head capacity wave is documented in [../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-WIDE-SEEDS239-20270102.md](../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-WIDE-SEEDS239-20270102.md). hidden256 (1,591,361B) mean clean/corrupt .954167/.918750; hidden384 (2,379,329B) .952083/.916667; teacher top6 .958333/.929167; corrupt gap does not shrink and both widths are mixed_diagnostic. All four 1.59MB/2.38MB checkpoints are diagnostic, eval-mode, query/none-only, overlap-abstaining and effect-free.


## MOT17 proposal-calibration large_macro seed replication seeds 435/436 (diagnostic) and status revision

The replication wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-MULTISEQ3-20270102.md). Seeds 435/436 (14,873 bytes each) fail the large_macro admission gate (MOT17-10 seed435 F1 .8720 < raw .8838; threshold range .07 > .05); the combined four-seed 433-436 gate is also diagnostic_only. Manifest status: all four large_macro checkpoints (seeds433/434/435/436) are now diagnostic. The earlier seeds433/434 large_macro checkpoints were admitted as advisory-candidate in the two-seed wave and are downgraded here after failed four-seed replication; their bytes/SHA are unchanged and the earlier evidence files are retained as the historical two-seed record. Negative seed-replication result; advisory/effect-free only.


## MOT17 proposal-calibration target-domain adaptation with partial MOT17-05 frames (diagnostic)

The adaptation wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-20270102.md). MOT17-05 is no longer completely unseen: shared 05 calib [351,500] and holdout [501,837], with adapt150 05 train [1,150] and adapt350 [1,350], five-sequence macro-F1 selection. New raw baseline on 05 [501,837] F1 .9580/AUROC .9400; adapt150 mean 05 F1 .9776/AUROC .7893; adapt350 .9771/.8918. More target frames lifts 05 AUROC (+.1025) without reaching raw and degrades seen MOT17-10 mean F1 (.8939 -> .8806, below raw .8838) with threshold range .08. Both variants diagnostic; four 14,773-byte checkpoints diagnostic. Old all-837 held-out 05 numbers are not directly comparable; advisory/effect-free only.


## SLUE-HVB distilled-student seed-ensemble evaluation (no new checkpoint, diagnostic)

The evaluation-only wave is documented in [../evidence/SLUE-HVB-ASR-STUDENT-SEED-ENSEMBLE-EVAL-20270102.md](../evidence/SLUE-HVB-ASR-STUDENT-SEED-ENSEMBLE-EVAL-20270102.md). Six existing 192-hidden distilled students (seeds233-238, 1,196,937 B each) and six teacher heads are evaluated on shared features with corrupt seeds 701/702. The primary 4-student mean-probability ensemble (seeds233-236, 4,787,748 B) reaches clean .958333 but corrupt .916667 on both runs, below the quoted four-student mean .91875 and same-run teacher .925/.933333; the hypothesis that averaging the four students closes at least half of the corrupt gap is rejected (diagnostic). The 6-student ensemble (7,181,622 B) gives corrupt .920833/.916667, still below teacher. All 17 reproduction checks per run are exact; no new checkpoint and no manifest change; evaluation-only and effect-free.


## MOT17 proposal-calibration adapt350 with seen-replay weighting seeds 439/440 (diagnostic)

The replay wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-REPLAY-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-REPLAY-20270102.md). Under the adapt350 protocol, upweighting seen-sequence samples (2.0/4.0 vs target 1.0 per-example BCE) does not mitigate forgetting: replay2 gives 05 F1/AUROC .975408/.884406 and seen10 .879660<raw .883756 (threshold range .03); replay4 gives .972234/.858522, seen10 .867936 and range .10. Both diagnostic_only (gate b,c; replay4 also e) and forgetting-mitigation hypothesis not supported. Four 15,977-byte checkpoints diagnostic; raw baseline identical to adapt (.62); 05 no longer unseen; old all-837 not comparable; advisory/effect-free only.


## SLUE-HVB top6-ensemble distillation with training-time feature augmentation seeds 241/242 (diagnostic)

The feature-augmentation wave is documented in [../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-FEATURE-AUG-SEEDS241-20270102.md](../evidence/SLUE-HVB-ASR-ENSEMBLE-DISTILL-FEATURE-AUG-SEEDS241-20270102.md). On the fixed 192-hidden top6-distilled single-head protocol, training-only fused-feature augmentation (Gaussian noise std .05 or inverted dropout p .10) does not shrink the corrupt gap: feat_noise_005 mean clean/corrupt .950000/.910417 and feat_dropout_010 .943750/.914583 vs teacher same-run .958333/.929167 and quoted four-seed .955208/.918750; corrupt gaps .018750/.014583 vs quoted .010417. Both mixed_diagnostic (candidate_variants=[]); four 1,197,565-byte (noise) / 1,197,653-byte (dropout) checkpoints are diagnostic. Queue audit shows an initial failed release then requeue and successful rerun on the same terminal slots; final runs returncode=0 with non-fatal 885-byte training stderr warnings (runner-level stderr log empty), tasks done/leases empty/remote scratch cleaned; advisory/effect-free only.


## MOT17 proposal-calibration intermediate target-domain budget adapt250 seeds 443/444 (diagnostic)

The intermediate-budget wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT250-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT250-20270102.md). Under the adapt protocol, 05 train [1,250] with shared 05 calib [351,500]/holdout [501,837] reaches mean 05 F1/AUROC .977108/.821917 and seen10 F1 .876603 < raw .883756 (thresholds .18/.24 range .06). Gate fails b (05 AUROC<raw), c (seen10 F1), e (range); adaptive bridge hypothesis not supported; both 14,773-byte checkpoints diagnostic. Raw baseline identical to adapt (.62); 05 no longer unseen; old all-837 not comparable; advisory/effect-free only.


## MOT17 proposal-calibration adapt150+adapt350 probability-ensemble evaluation (no new checkpoint, diagnostic)

The evaluation-only wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-ADAPT-ENSEMBLE-EVAL-20270102.md). Four existing 14,773-byte adapt checkpoints (seeds437/438 x adapt150/adapt350) are averaged by probability (fixed stored temperatures); primary ensemble4 threshold .28 reaches 05 holdout F1/AUROC .977472/.891467 (raw .957956/.939973; adapt350 .977067/.891809) and seen10 F1 .895361 > raw .883756. Gate passes a/c/d/e and fails only b (05 AUROC<raw); adapt_ensemble_pareto_bridge hypothesis passes ii-v and fails only i by 0.000342 vs quoted adapt350, so verdict hypothesis_not_supported and all objects diagnostic_only. No training, no new checkpoint/manifest change; two-host deterministic equality and exact single-member reproduction; seeded member list fixed; advisory/effect-free only.


## MOT17 proposal-calibration low-resolution raw+head probability fusion evaluation (no new checkpoint, diagnostic)

The evaluation-only wave is documented in [../evidence/MOT17-PROPOSAL-CALIBRATION-LOWRES-FUSION-EVAL-20270102.md](../evidence/MOT17-PROPOSAL-CALIBRATION-LOWRES-FUSION-EVAL-20270102.md). Four existing adapt checkpoints are combined into ensemble4 probability p_H; 1920x1080 seen sequences use p_H@.28 while MOT17-05 uses primary w=0.5 fusion with raw confidence and a 05-calib threshold .23. On 05 holdout w=0.5 reaches F1 .975671/AUROC .928850 (raw .957956/.939973); w=.25/.75 also remain below raw AUROC. Gate passes a,c,d,e and only b fails -> diagnostic_only; lowres_raw_head_fusion_bridge fails only b -> hypothesis_not_supported. No training/new checkpoint/manifest change; wide evidence reproduction, dual-host parity, queue rev1637 clean; advisory/effect-free only.


## Speech Commands Whisper-small compact64/48 footprint wave (advisory-candidate)

The compact64/48 footprint wave is documented in [../evidence/SPEECH-COMMANDS-COMPACT64-48-20270102.md](../evidence/SPEECH-COMMANDS-COMPACT64-48-20270102.md). Same speaker-disjoint ten-label data and frozen Whisper-small encoder recipe as compact96. compact64 (208,713 B) and compact48 (158,857 B) seeds345/346 reach mean accuracy/macro-F1 .9763844/.9764846 and .9755700/.9758659, above compact96 (.9690554/.9697769). Training ran on dragonrange fallback during GPUHub outage and its cross-hardware p95 (.19085/.19075 ms) failed the compact96 published GPUHub threshold .145018 ms; a predeclared hardware-matched GPUHub a/b latency remeasurement (same-run compact96 baseline .0953846 ms) gives compact64 .09043275 ms (.9481x) and compact48 .0798112 ms (.8367x), both passing <=1.05x. Two predeclared stages are disclosed: the original training-wave dragonrange cross-hardware rule remained diagnostic; final manifest status is based on the stage-2 hardware-matched rule predeclared before remeasurement plus training-wave accuracy/macro-F1/bytes (no retroactive rule change). Both variants are compact_footprint_advisory_candidate; four checkpoints are advisory-candidate; bundle 248/132,465,416 B. Accuracy/macro-F1 gate values are from training artifacts and not exactly reproduced by GPUHub remeasurement; compact64 seed345 alone is 1.0979x same-run compact96 while the predeclared 2-seed mean .9481x passes. Head-only latency, frozen encoder, source labels separated from policy labels, dragonrange cross-hardware failure disclosed; advisory/effect-free only.


## Speech Commands compact32/16 footprint extension wave (compact32 advisory-candidate, compact16 diagnostic)

The extension wave is documented in [../evidence/SPEECH-COMMANDS-COMPACT32-16-20270102.md](../evidence/SPEECH-COMMANDS-COMPACT32-16-20270102.md). Same speaker-disjoint ten-label data and frozen Whisper-small recipe as compact96, trained on restored GPUHub a/b seeds347/348. compact32 (109,001 B) reaches 2-seed mean accuracy/macro-F1 .9649837/.9652179 and head-only p95 .1178865 ms, passing all four predeclared conditions (margins +.000928/+.000441/+.027132 ms/-199,360 B) -> compact_footprint_advisory_candidate; two checkpoints advisory-candidate. compact16 (59,145 B) reaches .9495114/.9494825/.1256465 ms; accuracy/F1 fail by -.014544/-.015294 -> diagnostic lower-bound only; two checkpoints diagnostic. Bundle 252/132,801,708 B; head-only latency, frozen encoder, source-label separation, small margins and no production default apply; advisory/effect-free only.


## Speech Commands compact16/32/48/64 new-seed replication (diagnostic; prior compact32/48/64 candidacy downgraded)

The replication wave is documented in [../evidence/SPEECH-COMMANDS-COMPACT-SEEDREP-20270103.md](../evidence/SPEECH-COMMANDS-COMPACT-SEEDREP-20270103.md). New seeds349/350 on GPUHub a/b failed Layer A (new 2-seed primary single-round p95 means: compact32 .1605285, compact48 .1579880, compact64 .1690605, compact16 .1523865 ms, all > .145018125 ms; compact16 also accuracy/F1 failed); compact32/48/64 passed combined four-seed Layer B but compact16 failed accuracy/F1. Per predeclared A+B rule all four are seed_replication_failed. Prior advisory-candidate checkpoints for compact32 seeds347/348 and compact48/64 seeds345/346 are downgraded to diagnostic alongside eight new diagnostic checkpoints; compact96 seeds181/182 reference remains advisory-candidate. Manifest 252->260, 132,801,708->133,873,140 B. Accuracy/F1 enter the predeclared checks (new-seed compact32/48/64 pass and are slightly above the compact96 reference; relative to legacy seeds only compact32 is higher, compact48/64 slightly lower); the five-round sensitivity means are descriptive only. No rule/seed/round change. Head-only latency, frozen encoder, source labels separated; raw parquet/audio and base weights not published; advisory/effect-free only.


## Speech Commands compact16/32/48/64 prospective multi-round latency wave (new seeds351/352 diagnostic)

The wave is documented in [../evidence/SPEECH-COMMANDS-COMPACT-MULTIROUND-20270103.md](../evidence/SPEECH-COMMANDS-COMPACT-MULTIROUND-20270103.md). New seeds351/352 on GPUHub a/b used a new predeclared 5-round mean head-only p95 protocol, with compact96 seeds181/182 remeasured in the same wave as reference .0752101 ms (threshold .078970605 ms); accuracy/F1 thresholds unchanged and bytes must be <308361. New 2-seed means: compact32 .9682410/.9684200/.0930686 ms (1.2374x, latency FAIL), compact48 .9698697/.9702062/.0993308 ms (1.3207x, latency FAIL), compact64 .9739414/.9740000/.1197290 ms (1.5919x, latency FAIL), compact16 .9446254/.9444579/.0981529 ms (1.3050x, accuracy/F1 and latency FAIL). All four are multi_round_footprint_diagnostic; eight new checkpoints are diagnostic. Round1 p95 values are descriptive only; all five rounds retained. The compact96 reference was measured first after feature extraction before new-variant training, while new variants were measured post-training; round1 was often higher, so order/thermal/clock confounding is disclosed. Prior seeds349/350 remain failed/diagnostic, six prior compact32/48/64 checkpoints remain diagnostic, compact96 seeds181/182 remain advisory-candidate; no prior status changed. The first attempt (lease epoch 6) was interrupted during input/model upload before training; leases were released/fenced failed and partial scratch cleaned, then the successful background rerun (lease epoch 7) produced the published artifacts (evidence JSON attempt_history). Manifest 260->268, 133,873,140->134,944,572 B. Head-only latency, frozen encoder, source labels separated; raw parquet/audio and base weights not published; advisory/effect-free only.


## MINDs14 Whisper-small hidden96 weight-only int8 fusion wave (advisory-candidate, 2027-01-03)

The wave is documented in [../../evidence/MINDS14-WHISPER-SMALL-HIDDEN96-INT8-WAVE-20270103.md](../../evidence/MINDS14-WHISPER-SMALL-HIDDEN96-INT8-WAVE-20270103.md). On the MINDs14 zh-CN 502-row split (401 train/101 dev; 14 generic banking intents unchanged), frozen Whisper-small/DistilBERT encoders and a hidden96 dense fusion head were paired with weight-only per-tensor symmetric int8 packing (float32 scales; 1-D params float32). Seeds803/804 (audited unused after 801/802 conflicts) reach packed mean accuracy .9257426 and macro-F1 .9202778 vs float reference .9158416/.9098526; each packed checkpoint is 164,991 B and packed p95 is .093870/.114293 ms (mean .1040815 ms). All four predeclared conditions pass (accuracy >= .920792, macro-F1 >= .915226, bytes < 236,164, strict reload/dequantize/evaluate) -> int8_footprint_advisory_candidate; both new checkpoints are advisory-candidate. Packed higher than float is a 101-row split observation only, not a general quantization claim. Frontier: hidden96 float 610,761 B/.920792/.915226 improved at 72.986% fewer bytes; R64 int8 124,917 B/.900990/.899269 has lower quality and is 40,074 B smaller; R64 float 449,156 B and hidden128 retry 809,289 B tie mean accuracy .925743 but higher F1, while this candidate uses 63.3%/79.6% fewer bytes than those. Single-round head-only latency is noisy and not a gate; excludes capture/feature extraction/encoder/streaming/device I/O. Trigger replay is effect-free; attempt1 was invalidated before publication (metadata/scan self-match) and attempt2 regenerated outputs unchanged. Existing checkpoints/statuses untouched; manifest 268->270, 134,944,572->135,274,554 B (advisory-candidate 79->81, diagnostic 97 unchanged). Queue rev1790 leases empty/slots done/remote scratch ABSENT; raw parquet/audio and encoder weights not published; advisory/effect-free only.


## MINDs14 Whisper-small rank48 weight-only int8 fusion wave (advisory-candidate, 2027-01-03)

The wave is documented in [../../evidence/MINDS14-WHISPER-SMALL-LOWRANK48-INT8-WAVE-20270103.md](../../evidence/MINDS14-WHISPER-SMALL-LOWRANK48-INT8-WAVE-20270103.md). On MINDs14 zh-CN 502 rows (401 train/101 dev; 14 generic banking intents unchanged), frozen Whisper-small/DistilBERT encoders and a hidden-128 rank-48 low-rank head were paired with weight-only per-tensor symmetric int8 packing (float32 scales; 1-D params float32). Seeds805/806 (audited unused) reach packed 2-seed mean accuracy .9059406 and macro-F1 .9001854 vs float reference .8960396/.8916702; each packed checkpoint is 98,485 B and packed p95 is .120977/.152402 ms (mean .1366895 ms). All four predeclared conditions pass (accuracy >= .900990099, macro-F1 >= .899269009, bytes < 124,917, strict reload/dequantize/evaluate) -> rank48_int8_footprint_advisory_candidate; both new checkpoints are advisory-candidate. Versus R64 int8 (124,917 B/.900990/.899269), bytes are -26,432 B (-21.16%) and mean accuracy/F1 are +.0049505/+.0009164 (small F1 margin), strictly improving that footprint point; versus hidden96 int8 (164,991 B/.9257426/.9202778), bytes are -66,506 B (-40.31%) but accuracy/F1 are -.0198020/-.0200924; versus hidden96 float (610,761 B/.920792/.915226), bytes are -83.88% with lower quality. Packed mean above float is a 101-row split observation only (seed805 packed>float, seed806 packed<float), not a general quantization claim. Single-round head-only latency is noisy and not a gate; excludes capture/feature extraction/encoder/streaming/device I/O. Trigger replay is effect-free. Attempt1 was clean/no retry; post-run private probe/runner_result CRLF->LF normalization and final aggregate SHA cd9c6199... (wave log historical a77ba03c...) are disclosed in evidence; no metrics/checkpoints/thresholds changed. Existing checkpoints/statuses untouched; manifest 270->272, 135,274,554->135,471,524 B (advisory-candidate 81->83, diagnostic 97 unchanged). Queue rev1802 leases empty/slots done/remote scratch ABSENT; raw parquet/audio and encoder weights not published; advisory/effect-free only.
