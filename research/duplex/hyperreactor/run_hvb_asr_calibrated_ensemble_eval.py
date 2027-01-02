from __future__ import annotations
import concurrent.futures
import hashlib
import json
import os
import pathlib
import random
import sys
import time
import paramiko
ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = ROOT.parent / "resource-queue"
sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore
CFG = json.loads((pathlib.Path.home() / ".hyperreactor/resource-queue/providers.local.json").read_text())
OWNER = "codex-hvb-asr-calibrated-ensemble-20270102"
GROUP = "model-training"
BASE = "/tmp/hr-hvb-asr-calibrated-ensemble-20270102"
ARTIFACT_ROOT = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-WAVE-20270102"
LOCAL_AUDIO = pathlib.Path(os.environ.get("SLUE_HVB_AUDIO_ROOT", str(pathlib.Path.home() / ".codex/hvb-private-20270101")))
LOCAL_JSON = ROOT / "hvb_dialogue_samples.jsonl"
LOCAL_SCRIPT = ROOT / "hvb_asr_calibrated_ensemble_eval.py"
LOCAL_W = ROOT.parent / "hf-cache/whisper-small"
LOCAL_T = ROOT.parent / "hf-cache/distilbert-multilingual"
TASKS = {
    "hvb-asr-calibrated-small-gpuhub-a-20270101": {"resource": "gpuhub-a", "corrupt_seed": 701},
    "hvb-asr-calibrated-small-gpuhub-b-20270101": {"resource": "gpuhub-b", "corrupt_seed": 702},
}
FAMILIES = [
    ("retry3", "SLUE-HVB-ASR-CALIBRATED-SMALL-RETRY3-SEEDS213-WAVE-20270102", [213, 214]),
    ("reseed4", "SLUE-HVB-ASR-CALIBRATED-SMALL-RESEED4-SEEDS215-WAVE-20270102", [215, 216]),
    ("queryweight1", "SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT1-SEEDS217-WAVE-20270102", [217, 218]),
    ("queryweight15", "SLUE-HVB-ASR-CALIBRATED-QUERYWEIGHT15-SEEDS219-WAVE-20270102", [219, 220]),
    ("stability", "SLUE-HVB-ASR-CALIBRATED-SMALL-STABILITY-SEEDS225-WAVE-20270102", [225, 226]),
    ("consistency", "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-SEEDS227-WAVE-20270102", [227, 228]),
    ("weight2", "SLUE-HVB-ASR-CALIBRATED-CONSISTENCY-WEIGHT2-SEEDS229-WAVE-20270102", [229, 230]),
]
RUN_DIRS = ["hvb-asr-calibrated-small-gpuhub-a-20270101", "hvb-asr-calibrated-small-gpuhub-b-20270101"]
EXPECTED_CHECKPOINT_BYTES = 1197129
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
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()

def published_values(payload):
    metrics = payload.get("metrics", {})
    if "clean_accuracy" in metrics and "clean_macro_f1" in metrics:
        return float(metrics["clean_accuracy"]), float(metrics["clean_macro_f1"]), {"accuracy": "clean_accuracy", "macro_f1": "clean_macro_f1"}
    if "all_accuracy" in metrics and "all_macro_f1" in metrics:
        return float(metrics["all_accuracy"]), float(metrics["all_macro_f1"]), {"accuracy": "all_accuracy", "macro_f1": "all_macro_f1"}
    raise RuntimeError("missing published clean accuracy/macro-F1")

