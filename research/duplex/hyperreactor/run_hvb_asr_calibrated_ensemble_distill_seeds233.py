from __future__ import annotations
import concurrent.futures
import hashlib
import json
import os
import pathlib
import sys
import time
import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = ROOT.parent / "resource-queue"
sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore

CFG = json.loads((pathlib.Path.home() / ".hyperreactor/resource-queue/providers.local.json").read_text())
OWNER = "codex-hvb-asr-ensemble-distill-20270102"
GROUP = "model-training"
BASE = "/tmp/hr-hvb-asr-ensemble-distill-20270102"
ARTIFACT_ROOT = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102"
LOCAL_AUDIO = pathlib.Path(os.environ.get("SLUE_HVB_AUDIO_ROOT", str(pathlib.Path.home() / ".codex/hvb-private-20270101")))
LOCAL_JSON = ROOT / "hvb_dialogue_samples.jsonl"
LOCAL_SCRIPT = ROOT / "hvb_asr_calibrated_ensemble_distill_head.py"
LOCAL_W = ROOT.parent / "hf-cache/whisper-small"
LOCAL_T = ROOT.parent / "hf-cache/distilbert-multilingual"
DISTILL_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill/1"
AGGREGATE_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-aggregate/1"
EXPECTED_TEACHER_BYTES = 1197129
TASKS = {
    "hvb-asr-calibrated-small-gpuhub-a-20270101": {"resource": "gpuhub-a", "seed": 233, "corrupt_seed": 701},
    "hvb-asr-calibrated-small-gpuhub-b-20270101": {"resource": "gpuhub-b", "seed": 234, "corrupt_seed": 702},
}
TEACHERS = [
    {"name": "retry3_seed213", "family": "retry3", "seed": 213, "artifact": "SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"name": "retry3_seed214", "family": "retry3", "seed": 214, "artifact": "SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
    {"name": "consistency_seed227", "family": "consistency", "seed": 227, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"name": "consistency_seed228", "family": "consistency", "seed": 228, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
    {"name": "weight2_seed229", "family": "weight2", "seed": 229, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"name": "weight2_seed230", "family": "weight2", "seed": 230, "artifact": "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-WAVE-20270102", "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
]
ENSEMBLE_ARTIFACT = "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-WAVE-20270102"
CONSISTENCY_ARTIFACT = "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-WAVE-20270102"
COMPACT_ARTIFACT = "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-COMPACT-SEEDS231-WAVE-20270102"
MODEL_REQUIRED = [
    "models/whisper-small/preprocessor_config.json", "models/whisper-small/config.json",
    "models/whisper-small/model.safetensors", "models/whisper-small/tokenizer.json",
    "models/whisper-small/vocab.json", "models/whisper-small/merges.txt",
    "models/whisper-small/generation_config.json", "models/whisper-small/tokenizer_config.json",
    "models/whisper-small/special_tokens_map.json", "models/whisper-small/normalizer.json",
    "models/whisper-small/added_tokens.json",
    "models/distilbert-multilingual/config.json", "models/distilbert-multilingual/model.safetensors",
    "models/distilbert-multilingual/tokenizer.json", "models/distilbert-multilingual/tokenizer_config.json",
    "models/distilbert-multilingual/vocab.txt",
]

def log(msg):
    print(msg, flush=True)

def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()

def sha256_file(path):
    return sha256_bytes(pathlib.Path(path).read_bytes())

def build_teacher_manifest():
    members = []
    for t in TEACHERS:
        d = ROOT / "artifacts" / t["artifact"] / t["run_dir"]
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError(f"missing teacher artifact files for {t['name']}: {d}")
        payload = json.loads(rj.read_text(encoding="utf-8"))
        payload_seed = payload.get("seed", -1)
        if int(payload_seed) != int(t["seed"]):
            raise RuntimeError(f"teacher seed mismatch for {t['name']}: result.json={payload_seed}")
        actual_bytes = cp.stat().st_size
        if actual_bytes != EXPECTED_TEACHER_BYTES:
            raise RuntimeError(f"teacher checkpoint bytes mismatch for {t['name']}: {actual_bytes} != {EXPECTED_TEACHER_BYTES}")
        actual_sha = sha256_file(cp)
        published_sha = payload.get("checkpoint_sha256")
        if published_sha is not None and published_sha != actual_sha:
            raise RuntimeError(f"teacher checkpoint SHA mismatch vs result.json for {t['name']}: {actual_sha} != {published_sha}")
        members.append({
            "name": t["name"], "seed": int(t["seed"]), "family": t["family"],
            "checkpoint_sha256": actual_sha, "bytes": actual_bytes,
            "schema": payload.get("schema"),
            "source_artifact": t["artifact"], "source_run": t["run_dir"],
            "checkpoint_path": f"checkpoints/{t['artifact']}/{t['run_dir']}/result.pt",
            "result_json_path": f"checkpoints/{t['artifact']}/{t['run_dir']}/result.json",
            "source_result_json_sha256": sha256_file(rj),
        })
    return {
        "schema": "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-teacher-manifest/1",
        "aggregation": "average_probabilities",
        "teacher_count": len(members), "members": members,
    }

def _compact_entry(e):
    return {
        "clean": {"accuracy": e["clean"]["accuracy"], "macro_f1": e["clean"]["macro_f1"], "selective": e["clean"]["selective"]},
        "corrupt": {"accuracy": e["corrupt"]["accuracy"], "macro_f1": e["corrupt"]["macro_f1"], "selective": e["corrupt"]["selective"]},
        "p95_ms_head_only": e["p95_ms_head_only"], "p50_ms_head_only": e.get("p50_ms_head_only"), "p99_ms_head_only": e.get("p99_ms_head_only"),
        "total_checkpoint_bytes": e["total_checkpoint_bytes"], "head_count": e["head_count"], "members": e.get("members", []),
        "aggregation": e.get("aggregation"), "corrupt_seed": e.get("corrupt_seed"),
    }

def build_published_reference():
    ens_root = ROOT / "artifacts" / ENSEMBLE_ARTIFACT
    ens_by_seed = {}
    for resource, seed, tid in [("gpuhub-a", 701, "hvb-asr-calibrated-small-gpuhub-a-20270101"), ("gpuhub-b", 702, "hvb-asr-calibrated-small-gpuhub-b-20270101")]:
        rj = ens_root / tid / "result.json"
        if not rj.exists():
            raise RuntimeError(f"missing published ensemble result: {rj}")
        payload = json.loads(rj.read_text(encoding="utf-8"))
        if int(payload.get("corrupt_seed", -1)) != seed:
            raise RuntimeError(f"published ensemble corrupt_seed mismatch in {rj}")
        wanted = ["top6_three_family_mean", "single_consistency_seed227", "single_consistency_seed228", "single_retry3_seed213", "single_weight2_seed229"]
        entries = {}
        for name in wanted:
            match = [e for e in payload.get("ensembles", []) if e.get("name") == name and e.get("aggregation") == "average_probabilities"]
            if not match:
                raise RuntimeError(f"missing ensemble entry {name} average_probabilities in {rj}")
            entries[name] = _compact_entry(match[0])
        ens_by_seed[str(seed)] = {"source_run": tid, "source_result_sha256": sha256_file(rj), "corrupt_seed": seed, "entries": entries}
    def published_head(artifact, runs):
        out = {}
        for seed, tid in runs:
            rj = ROOT / "artifacts" / artifact / tid / "result.json"
            cp = ROOT / "artifacts" / artifact / tid / "result.pt"
            if not rj.exists() or not cp.exists():
                raise RuntimeError(f"missing published head artifact: {rj}")
            payload = json.loads(rj.read_text(encoding="utf-8"))
            m = payload.get("metrics", {})
            out[str(seed)] = {
                "source_run": tid, "seed": int(payload.get("seed", seed)), "schema": payload.get("schema"),
                "hidden_units": payload.get("hidden_units", 192),
                "checkpoint_bytes": cp.stat().st_size, "checkpoint_sha256": payload.get("checkpoint_sha256"),
                "source_result_sha256": sha256_file(rj),
                "metrics": {k: m.get(k) for k in ["clean_accuracy", "clean_macro_f1", "corrupt_accuracy", "corrupt_macro_f1", "clean_non_overlap_accuracy", "corrupt_non_overlap_accuracy", "threshold", "clean_selective_coverage", "clean_selective_accuracy", "corrupt_selective_coverage", "corrupt_selective_accuracy", "p95_ms_head_only"]},
            }
        return out
    reference = {
        "schema": "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-published-reference/1",
        "source": "PR #1208 / local SLUE-HVB artifacts; citation only, not recomputed by this run",
        "ensemble_eval_top6_average_probabilities": {
            "artifact": ENSEMBLE_ARTIFACT,
            "eval_mode": "deterministic eval mode (head.eval), average probabilities, family-native text batches",
            "seeds": ens_by_seed,
        },
        "published_consistency_192": {
            "artifact": CONSISTENCY_ARTIFACT,
            "caveat": "published result.json produced by the 192-hidden consistency head training script which did not call head.eval(); evaluation ran in train mode with Dropout(0.10) active and its own corrupt RNG (seed+991 consumed after train variants), not eval seeds 701/702; cited only with this caveat",
            "seeds": published_head(CONSISTENCY_ARTIFACT, [(227, "hvb-asr-calibrated-small-gpuhub-a-20270101"), (228, "hvb-asr-calibrated-small-gpuhub-b-20270101")]),
        },
        "published_compact_hidden128": {
            "artifact": COMPACT_ARTIFACT,
            "caveat": "hidden-128 compact heads (803145-byte checkpoints); compact script calls head.eval() so published metrics are eval-mode, but hidden size is 128 and corrupt RNG is seed-derived 231/232 after train variants rather than eval seeds 701/702; citation only",
            "seeds": published_head(COMPACT_ARTIFACT, [(231, "hvb-asr-calibrated-small-gpuhub-a-20270101"), (232, "hvb-asr-calibrated-small-gpuhub-b-20270101")]),
        },
    }
    return reference

def local_preflight(manifest, reference):
    rows = [json.loads(x) for x in LOCAL_JSON.read_text(encoding="utf-8").splitlines() if x.strip()]
    rels = sorted({r["audio_path"] for r in rows})
    if len(rows) != 740 or len(rels) != 740:
        raise RuntimeError(f"unexpected row/audio counts: rows={len(rows)} unique_wavs={len(rels)}")
    if sum(r["split"] == "train" for r in rows) != 500 or sum(r["split"] == "validation" for r in rows) != 240:
        raise RuntimeError("unexpected train/validation split counts")
    missing = []
    if not LOCAL_SCRIPT.exists():
        missing.append(str(LOCAL_SCRIPT))
    if not LOCAL_JSON.exists():
        missing.append(str(LOCAL_JSON))
    for rel in rels:
        pure = pathlib.PurePosixPath(rel)
        if not pure.parts or pure.parts[0] != "hvb_samples":
            raise RuntimeError(f"unexpected audio_path prefix: {rel}")
        local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
        if not local.exists():
            missing.append(str(local))
    for sub, root in [("models/whisper-small", LOCAL_W), ("models/distilbert-multilingual", LOCAL_T)]:
        for rel in MODEL_REQUIRED:
            if rel.startswith(sub + "/"):
                local = root / rel[len(sub) + 1:]
                if not local.exists():
                    missing.append(str(local))
    for meta in manifest["members"]:
        local = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"] / "result.pt"
        if not local.exists():
            missing.append(str(local))
    if missing:
        raise RuntimeError("local preflight missing: " + ", ".join(missing[:10]))
    log(f"local preflight ok: rows={len(rows)} train=500 validation=240 unique_wavs={len(rels)} models={len(MODEL_REQUIRED)} teachers={len(manifest['members'])} reference_seeds={list(reference['ensemble_eval_top6_average_probabilities']['seeds'].keys())}")
    return rows, rels

def task_obj(tid, m):
    return {
        "id": tid,
        "purpose": "SLUE-HVB calibrated ASR fusion-head single-head top6 ensemble distillation",
        "priority": 38,
        "state": "queued",
        "required": {"resource_id": m["resource"], "cpu_threads": 8, "ram_gib": 24, "gpu_vram_gib": 8, "gpu_indices": [0], "subscription_concurrency": 0},
        "allocation": None, "queued_at_us": 1, "deadline_us": None, "lease_expires_at_us": None,
        "context": {"resume_ref": f"experiment://slue-hvb-asr-robust-small/{tid}", "owner_label": GROUP, "notes": "CC-BY-4.0 SLUE-HVB; frozen Whisper-small/DistilBERT; top6 teacher average-probability distillation; single 192-hidden head; query/none; overlap abstain; effect-free"},
        "checkpoint": None,
    }

def mkdir_p(sftp, path):
    parts = path.strip("/").split("/")
    cur = ""
    for part in parts:
        cur += "/" + part
        try:
            sftp.stat(cur)
        except IOError:
            sftp.mkdir(cur)

def put_file(sftp, src, dst):
    mkdir_p(sftp, str(pathlib.PurePosixPath(dst).parent))
    sftp.put(str(src), dst, confirm=True)

def connect(v):
    c = paramiko.SSHClient()
    c.load_system_host_keys()
    c.set_missing_host_key_policy(paramiko.RejectPolicy())
    c.connect(v["host"], port=int(v["port"]), username=v["user"], look_for_keys=False, allow_agent=False, timeout=30, banner_timeout=30, auth_timeout=30, key_filename=os.path.expandvars(os.path.expanduser(v["identity_file"])))
    return c

def verify_local_artifacts(local_dir, m, manifest):
    rj, cp = local_dir / "result.json", local_dir / "result.pt"
    payload = json.loads(rj.read_text(encoding="utf-8"))
    pt_sha = sha256_file(cp)
    manifest_sha = [x["checkpoint_sha256"] for x in manifest["members"]]
    observed_sha = [x.get("checkpoint_sha256") for x in payload.get("teacher_definition", {}).get("members", [])]
    manifest_names = [x["name"] for x in manifest["members"]]
    observed_names = [x.get("name") for x in payload.get("teacher_definition", {}).get("members", [])]
    manifest_seeds = [x["seed"] for x in manifest["members"]]
    observed_seeds = [x.get("seed") for x in payload.get("teacher_definition", {}).get("members", [])]
    contract = payload.get("contract", {})
    checks = {
        "schema_matches": payload.get("schema") == DISTILL_SCHEMA,
        "seed_matches": payload.get("seed") == m["seed"],
        "corrupt_seed_matches": payload.get("corrupt_seed") == m["corrupt_seed"],
        "checkpoint_sha_matches_result_json": pt_sha == payload.get("checkpoint_sha256"),
        "checkpoint_bytes_match": cp.stat().st_size == payload.get("checkpoint_bytes") == payload.get("student", {}).get("checkpoint_bytes"),
        "teacher_names_match_manifest": observed_names == manifest_names,
        "teacher_seeds_match_manifest": observed_seeds == manifest_seeds,
        "teacher_sha_match_manifest": observed_sha == manifest_sha,
        "teacher_count_6": payload.get("teacher_definition", {}).get("teacher_count") == 6,
        "teacher_aggregation_average_probabilities": payload.get("teacher_definition", {}).get("aggregation") == "average_probabilities",
        "teacher_eval_mode": payload.get("teacher_definition", {}).get("all_eval_mode") is True,
        "teacher_weights_only": payload.get("teacher_definition", {}).get("all_loaded_with_weights_only") is True,
        "student_eval_mode_before_metrics": payload.get("student", {}).get("eval_mode_before_metrics") is True and payload.get("metrics", {}).get("eval_mode") is True and payload.get("training", {}).get("student_eval_mode_before_metrics") is True,
        "rows_counts": payload.get("rows_total") == 740 and payload.get("train_rows") == 500 and payload.get("dev_rows") == 240,
        "overlap_counts": payload.get("non_overlap_rows") == 194 and payload.get("overlap_rows") == 46,
        "hidden_units_192": payload.get("hidden_units") == 192 and payload.get("student", {}).get("hidden_units") == 192,
        "data_sha_matches": payload.get("data_sha256") == sha256_file(LOCAL_JSON),
        "audio_integrity": payload.get("audio_integrity", {}).get("files_read") == 740 and payload.get("audio_integrity", {}).get("declared_sha_verified") == 740 and payload.get("audio_integrity", {}).get("declared_sha_mismatch") == 0,
        "contract_flags": contract.get("query_or_none_only") is True and contract.get("partial_status") == "defer" and contract.get("stale_status") == "abstain" and contract.get("cancelled_status") == "abstain" and contract.get("low_confidence_status") == "abstain" and contract.get("overlap_status") == "abstain" and contract.get("stop_mapping") == "none" and contract.get("redirect_mapping") == "none" and contract.get("execution_authorized") is False and contract.get("effect_free") is True and contract.get("effect_invoked") is False and contract.get("consistency_augmentation") is True,
        "train_35_epochs": payload.get("training", {}).get("epochs") == 35 and payload.get("training", {}).get("epochs_completed") == 35,
        "kd_and_consistency_weights": payload.get("training", {}).get("loss", {}).get("kd_weight") == 1.0 and payload.get("training", {}).get("loss", {}).get("consistency_weight") == 0.25 and payload.get("training", {}).get("loss", {}).get("corrupt_gt_ce_weight") == 0.65,
    }
    return {
        "result_verified": all(checks.values()),
        "verification_checks": checks,
        "result_schema": payload.get("schema"), "result_seed": payload.get("seed"), "result_corrupt_seed": payload.get("corrupt_seed"),
        "checkpoint_sha256": pt_sha, "checkpoint_bytes": cp.stat().st_size,
        "result_json_sha256": sha256_file(rj),
        "student_eval_mode_before_metrics": payload.get("student", {}).get("eval_mode_before_metrics"),
        "teacher_eval_mode": payload.get("teacher_definition", {}).get("all_eval_mode"),
        "artifact": str(rj),
    }

def run(item, manifest, rels):
    tid, m = item
    v = CFG[m["resource"]]
    remote = BASE + "/" + tid
    c = connect(v)
    try:
        c.exec_command(f"rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data/hvb_samples {remote}/models/whisper-small {remote}/models/distilbert-multilingual {remote}/checkpoints {remote}/out")[1].read()
        s = c.open_sftp()
        put_file(s, LOCAL_SCRIPT, remote + "/scripts/" + LOCAL_SCRIPT.name)
        put_file(s, LOCAL_JSON, remote + "/data/hvb_dialogue_samples.jsonl")
        put_file(s, ARTIFACT_ROOT / "teacher_manifest.json", remote + "/data/teacher_manifest.json")
        put_file(s, ARTIFACT_ROOT / "published_reference.json", remote + "/data/published_reference.json")
        log(f"[{tid}] uploaded script/json/manifests")
        for rel in rels:
            pure = pathlib.PurePosixPath(rel)
            local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
            put_file(s, local, remote + "/data/hvb_samples/" + pathlib.PurePosixPath(*pure.parts[1:]).as_posix())
        log(f"[{tid}] uploaded {len(rels)} wavs")
        for local_root, remote_sub in [(LOCAL_W, "models/whisper-small"), (LOCAL_T, "models/distilbert-multilingual")]:
            files = sorted(p for p in local_root.rglob("*") if p.is_file())
            for p in files:
                put_file(s, p, remote + "/" + remote_sub + "/" + p.relative_to(local_root).as_posix())
            log(f"[{tid}] uploaded {len(files)} files for {remote_sub}")
        for meta in manifest["members"]:
            local_dir = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"]
            put_file(s, local_dir / "result.pt", remote + "/" + meta["checkpoint_path"])
            put_file(s, local_dir / "result.json", remote + "/" + meta["result_json_path"])
        log(f"[{tid}] uploaded {len(manifest['members'])} teacher checkpoints + result.json")
        required = ["scripts/" + LOCAL_SCRIPT.name, "data/hvb_dialogue_samples.jsonl", "data/teacher_manifest.json", "data/published_reference.json"] + MODEL_REQUIRED
        for meta in manifest["members"]:
            required.append(meta["checkpoint_path"])
        missing_remote = []
        for rel in required:
            try:
                s.stat(remote + "/" + rel)
            except IOError:
                missing_remote.append(rel)
        if missing_remote:
            raise RuntimeError("preflight missing remote files: " + ",".join(missing_remote[:10]))
        wav_cmd = f"find {remote}/data/hvb_samples -type f -name '*.wav' | wc -l"
        _, wout, _ = c.exec_command(wav_cmd)
        wav_count = int(wout.read().decode("utf-8", "replace").strip() or "0")
        if wav_count != len(rels):
            raise RuntimeError(f"preflight wav count mismatch: remote={wav_count} expected={len(rels)}")
        sha_cmd = "cd " + remote + " && sha256sum data/hvb_dialogue_samples.jsonl " + " ".join(meta["checkpoint_path"] for meta in manifest["members"])
        _, shouted, _ = c.exec_command(sha_cmd)
        sha_text = shouted.read().decode("utf-8", "replace")
        sha_rc = shouted.channel.recv_exit_status()
        if sha_rc != 0:
            raise RuntimeError(f"remote sha256sum preflight failed rc={sha_rc}")
        remote_sha = {}
        for line in sha_text.splitlines():
            parts = line.strip().split(None, 1)
            if len(parts) == 2:
                remote_sha[parts[1].lstrip("*")] = parts[0]
        expected_remote = {"data/hvb_dialogue_samples.jsonl": sha256_file(LOCAL_JSON)}
        for meta in manifest["members"]:
            expected_remote[meta["checkpoint_path"]] = meta["checkpoint_sha256"]
        sha_mismatch = [rel for rel, exp in expected_remote.items() if remote_sha.get(rel) != exp]
        if sha_mismatch:
            raise RuntimeError("remote sha256 preflight mismatch: " + ",".join(sha_mismatch[:10]))
        s.close()
        log(f"[{tid}] remote preflight ok: {len(required)} required files, {wav_count} wavs, sha256 verified jsonl+{len(manifest['members'])} teachers")
        cmd = (f"cd {remote} && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/{LOCAL_SCRIPT.name} "
               f"--audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --teachers-manifest data/teacher_manifest.json --published-reference data/published_reference.json --device cuda:0 "
               f"--seed {m['seed']} --corrupt-seed {m['corrupt_seed']} --epochs 35 --batch 32 --decode-batch 8 --text-batch 128 --variants 3 --hidden 192 --dropout 0.10 --lr 0.002 --weight-decay 0.02 --query-weight 1.25 --label-smoothing 0.02 --corrupt-loss-weight 0.65 --kd-weight 1.0 --consistency-weight 0.25 --out out/result.json")
        log(f"[{tid}] starting train+eval on {m['resource']} seed={m['seed']} corrupt_seed={m['corrupt_seed']}")
        _, o, e = c.exec_command(cmd)
        stdout = o.read().decode("utf-8", "replace")
        stderr = e.read().decode("utf-8", "replace")
        code = o.channel.recv_exit_status()
        local_dir = ARTIFACT_ROOT / tid
        local_dir.mkdir(parents=True, exist_ok=True)
        (local_dir / "stdout.log").write_text(stdout, encoding="utf-8")
        (local_dir / "stderr.log").write_text(stderr, encoding="utf-8")
        s = c.open_sftp()
        missing_result = False
        missing_pt = False
        try:
            s.get(remote + "/out/result.json", str(local_dir / "result.json"))
        except IOError:
            missing_result = True
        try:
            s.get(remote + "/out/result.pt", str(local_dir / "result.pt"))
        except IOError:
            missing_pt = True
        s.close()
        remote_pt_check = None
        remote_pt_load_weights_only_ok = None
        if not missing_pt:
            verify_cmd = (f"cd {remote} && python3 -c \"import torch; d=torch.load('out/result.pt', map_location='cpu', weights_only=True); "
                          "print(d['schema'], d['classes'], int(d['seed']), int(d['hidden_units']), sorted(d['state_dict'].keys()), int(sum(v.numel() for v in d['state_dict'].values())))\"")
            _, vo, ve = c.exec_command(verify_cmd)
            remote_pt_check = vo.read().decode("utf-8", "replace") + ve.read().decode("utf-8", "replace")
            remote_pt_load_weights_only_ok = vo.channel.recv_exit_status() == 0
        diag = c.exec_command(f"find {remote}/out -maxdepth 1 -type f -ls 2>/dev/null; ls -la {remote}/out 2>/dev/null")[1].read().decode("utf-8", "replace")
        result = {
            "task_id": tid, "resource": m["resource"], "seed": m["seed"], "corrupt_seed": m["corrupt_seed"],
            "returncode": code, "stdout_tail": stdout[-5000:], "stderr_tail": stderr[-3000:],
            "remote_diag": diag, "missing_result": missing_result, "missing_pt": missing_pt,
            "remote_pt_load_weights_only_ok": remote_pt_load_weights_only_ok, "remote_pt_check": (remote_pt_check or "").strip(),
            "artifact": str(local_dir / "result.json"),
        }
        if not missing_result and not missing_pt:
            result.update(verify_local_artifacts(local_dir, m, manifest))
            if remote_pt_load_weights_only_ok is not True:
                result["result_verified"] = False
        result_sha = sha256_file(local_dir / "result.json") if not missing_result else None
        result["result_json_sha256"] = result_sha
        log(f"[{tid}] finished returncode={code} missing_result={missing_result} missing_pt={missing_pt} result_verified={result.get('result_verified')} checkpoint_sha256={result.get('checkpoint_sha256')}")
        return result
    finally:
        try:
            c.exec_command(f"rm -rf {remote}; rmdir {BASE} 2>/dev/null || true")[1].read()
        except Exception:
            pass
        try:
            c.close()
        except Exception:
            pass

def claim_run(tid, m, manifest, rels, store):
    while True:
        try:
            token = store.claim_next(OWNER, GROUP, task_id=tid, lease_us=8 * 60 * 60 * 1_000_000)["fence_token"]
            break
        except Exception as exc:
            if "capacity is occupied" not in str(exc):
                raise
            log(f"[{tid}] capacity is occupied; sleeping 15s before retry")
            time.sleep(15)
    log(f"[{tid}] claimed lease owner={OWNER} resource={m['resource']} seed={m['seed']} corrupt_seed={m['corrupt_seed']}")
    try:
        result = run((tid, m), manifest, rels)
        ok = result["returncode"] == 0 and not result["missing_result"] and not result["missing_pt"] and result.get("result_verified") is True
        store.release(tid, OWNER, token, outcome="done" if ok else "failed", detail=f"returncode={result['returncode']}; missing_result={result['missing_result']}; missing_pt={result['missing_pt']}; verified={result.get('result_verified')}; seed={m['seed']}; corrupt_seed={m['corrupt_seed']}")
        result["queue_outcome"] = "done" if ok else "failed"
        log(f"[{tid}] released lease outcome={result['queue_outcome']}")
        return result
    except Exception as exc:
        try:
            store.release(tid, OWNER, token, outcome="failed", detail=repr(exc)[:400])
        except Exception:
            pass
        raise

def compact_metric_summary(block):
    return {
        "accuracy": block["accuracy"], "macro_f1": block["macro_f1"],
        "non_overlap_accuracy": block["non_overlap_accuracy"], "non_overlap_rows": block["non_overlap_rows"], "overlap_rows": block["overlap_rows"],
        "overlap_forced_abstain_rate": block["overlap_forced_abstain_rate"],
        "selective": block["selective"], "threshold_grid": block["threshold_grid"],
    }

def compact_teacher_entry(e):
    return {
        "name": e.get("name"), "family": e.get("family"), "seed": e.get("seed"),
        "checkpoint_sha256": e.get("checkpoint_sha256"), "checkpoint_bytes": e.get("checkpoint_bytes"), "parameter_count": e.get("parameter_count"),
        "head_count": e.get("head_count", 1), "aggregation": e.get("aggregation"),
        "clean": compact_metric_summary(e["clean"]), "corrupt": compact_metric_summary(e["corrupt"]),
        "clean_accuracy": e["clean"]["accuracy"], "clean_macro_f1": e["clean"]["macro_f1"],
        "corrupt_accuracy": e["corrupt"]["accuracy"], "corrupt_macro_f1": e["corrupt"]["macro_f1"],
        "latency": e.get("latency"),
        "p50_ms_head_only": e.get("p50_ms_head_only"), "p95_ms_head_only": e.get("p95_ms_head_only"), "p99_ms_head_only": e.get("p99_ms_head_only"),
        "total_checkpoint_bytes": e.get("total_checkpoint_bytes"),
        "selection_rule": e.get("selection_rule"),
        "clean_selective": e["clean"]["selective"], "corrupt_selective": e["corrupt"]["selective"],
    }

def enrich_run(r):
    enriched = dict(r)
    p = pathlib.Path(r.get("artifact", ""))
    if p.exists():
        try:
            payload = json.loads(p.read_text(encoding="utf-8"))
            m = payload.get("metrics", {})
            enriched.update({
                "result_schema": payload.get("schema"), "result_seed": payload.get("seed"),
                "result_corrupt_seed": payload.get("corrupt_seed"), "hidden_units": payload.get("hidden_units"),
                "result_json_sha256": sha256_file(p),
                "student": {
                    "architecture": payload.get("student", {}).get("architecture"),
                    "hidden_units": payload.get("student", {}).get("hidden_units"),
                    "dropout": payload.get("student", {}).get("dropout"),
                    "parameter_count": payload.get("student", {}).get("parameter_count"),
                    "checkpoint_bytes": payload.get("student", {}).get("checkpoint_bytes"),
                    "checkpoint_sha256": payload.get("student", {}).get("checkpoint_sha256"),
                    "eval_mode_before_metrics": payload.get("student", {}).get("eval_mode_before_metrics"),
                    "clean": compact_metric_summary(m["clean"]), "corrupt": compact_metric_summary(m["corrupt"]),
                    "clean_accuracy": m["clean_accuracy"], "clean_macro_f1": m["clean_macro_f1"],
                    "corrupt_accuracy": m["corrupt_accuracy"], "corrupt_macro_f1": m["corrupt_macro_f1"],
                    "selective": m.get("selective"), "threshold_grid": m.get("threshold_grid"),
                    "latency": m.get("latency"), "p50_ms_head_only": m.get("p50_ms_head_only"), "p95_ms_head_only": m.get("p95_ms_head_only"), "p99_ms_head_only": m.get("p99_ms_head_only"),
                },
                "teacher_top6_metrics": compact_teacher_entry(payload.get("teacher_top6_metrics", {})),
                "teacher_best_single_metrics": compact_teacher_entry(payload.get("teacher_best_single_metrics", {})),
                "teacher_best_clean_single_metrics": compact_teacher_entry(payload.get("teacher_best_clean_single_metrics", {})),
                "teacher_best_corrupt_single_metrics": compact_teacher_entry(payload.get("teacher_best_corrupt_single_metrics", {})),
                "teacher_single_head_metrics": [compact_teacher_entry(e) for e in payload.get("teacher_single_head_metrics", [])],
                "comparison": payload.get("comparison"),
                "published_reference": payload.get("published_reference"),
                "feature_pipeline": payload.get("feature_pipeline"),
                "training_config": payload.get("training", {}).get("loss"),
                "teacher_definition": payload.get("teacher_definition"),
                "contract": payload.get("contract"),
                "limitations": payload.get("limitations"),
                "timing": payload.get("timing"), "device": payload.get("device"),
                "data_sha256": payload.get("data_sha256"),
                "audio_integrity": payload.get("audio_integrity"),
            })
            enriched["result_sha256"] = enriched["result_json_sha256"]
        except Exception as exc:
            enriched["result_read_error"] = repr(exc)
    return enriched

def main():
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    manifest = build_teacher_manifest()
    published_reference = build_published_reference()
    rows, rels = local_preflight(manifest, published_reference)
    (ARTIFACT_ROOT / "teacher_manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    (ARTIFACT_ROOT / "published_reference.json").write_text(json.dumps(published_reference, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log(f"manifest teachers={len(manifest['members'])} aggregation={manifest['aggregation']} artifact_root={ARTIFACT_ROOT}")
    store = QueueStore(QUEUE)
    existing = {t["id"]: t for t in store.status()["plan"]["tasks"]}
    for tid, m in TASKS.items():
        if tid not in existing:
            store.enqueue(task_obj(tid, m), OWNER)
        elif existing[tid]["state"] in {"done", "failed", "expired", "cancelled"}:
            store.requeue(tid, OWNER, detail=f"reused terminal calibrated-small slot for ensemble-distill seed={m['seed']} corrupt_seed={m['corrupt_seed']}")
    results = []
    with concurrent.futures.ThreadPoolExecutor(2) as ex:
        futs = {ex.submit(claim_run, tid, m, manifest, rels, store): (tid, m) for tid, m in TASKS.items()}
        for fut, item in futs.items():
            try:
                results.append(fut.result())
            except Exception as exc:
                results.append({"task_id": item[0], "resource": item[1]["resource"], "seed": item[1]["seed"], "corrupt_seed": item[1]["corrupt_seed"], "returncode": -1, "missing_result": True, "missing_pt": True, "result_verified": False, "error": repr(exc)})
    run_summaries = [enrich_run(r) for r in results]
    st = store.status()
    our_active = [l for l in st["leases"] if l.get("task_id") in TASKS or l.get("owner") == OWNER]
    overall_success = all(r.get("returncode") == 0 and not r.get("missing_result") and not r.get("missing_pt") and r.get("result_verified") is True for r in run_summaries)
    aggregate = {
        "schema": AGGREGATE_SCHEMA,
        "owner": OWNER, "group": GROUP,
        "artifact_root": str(ARTIFACT_ROOT.relative_to(ROOT)).replace("\\", "/"),
        "teacher_manifest": {"path": str((ARTIFACT_ROOT / "teacher_manifest.json").relative_to(ROOT)).replace("\\", "/"), "sha256": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"), "aggregation": manifest["aggregation"], "members": [{"name": m["name"], "seed": m["seed"], "family": m["family"], "checkpoint_sha256": m["checkpoint_sha256"], "bytes": m["bytes"]} for m in manifest["members"]]},
        "published_reference_path": str((ARTIFACT_ROOT / "published_reference.json").relative_to(ROOT)).replace("\\", "/"),
        "published_reference_sha256": sha256_file(ARTIFACT_ROOT / "published_reference.json"),
        "runs": run_summaries,
        "overall_success": overall_success,
        "queue": {"audit": st["audit"], "revision": st["plan"]["revision"], "lease_count": len(st["leases"]), "leases": st["leases"], "our_active_leases": our_active, "digest": st["digest"]},
    }
    (ARTIFACT_ROOT / "aggregate.json").write_text(json.dumps(aggregate, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log(json.dumps({"schema": AGGREGATE_SCHEMA, "overall_success": overall_success, "run_count": len(run_summaries), "artifact_root": aggregate["artifact_root"], "queue": aggregate["queue"]}, ensure_ascii=False, indent=2))
    return 0 if overall_success else 1

if __name__ == "__main__":
    raise SystemExit(main())