def build_manifest():
    members, skipped = [], []
    for family, artifact, seeds in FAMILIES:
        for run_dir, seed in zip(RUN_DIRS, seeds):
            d = ROOT / "artifacts" / artifact / run_dir
            name = f"{family}_seed{seed}"
            rj, cp = d / "result.json", d / "result.pt"
            if not rj.exists() or not cp.exists():
                skipped.append({"name": name, "seed": seed, "reason": "missing result.json or result.pt", "source": str(d.relative_to(ROOT)).replace("\\", "/")})
                continue
            payload = json.loads(rj.read_text(encoding="utf-8"))
            payload_seed = payload.get("seed", -1)
            if int(payload_seed) != seed:
                skipped.append({"name": name, "seed": seed, "reason": f"seed mismatch in result.json: {payload_seed}"})
                continue
            try:
                p_acc, p_f1, p_keys = published_values(payload)
            except Exception as exc:
                skipped.append({"name": name, "seed": seed, "reason": str(exc)})
                continue
            actual_bytes = cp.stat().st_size
            if actual_bytes != EXPECTED_CHECKPOINT_BYTES:
                skipped.append({"name": name, "seed": seed, "reason": f"incompatible checkpoint bytes {actual_bytes} != {EXPECTED_CHECKPOINT_BYTES}"})
                continue
            actual_sha = sha256_file(cp)
            published_sha = payload.get("checkpoint_sha256")
            if published_sha is not None and published_sha != actual_sha:
                raise RuntimeError(f"checkpoint SHA mismatch vs result.json for {name}: {actual_sha} != {published_sha}")
            rel_ckpt = f"checkpoints/{artifact}/{run_dir}/result.pt"
            rel_json = f"checkpoints/{artifact}/{run_dir}/result.json"
            members.append({
                "name": name, "seed": seed, "family": family,
                "schema": payload.get("schema"), "checkpoint_sha256": actual_sha, "bytes": actual_bytes,
                "published_clean_accuracy": p_acc, "published_clean_macro_f1": p_f1, "published_metric_keys": p_keys,
                "checkpoint_path": rel_ckpt, "result_json_path": rel_json,
                "source_artifact": artifact, "source_run": run_dir,
            })
    manifest = {
        "schema": "hyperreactor.slue-hvb.asr-calibrated-ensemble-eval-manifest/1",
        "members": members, "skipped": skipped, "expected_checkpoint_bytes": EXPECTED_CHECKPOINT_BYTES,
    }
    return manifest

def validation_audio_paths():
    rows = [json.loads(x) for x in LOCAL_JSON.read_text(encoding="utf-8").splitlines() if x.strip()]
    val = [r for r in rows if r["split"] == "validation"]
    rels = sorted({r["audio_path"] for r in val})
    return rows, val, rels

def local_preflight(rows, val, rels, manifest):
    missing = []
    for p in [LOCAL_SCRIPT, LOCAL_JSON]:
        if not p.exists(): missing.append(str(p))
    for rel in rels:
        pure = pathlib.PurePosixPath(rel)
        if pure.parts[0] != "hvb_samples": raise RuntimeError(f"unexpected audio_path prefix: {rel}")
        local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
        if not local.exists(): missing.append(str(local))
    for sub, root in [("models/whisper-small", LOCAL_W), ("models/distilbert-multilingual", LOCAL_T)]:
        for rel in MODEL_REQUIRED:
            if rel.startswith(sub + "/"):
                local = root / rel[len(sub) + 1:]
                if not local.exists(): missing.append(str(local))
    for m in manifest["members"]:
        local = ROOT / "artifacts" / m["source_artifact"] / m["source_run"] / "result.pt"
        if not local.exists(): missing.append(str(local))
    if missing:
        raise RuntimeError("local preflight missing: " + ", ".join(missing[:10]))
    if len(rows) != 740 or len(val) != 240:
        raise RuntimeError(f"unexpected row counts: total={len(rows)} validation={len(val)}")
    log(f"local preflight ok: rows={len(rows)} validation={len(val)} unique_wavs={len(rels)} manifest_members={len(manifest['members'])} skipped={len(manifest['skipped'])}")

def task_obj(tid, m):
    return {
        "id": tid,
        "purpose": "SLUE-HVB calibrated ASR fusion-head offline ensemble evaluation",
        "priority": 38,
        "state": "queued",
        "required": {"resource_id": m["resource"], "cpu_threads": 8, "ram_gib": 24, "gpu_vram_gib": 8, "gpu_indices": [0], "subscription_concurrency": 0},
        "allocation": None, "queued_at_us": 1, "deadline_us": None, "lease_expires_at_us": None,
        "context": {"resume_ref": f"experiment://slue-hvb-asr-robust-small/{tid}", "owner_label": GROUP, "notes": "CC-BY-4.0 SLUE-HVB; frozen Whisper-small/DistilBERT; offline calibrated-head ensemble eval; query/none; overlap abstain; effect-free"},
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

def run(item, manifest, rels, val):
    tid, m, token = item
    v = CFG[m["resource"]]
    remote = BASE + "/" + tid
    c = connect(v)
    try:
        c.exec_command(f"rm -rf {remote} && mkdir -p {remote}/scripts {remote}/data/hvb_samples/validation {remote}/models/whisper-small {remote}/models/distilbert-multilingual {remote}/checkpoints {remote}/out")[1].read()
        s = c.open_sftp()
        put_file(s, LOCAL_SCRIPT, remote + "/scripts/hvb_asr_calibrated_ensemble_eval.py")
        put_file(s, LOCAL_JSON, remote + "/data/hvb_dialogue_samples.jsonl")
        put_file(s, ARTIFACT_ROOT / "manifest.json", remote + "/data/manifest.json")
        for rel in rels:
            pure = pathlib.PurePosixPath(rel)
            local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
            put_file(s, local, remote + "/data/hvb_samples/" + pathlib.PurePosixPath(*pure.parts[1:]).as_posix())
        log(f"[{tid}] uploaded script/json/manifest and {len(rels)} validation wavs")
        for local_root, remote_sub in [(LOCAL_W, "models/whisper-small"), (LOCAL_T, "models/distilbert-multilingual")]:
            files = sorted(p for p in local_root.rglob("*") if p.is_file())
            for p in files:
                put_file(s, p, remote + "/" + remote_sub + "/" + p.relative_to(local_root).as_posix())
            log(f"[{tid}] uploaded {len(files)} files for {remote_sub}")
        for meta in manifest["members"]:
            local_dir = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"]
            put_file(s, local_dir / "result.pt", remote + "/" + meta["checkpoint_path"])
            put_file(s, local_dir / "result.json", remote + "/" + meta["result_json_path"])
        log(f"[{tid}] uploaded {len(manifest['members'])} checkpoints + result.json files")
        required = ["scripts/hvb_asr_calibrated_ensemble_eval.py", "data/hvb_dialogue_samples.jsonl", "data/manifest.json"] + MODEL_REQUIRED
        for meta in manifest["members"]:
            required.extend([meta["checkpoint_path"], meta["result_json_path"]])
        for rel in rels:
            pure = pathlib.PurePosixPath(rel)
            required.append("data/hvb_samples/" + pathlib.PurePosixPath(*pure.parts[1:]).as_posix())
        missing_remote = []
        for rel in required:
            try:
                s.stat(remote + "/" + rel)
            except IOError:
                missing_remote.append(rel)
        if missing_remote:
            raise RuntimeError("preflight missing remote files: " + ",".join(missing_remote[:10]))
        wav_cmd = f"find {remote}/data/hvb_samples/validation -maxdepth 1 -type f -name '*.wav' | wc -l"
        _, wout, _ = c.exec_command(wav_cmd)
        wav_count = int(wout.read().decode("utf-8", "replace").strip() or "0")
        if wav_count != len(rels):
            raise RuntimeError(f"preflight wav count mismatch: remote={wav_count} expected={len(rels)}")
        s.close()
        log(f"[{tid}] remote preflight ok: {len(required)} required files, {wav_count} validation wavs; starting eval on {m['resource']} corrupt_seed={m['corrupt_seed']}")
        cmd = (f"cd {remote} && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/hvb_asr_calibrated_ensemble_eval.py "
               f"--audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --manifest data/manifest.json --device cuda:0 --seed {m['corrupt_seed']} --decode-batch 8 --out out/result.json")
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
        try:
            s.get(remote + "/out/result.json", str(local_dir / "result.json"))
        except IOError:
            missing_result = True
        s.close()
        diag = c.exec_command(f"find {remote}/out -maxdepth 1 -type f -ls 2>/dev/null; ls -la {remote}/out 2>/dev/null")[1].read().decode("utf-8", "replace")
        result = {
            "task_id": tid, "resource": m["resource"], "corrupt_seed": m["corrupt_seed"], "returncode": code,
            "stdout_tail": stdout[-5000:], "stderr_tail": stderr[-3000:], "remote_diag": diag,
            "missing_result": missing_result, "artifact": str(local_dir / "result.json"),
        }
        if not missing_result:
            result["result_sha256"] = sha256_file(local_dir / "result.json")
        result_sha = result.get("result_sha256")
        log(f"[{tid}] eval finished returncode={code} missing_result={missing_result} result_sha256={result_sha}")
        return result
    finally:
        try:
            c.exec_command(f"rm -rf {remote}")[1].read()
        except Exception:
            pass
        try:
            c.close()
        except Exception:
            pass

def claim_run(tid, m, manifest, rels, val):
    while True:
        try:
            token = store.claim_next(OWNER, GROUP, task_id=tid, lease_us=6 * 60 * 60 * 1_000_000)["fence_token"]
            break
        except Exception as exc:
            if "capacity is occupied" not in str(exc):
                raise
            delay = random.uniform(15.0, 20.0)
            log(f"[{tid}] capacity is occupied; sleeping {delay:.1f}s before retry")
            time.sleep(delay)
    log(f"[{tid}] claimed lease owner={OWNER} resource={m['resource']} corrupt_seed={m['corrupt_seed']}")
    try:
        result = run((tid, m, token), manifest, rels, val)
        ok = result["returncode"] == 0 and not result["missing_result"]
        store.release(tid, OWNER, token, outcome="done" if ok else "failed", detail=f"returncode={result['returncode']}; missing_result={result['missing_result']}; corrupt_seed={m['corrupt_seed']}")
        result["queue_outcome"] = "done" if ok else "failed"
        log(f"[{tid}] released lease outcome={result['queue_outcome']}")
        return result
    except Exception as exc:
        try:
            store.release(tid, OWNER, token, outcome="failed", detail=repr(exc)[:400])
        except Exception:
            pass
        raise

ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
manifest = build_manifest()
rows, val, rels = validation_audio_paths()
local_preflight(rows, val, rels, manifest)
(ARTIFACT_ROOT / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
log(f"manifest: members={len(manifest['members'])} skipped={len(manifest['skipped'])} artifact_root={ARTIFACT_ROOT}")
store = QueueStore(QUEUE)
existing = {t["id"]: t for t in store.status()["plan"]["tasks"]}
for tid, m in TASKS.items():
    if tid not in existing:
        store.enqueue(task_obj(tid, m), OWNER)
    elif existing[tid]["state"] in {"done", "failed", "expired", "cancelled"}:
        store.requeue(tid, OWNER, detail=f"reused terminal calibrated-small slot for calibrated-ensemble eval seed={m['corrupt_seed']}")
results = []
with concurrent.futures.ThreadPoolExecutor(2) as ex:
    futs = {ex.submit(claim_run, tid, m, manifest, rels, val): (tid, m) for tid, m in TASKS.items()}
    for fut, item in futs.items():
        try:
            results.append(fut.result())
        except Exception as exc:
            results.append({"task_id": item[0], "resource": item[1]["resource"], "corrupt_seed": item[1]["corrupt_seed"], "returncode": -1, "missing_result": True, "error": repr(exc)})
run_summaries = []
for r in results:
    enriched = dict(r)
    p = pathlib.Path(r.get("artifact", ""))
    if p.exists():
        try:
            payload = json.loads(p.read_text(encoding="utf-8"))
            enriched["result_schema"] = payload.get("schema")
            enriched["result_corrupt_seed"] = payload.get("corrupt_seed")
            enriched["pipeline_validation_passed"] = bool(payload.get("pipeline_validation", {}).get("passed"))
            enriched["pipeline_validation_strict_1e-9_passed"] = payload.get("pipeline_validation", {}).get("strict_1e-9_passed")
            enriched["pipeline_validation_exact_match_count"] = payload.get("pipeline_validation", {}).get("exact_match_count")
            enriched["pipeline_validation_tolerance"] = payload.get("pipeline_validation", {}).get("tolerance")
            enriched["pipeline_validation_max_abs_diff"] = payload.get("pipeline_validation", {}).get("max_abs_diff")
            enriched["compatible_members"] = len(payload.get("members", []))
            enriched["skipped_members"] = payload.get("skipped_members", [])
            enriched["ensemble_entry_count"] = len(payload.get("ensembles", []))
            enriched["wall_seconds_total"] = payload.get("timing", {}).get("wall_seconds_total")
            enriched["result_sha256"] = sha256_file(p)
        except Exception as exc:
            enriched["result_read_error"] = repr(exc)
    run_summaries.append(enriched)
st = store.status()
our_active = [l for l in st["leases"] if l.get("task_id") in TASKS or l.get("owner") == OWNER]
overall_success = all(r.get("returncode") == 0 and not r.get("missing_result") and r.get("pipeline_validation_passed") is True for r in run_summaries)
aggregate = {
    "schema": "hyperreactor.slue-hvb.asr-calibrated-ensemble-eval-aggregate/1",
    "owner": OWNER, "group": GROUP,
    "artifact_root": str(ARTIFACT_ROOT.relative_to(ROOT)).replace("\\", "/"),
    "manifest": {"path": str((ARTIFACT_ROOT / "manifest.json").relative_to(ROOT)).replace("\\", "/"), "members": len(manifest["members"]), "skipped": manifest["skipped"]},
    "runs": run_summaries,
    "overall_success": overall_success,
    "queue": {"audit": st["audit"], "revision": st["plan"]["revision"], "lease_count": len(st["leases"]), "leases": st["leases"], "our_active_leases": our_active, "digest": st["digest"]},
}
(ARTIFACT_ROOT / "aggregate.json").write_text(json.dumps(aggregate, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
log(json.dumps(aggregate, ensure_ascii=False, indent=2))
raise SystemExit(0 if overall_success else 1)
