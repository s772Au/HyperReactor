from __future__ import annotations
import concurrent.futures
import hashlib
import json
import math
import os
import pathlib
import statistics
import sys
import time
import paramiko

ROOT = pathlib.Path(__file__).resolve().parent
QUEUE = ROOT.parent / "resource-queue"
sys.path.insert(0, str(QUEUE))
from queue_store_impl import QueueStore

CFG = json.loads((pathlib.Path.home() / ".hyperreactor/resource-queue/providers.local.json").read_text())
OWNER = "codex-hvb-asr-distill-seeds235-20270102"
GROUP = "model-training"
BASE = "/tmp/hr-hvb-asr-distill-seeds235-20270102"
ARTIFACT_ROOT = ROOT / "artifacts/SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-SEEDS235-WAVE-20270102"
PREV_ARTIFACT = "SLUE-HVB-ASR-CALIBRATED-ENSEMBLE-DISTILL-WAVE-20270102"
LOCAL_AUDIO = pathlib.Path(os.environ.get("SLUE_HVB_AUDIO_ROOT", str(pathlib.Path.home() / ".codex/hvb-private-20270101")))
LOCAL_JSON = ROOT / "hvb_dialogue_samples.jsonl"
LOCAL_SCRIPT = ROOT / "hvb_asr_calibrated_ensemble_distill_seeds235_head.py"
LOCAL_W = ROOT.parent / "hf-cache/whisper-small"
LOCAL_T = ROOT.parent / "hf-cache/distilbert-multilingual"
DISTILL_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill/1"
AGGREGATE_SCHEMA = "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-aggregate/1"
EXPECTED_TEACHER_BYTES = 1197129
CONTROLLED = {"rounds": 5, "samples_per_round": 200, "warmup_per_object": 20, "shuffle_seed": 20270102, "batch_size": 1, "head_only": True}
REQUIRED_CONTROLLED_TEACHERS = ["consistency_seed227", "consistency_seed228", "retry3_seed213"]
OBJECT_ORDER = ["student_seed233", "student_seed234", "student_seed235", "student_seed236", "teacher_top6"] + REQUIRED_CONTROLLED_TEACHERS
TASKS = {
    "hvb-asr-calibrated-small-gpuhub-a-20270101": {"resource": "gpuhub-a", "seed": 235, "corrupt_seed": 701},
    "hvb-asr-calibrated-small-gpuhub-b-20270101": {"resource": "gpuhub-b", "seed": 236, "corrupt_seed": 702},
}
EXTRA_STUDENTS = [
    {"name": "student_seed233", "seed": 233, "corrupt_seed": 701, "artifact": PREV_ARTIFACT, "run_dir": "hvb-asr-calibrated-small-gpuhub-a-20270101"},
    {"name": "student_seed234", "seed": 234, "corrupt_seed": 702, "artifact": PREV_ARTIFACT, "run_dir": "hvb-asr-calibrated-small-gpuhub-b-20270101"},
]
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

def rel_posix(path):
    try:
        return pathlib.Path(path).resolve().relative_to(ROOT).as_posix()
    except Exception:
        return str(path)

def build_teacher_manifest():
    members = []
    for t in TEACHERS:
        name = t["name"]
        d = ROOT / "artifacts" / t["artifact"] / t["run_dir"]
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError("missing teacher artifact files for " + name)
        payload = json.loads(rj.read_text(encoding="utf-8"))
        payload_seed = payload.get("seed", -1)
        if int(payload_seed) != int(t["seed"]):
            raise RuntimeError("teacher seed mismatch for %s: result.json=%s" % (name, payload_seed))
        actual_bytes = cp.stat().st_size
        if actual_bytes != EXPECTED_TEACHER_BYTES:
            raise RuntimeError("teacher checkpoint bytes mismatch for %s: %d != %d" % (name, actual_bytes, EXPECTED_TEACHER_BYTES))
        actual_sha = sha256_file(cp)
        published_sha = payload.get("checkpoint_sha256")
        if published_sha is not None and published_sha != actual_sha:
            raise RuntimeError("teacher checkpoint SHA mismatch vs result.json for %s: %s != %s" % (name, actual_sha, published_sha))
        members.append({
            "name": t["name"], "seed": int(t["seed"]), "family": t["family"],
            "checkpoint_sha256": actual_sha, "bytes": actual_bytes,
            "schema": payload.get("schema"),
            "source_artifact": t["artifact"], "source_run": t["run_dir"],
            "checkpoint_path": "checkpoints/" + t["artifact"] + "/" + t["run_dir"] + "/result.pt",
            "result_json_path": "checkpoints/" + t["artifact"] + "/" + t["run_dir"] + "/result.json",
            "source_result_json_sha256": sha256_file(rj),
        })
    return {
        "schema": "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-teacher-manifest/1",
        "aggregation": "average_probabilities",
        "teacher_count": len(members), "members": members,
    }

def build_extra_students_manifest():
    members = []
    for e in EXTRA_STUDENTS:
        name = e["name"]
        d = ROOT / "artifacts" / e["artifact"] / e["run_dir"]
        rj, cp = d / "result.json", d / "result.pt"
        if not rj.exists() or not cp.exists():
            raise RuntimeError("missing extra student artifact files for %s: %s" % (name, d))
        payload = json.loads(rj.read_text(encoding="utf-8"))
        if payload.get("schema") != DISTILL_SCHEMA:
            raise RuntimeError("extra student schema mismatch for %s: %s" % (name, payload.get("schema")))
        if int(payload.get("seed", -1)) != int(e["seed"]):
            raise RuntimeError("extra student seed mismatch for %s: %s" % (name, payload.get("seed")))
        if int(payload.get("corrupt_seed", -1)) != int(e["corrupt_seed"]):
            raise RuntimeError("extra student corrupt_seed mismatch for %s: %s" % (name, payload.get("corrupt_seed")))
        if int(payload.get("hidden_units", -1)) != 192:
            raise RuntimeError("extra student hidden_units mismatch for %s: %s" % (name, payload.get("hidden_units")))
        if payload.get("student", {}).get("eval_mode_before_metrics") is not True:
            raise RuntimeError("extra student was not in eval mode before metrics: " + name)
        cp_bytes = cp.stat().st_size
        cp_sha = sha256_file(cp)
        if payload.get("checkpoint_sha256") != cp_sha or payload.get("student", {}).get("checkpoint_sha256") != cp_sha:
            raise RuntimeError("extra student checkpoint SHA mismatch for " + name)
        if int(payload.get("checkpoint_bytes", -1)) != cp_bytes:
            raise RuntimeError("extra student checkpoint bytes mismatch for " + name)
        members.append({
            "name": e["name"], "seed": int(e["seed"]), "corrupt_seed": int(e["corrupt_seed"]),
            "source_artifact": e["artifact"], "source_run": e["run_dir"],
            "checkpoint_sha256": cp_sha, "bytes": cp_bytes,
            "checkpoint_path": "extra_students/" + e["name"] + "/result.pt",
            "source_result_json_sha256": sha256_file(rj),
            "local_checkpoint": rel_posix(cp), "local_result_json": rel_posix(rj),
        })
    return {
        "schema": "hyperreactor.slue-hvb.asr-calibrated-ensemble-distill-extra-students/1",
        "members": members,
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
    return {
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

def local_preflight(manifest, reference, extra_manifest):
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
    for meta in extra_manifest["members"]:
        local = ROOT / meta["local_checkpoint"]
        if not local.exists():
            missing.append(str(local))
    if missing:
        raise RuntimeError("local preflight missing: " + ", ".join(missing[:10]))
    log(f"local preflight ok: rows={len(rows)} train=500 validation=240 unique_wavs={len(rels)} models={len(MODEL_REQUIRED)} teachers={len(manifest['members'])} extra_students={len(extra_manifest['members'])} reference_seeds={list(reference['ensemble_eval_top6_average_probabilities']['seeds'].keys())}")
    return rows, rels

def task_obj(tid, m):
    return {
        "id": tid,
        "purpose": "SLUE-HVB calibrated ASR top6 ensemble distillation seeds 235/236 with controlled interleaved latency",
        "priority": 38,
        "state": "queued",
        "required": {"resource_id": m["resource"], "cpu_threads": 8, "ram_gib": 24, "gpu_vram_gib": 8, "gpu_indices": [0], "subscription_concurrency": 0},
        "allocation": None, "queued_at_us": 1, "deadline_us": None, "lease_expires_at_us": None,
        "context": {"resume_ref": f"experiment://slue-hvb-asr-robust-small/{tid}", "owner_label": GROUP, "notes": "CC-BY-4.0 SLUE-HVB; frozen Whisper-small/DistilBERT; top6 teacher average-probability distillation; single 192-hidden head; query/none; overlap abstain; effect-free; controlled interleaved latency"},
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

def verify_local_artifacts(local_dir, m, manifest, extra_manifest):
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
    cl = payload.get("controlled_latency", {})
    proto = cl.get("protocol", {}) if isinstance(cl, dict) else {}
    objects = cl.get("objects", []) if isinstance(cl, dict) else []
    obj_by_name = {o.get("name"): o for o in objects}
    expected_names = [f"student_seed{m['seed']}", "teacher_top6"] + REQUIRED_CONTROLLED_TEACHERS + [e["name"] for e in extra_manifest["members"]]
    round_order = cl.get("round_order", []) if isinstance(cl, dict) else []
    order_names_ok = len(round_order) == CONTROLLED["rounds"] and all(sorted(r.get("order", [])) == sorted(expected_names) for r in round_order)
    objects_order_ok = [o.get("name") for o in objects] == expected_names
    per_round_ok = bool(order_names_ok and objects_order_ok)
    if per_round_ok:
        for o in objects:
            pr = o.get("per_round", [])
            if len(pr) != CONTROLLED["rounds"]:
                per_round_ok = False
                break
            for rr in pr:
                rnd = rr.get("round")
                pos = rr.get("position")
                ns = rr.get("samples_ns", [])
                if not isinstance(rnd, int) or rnd < 0 or rnd >= len(round_order):
                    per_round_ok = False
                    break
                order = round_order[rnd].get("order", [])
                if not isinstance(pos, int) or pos < 0 or pos >= len(order) or order[pos] != o.get("name"):
                    per_round_ok = False
                    break
                if len(ns) != CONTROLLED["samples_per_round"] or rr.get("samples") != CONTROLLED["samples_per_round"]:
                    per_round_ok = False
                    break
                s = sorted(ns)
                ep50 = s[max(0, math.ceil(0.5 * len(s)) - 1)] / 1e6
                ep95 = s[max(0, math.ceil(0.95 * len(s)) - 1)] / 1e6
                ep99 = s[max(0, math.ceil(0.99 * len(s)) - 1)] / 1e6
                if abs(rr.get("p50_ms", -1) - ep50) > 1e-9 or abs(rr.get("p95_ms", -1) - ep95) > 1e-9 or abs(rr.get("p99_ms", -1) - ep99) > 1e-9:
                    per_round_ok = False
                    break
            if not per_round_ok:
                break
            if o.get("pooled_all_rounds", {}).get("samples_total") != CONTROLLED["rounds"] * CONTROLLED["samples_per_round"]:
                per_round_ok = False
                break
    across_ok = bool(objects)
    if across_ok:
        for o in objects:
            ar = o.get("across_rounds") or {}
            if not all(k in ar and isinstance(ar[k], dict) and all(x in ar[k] for x in ("median", "min", "max")) for k in ("p50_ms", "p95_ms", "p99_ms")):
                across_ok = False
                break
            pa = o.get("pooled_all_rounds") or {}
            if pa.get("samples_total") != CONTROLLED["rounds"] * CONTROLLED["samples_per_round"] or not all(k in pa for k in ("p50_ms", "p95_ms", "p99_ms")):
                across_ok = False
                break
    extra_sources = cl.get("extra_student_sources", []) if isinstance(cl, dict) else []
    extra_sources_expected = [{"name": e["name"], "seed": e["seed"], "checkpoint_sha256": e["checkpoint_sha256"]} for e in extra_manifest["members"]]
    extra_sources_actual = [{"name": x.get("name"), "seed": x.get("seed"), "checkpoint_sha256": x.get("checkpoint_sha256")} for x in extra_sources]
    extra_objects_ok = all(obj_by_name.get(e["name"], {}).get("kind") == "extra_student" and obj_by_name.get(e["name"], {}).get("checkpoint_sha256") == e["checkpoint_sha256"] for e in extra_manifest["members"])
    teacher_objects_ok = all(
        obj_by_name.get(name, {}).get("kind") == "teacher_single"
        and obj_by_name.get(name, {}).get("seed") == next(x["seed"] for x in manifest["members"] if x["name"] == name)
        and obj_by_name.get(name, {}).get("checkpoint_sha256") == next(x["checkpoint_sha256"] for x in manifest["members"] if x["name"] == name)
        for name in REQUIRED_CONTROLLED_TEACHERS
    )
    top6 = obj_by_name.get("teacher_top6", {})
    singles_ok = all(obj_by_name.get(name, {}).get("includes_aggregation") is False and obj_by_name.get(name, {}).get("head_count") == 1 and obj_by_name.get(name, {}).get("batch_size") == 1 and obj_by_name.get(name, {}).get("head_only") is True for name in expected_names if name != "teacher_top6")
    checks.update({
        "controlled_latency_present": bool(objects) and bool(round_order),
        "controlled_protocol": proto.get("rounds") == CONTROLLED["rounds"] and proto.get("samples_per_round") == CONTROLLED["samples_per_round"] and proto.get("warmup_per_object") == CONTROLLED["warmup_per_object"] and proto.get("total_samples_per_object") == CONTROLLED["rounds"] * CONTROLLED["samples_per_round"] and proto.get("batch_size") == CONTROLLED["batch_size"] and proto.get("head_only") is True and proto.get("interleaved_rounds") is True and proto.get("shuffle_seed") == CONTROLLED["shuffle_seed"],
        "controlled_gpu_recorded": isinstance(proto.get("gpu_name"), str) and len(proto.get("gpu_name") or "") > 0 and proto.get("device") == "cuda:0",
        "controlled_object_names_ordered": objects_order_ok,
        "controlled_round_orders_permutations": order_names_ok,
        "controlled_per_round_samples_positions_and_stats": per_round_ok,
        "controlled_across_and_pooled_stats_present": across_ok,
        "controlled_top6_aggregation_6heads": top6.get("includes_aggregation") is True and top6.get("head_count") == 6 and top6.get("includes_softmax") is True and top6.get("batch_size") == 1 and top6.get("head_only") is True,
        "controlled_single_objects_batch1_head_only_no_aggregation": bool(singles_ok),
        "controlled_extra_sources_match_manifest": extra_sources_actual == extra_sources_expected and bool(extra_objects_ok),
        "controlled_teacher_single_identities_match_manifest": bool(teacher_objects_ok),
        "controlled_student_identity": obj_by_name.get(f"student_seed{m['seed']}", {}).get("kind") == "student" and obj_by_name.get(f"student_seed{m['seed']}", {}).get("seed") == m["seed"] and obj_by_name.get(f"student_seed{m['seed']}", {}).get("checkpoint_sha256") == pt_sha,
        "controlled_all_eval_mode": all(o.get("eval_mode") is True for o in objects) if objects else False,
    })
    controlled_checks = {k: v for k, v in checks.items() if k.startswith("controlled_")}
    return {
        "result_verified": all(checks.values()),
        "controlled_latency_verified": bool(controlled_checks) and all(controlled_checks.values()),
        "verification_checks": checks,
        "result_schema": payload.get("schema"), "result_seed": payload.get("seed"), "result_corrupt_seed": payload.get("corrupt_seed"),
        "checkpoint_sha256": pt_sha, "checkpoint_bytes": cp.stat().st_size,
        "result_json_sha256": sha256_file(rj),
        "student_eval_mode_before_metrics": payload.get("student", {}).get("eval_mode_before_metrics"),
        "teacher_eval_mode": payload.get("teacher_definition", {}).get("all_eval_mode"),
        "artifact": rel_posix(rj),
    }

def run(item, manifest, rels, extra_manifest):
    tid, m = item
    v = CFG[m["resource"]]
    remote = BASE + "/" + tid
    c = connect(v)
    try:
        c.exec_command("rm -rf " + remote + " && mkdir -p " + remote + "/scripts " + remote + "/data/hvb_samples " + remote + "/models/whisper-small " + remote + "/models/distilbert-multilingual " + remote + "/checkpoints " + remote + "/extra_students " + remote + "/out")[1].read()
        s = c.open_sftp()
        put_file(s, LOCAL_SCRIPT, remote + "/scripts/" + LOCAL_SCRIPT.name)
        put_file(s, LOCAL_JSON, remote + "/data/hvb_dialogue_samples.jsonl")
        put_file(s, ARTIFACT_ROOT / "teacher_manifest.json", remote + "/data/teacher_manifest.json")
        put_file(s, ARTIFACT_ROOT / "published_reference.json", remote + "/data/published_reference.json")
        put_file(s, ARTIFACT_ROOT / "extra_students_manifest.json", remote + "/data/extra_students_manifest.json")
        log("[" + tid + "] uploaded script/json/manifests")
        for rel in rels:
            pure = pathlib.PurePosixPath(rel)
            local = LOCAL_AUDIO / pathlib.Path(*pure.parts[1:])
            put_file(s, local, remote + "/data/hvb_samples/" + pathlib.PurePosixPath(*pure.parts[1:]).as_posix())
        log("[" + tid + "] uploaded " + str(len(rels)) + " wavs")
        for local_root, remote_sub in [(LOCAL_W, "models/whisper-small"), (LOCAL_T, "models/distilbert-multilingual")]:
            files = sorted(p for p in local_root.rglob("*") if p.is_file())
            for p in files:
                put_file(s, p, remote + "/" + remote_sub + "/" + p.relative_to(local_root).as_posix())
            log("[" + tid + "] uploaded " + str(len(files)) + " files for " + remote_sub)
        for meta in manifest["members"]:
            local_dir = ROOT / "artifacts" / meta["source_artifact"] / meta["source_run"]
            put_file(s, local_dir / "result.pt", remote + "/" + meta["checkpoint_path"])
            put_file(s, local_dir / "result.json", remote + "/" + meta["result_json_path"])
        log("[" + tid + "] uploaded " + str(len(manifest["members"])) + " teacher checkpoints + result.json")
        for meta in extra_manifest["members"]:
            put_file(s, ROOT / meta["local_checkpoint"], remote + "/" + meta["checkpoint_path"])
        log("[" + tid + "] uploaded " + str(len(extra_manifest["members"])) + " extra student checkpoints")
        required = ["scripts/" + LOCAL_SCRIPT.name, "data/hvb_dialogue_samples.jsonl", "data/teacher_manifest.json", "data/published_reference.json", "data/extra_students_manifest.json"] + MODEL_REQUIRED
        for meta in manifest["members"]:
            required.append(meta["checkpoint_path"])
        for meta in extra_manifest["members"]:
            required.append(meta["checkpoint_path"])
        missing_remote = []
        for rel in required:
            try:
                s.stat(remote + "/" + rel)
            except IOError:
                missing_remote.append(rel)
        if missing_remote:
            raise RuntimeError("preflight missing remote files: " + ",".join(missing_remote[:10]))
        wav_cmd = "find " + remote + "/data/hvb_samples -type f -name '*.wav' | wc -l"
        _, wout, _ = c.exec_command(wav_cmd)
        wav_count = int(wout.read().decode("utf-8", "replace").strip() or "0")
        if wav_count != len(rels):
            raise RuntimeError("preflight wav count mismatch: remote=%d expected=%d" % (wav_count, len(rels)))
        sha_rel = ["data/hvb_dialogue_samples.jsonl"] + [meta["checkpoint_path"] for meta in manifest["members"]] + [meta["checkpoint_path"] for meta in extra_manifest["members"]]
        sha_cmd = "cd " + remote + " && sha256sum " + " ".join(sha_rel)
        _, shouted, _ = c.exec_command(sha_cmd)
        sha_text = shouted.read().decode("utf-8", "replace")
        sha_rc = shouted.channel.recv_exit_status()
        if sha_rc != 0:
            raise RuntimeError("remote sha256sum preflight failed rc=%d" % sha_rc)
        remote_sha = {}
        for line in sha_text.splitlines():
            parts = line.strip().split(None, 1)
            if len(parts) == 2:
                remote_sha[parts[1].lstrip("*")] = parts[0]
        expected_remote = {"data/hvb_dialogue_samples.jsonl": sha256_file(LOCAL_JSON)}
        for meta in manifest["members"]:
            expected_remote[meta["checkpoint_path"]] = meta["checkpoint_sha256"]
        for meta in extra_manifest["members"]:
            expected_remote[meta["checkpoint_path"]] = meta["checkpoint_sha256"]
        sha_mismatch = [rel for rel, exp in expected_remote.items() if remote_sha.get(rel) != exp]
        if sha_mismatch:
            raise RuntimeError("remote sha256 preflight mismatch: " + ",".join(sha_mismatch[:10]))
        s.close()
        log("[" + tid + "] remote preflight ok: " + str(len(required)) + " required files, " + str(wav_count) + " wavs, sha256 verified jsonl+" + str(len(manifest["members"])) + " teachers+" + str(len(extra_manifest["members"])) + " extra students")
        extra_arg = ",".join(meta["name"] + "=" + meta["checkpoint_path"] for meta in extra_manifest["members"])
        cmd = ("cd " + remote + " && export HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 OMP_NUM_THREADS=8 MKL_NUM_THREADS=8 && CUDA_VISIBLE_DEVICES=0 python3 scripts/" + LOCAL_SCRIPT.name +
               " --audio-model models/whisper-small --text-model models/distilbert-multilingual --audio-root data --jsonl data/hvb_dialogue_samples.jsonl --teachers-manifest data/teacher_manifest.json --published-reference data/published_reference.json --device cuda:0" +
               " --seed " + str(m["seed"]) + " --corrupt-seed " + str(m["corrupt_seed"]) +
               " --epochs 35 --batch 32 --decode-batch 8 --text-batch 128 --variants 3 --hidden 192 --dropout 0.10 --lr 0.002 --weight-decay 0.02 --query-weight 1.25 --label-smoothing 0.02 --corrupt-loss-weight 0.65 --kd-weight 1.0 --consistency-weight 0.25 --out out/result.json" +
               " --extra-student-checkpoints \"" + extra_arg + "\" --controlled-rounds 5 --controlled-samples 200 --controlled-warmup 20 --controlled-shuffle-seed 20270102")
        log("[" + tid + "] starting train+eval+controlled_latency on " + m["resource"] + " seed=" + str(m["seed"]) + " corrupt_seed=" + str(m["corrupt_seed"]))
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
            verify_cmd = ("cd " + remote + " && python3 -c \"import torch; d=torch.load('out/result.pt', map_location='cpu', weights_only=True); "
                          "print(d['schema'], d['classes'], int(d['seed']), int(d['hidden_units']), sorted(d['state_dict'].keys()), int(sum(v.numel() for v in d['state_dict'].values())))\"")
            _, vo, ve = c.exec_command(verify_cmd)
            remote_pt_check = vo.read().decode("utf-8", "replace") + ve.read().decode("utf-8", "replace")
            remote_pt_load_weights_only_ok = vo.channel.recv_exit_status() == 0
        diag = c.exec_command("find " + remote + "/out -maxdepth 1 -type f -ls 2>/dev/null; ls -la " + remote + "/out 2>/dev/null")[1].read().decode("utf-8", "replace")
        result = {
            "task_id": tid, "resource": m["resource"], "seed": m["seed"], "corrupt_seed": m["corrupt_seed"],
            "returncode": code, "stdout_tail": stdout[-5000:], "stderr_tail": stderr[-3000:],
            "remote_diag": diag, "missing_result": missing_result, "missing_pt": missing_pt,
            "remote_pt_load_weights_only_ok": remote_pt_load_weights_only_ok, "remote_pt_check": (remote_pt_check or "").strip(),
            "artifact": rel_posix(local_dir / "result.json"),
        }
        if not missing_result and not missing_pt:
            result.update(verify_local_artifacts(local_dir, m, manifest, extra_manifest))
            if remote_pt_load_weights_only_ok is not True:
                result["result_verified"] = False
        result["result_json_sha256"] = sha256_file(local_dir / "result.json") if not missing_result else None
        log("[" + tid + "] finished returncode=" + str(code) + " missing_result=" + str(missing_result) + " missing_pt=" + str(missing_pt) + " result_verified=" + str(result.get("result_verified")) + " controlled_latency_verified=" + str(result.get("controlled_latency_verified")) + " checkpoint_sha256=" + str(result.get("checkpoint_sha256")))
        return result
    finally:
        try:
            c.exec_command("rm -rf " + remote + "; rmdir " + BASE + " 2>/dev/null || true")[1].read()
        except Exception:
            pass
        try:
            c.close()
        except Exception:
            pass

def claim_run(tid, m, manifest, rels, extra_manifest, store):
    while True:
        try:
            token = store.claim_next(OWNER, GROUP, task_id=tid, lease_us=8 * 60 * 60 * 1_000_000)["fence_token"]
            break
        except Exception as exc:
            if "capacity is occupied" not in str(exc):
                raise
            log("[" + tid + "] capacity is occupied; sleeping 15s before retry")
            time.sleep(15)
    log("[" + tid + "] claimed lease owner=" + OWNER + " resource=" + m["resource"] + " seed=" + str(m["seed"]) + " corrupt_seed=" + str(m["corrupt_seed"]))
    try:
        result = run((tid, m), manifest, rels, extra_manifest)
        ok = result["returncode"] == 0 and not result["missing_result"] and not result["missing_pt"] and result.get("result_verified") is True and result.get("controlled_latency_verified") is True
        store.release(tid, OWNER, token, outcome="done" if ok else "failed", detail="returncode=%d; missing_result=%s; missing_pt=%s; verified=%s; controlled_verified=%s; seed=%d; corrupt_seed=%d" % (result["returncode"], result["missing_result"], result["missing_pt"], result.get("result_verified"), result.get("controlled_latency_verified"), m["seed"], m["corrupt_seed"]))
        result["queue_outcome"] = "done" if ok else "failed"
        log("[" + tid + "] released lease outcome=" + result["queue_outcome"])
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

def compact_controlled_latency(cl):
    return {
        "protocol": cl.get("protocol"),
        "round_order": cl.get("round_order"),
        "extra_student_sources": cl.get("extra_student_sources"),
        "objects": [{
            "name": o.get("name"), "kind": o.get("kind"), "seed": o.get("seed"), "family": o.get("family"),
            "checkpoint_sha256": o.get("checkpoint_sha256"), "checkpoint_bytes": o.get("checkpoint_bytes"), "parameter_count": o.get("parameter_count"),
            "head_count": o.get("head_count"), "includes_aggregation": o.get("includes_aggregation"), "includes_softmax": o.get("includes_softmax"),
            "aggregation": o.get("aggregation"), "operation": o.get("operation"),
            "batch_size": o.get("batch_size"), "head_only": o.get("head_only"), "eval_mode": o.get("eval_mode"),
            "per_round": [{k: rr.get(k) for k in ("round", "position", "samples", "p50_ms", "p95_ms", "p99_ms", "mean_ms", "min_ms", "max_ms")} for rr in o.get("per_round", [])],
            "across_rounds": o.get("across_rounds"), "pooled_all_rounds": o.get("pooled_all_rounds"),
        } for o in cl.get("objects", [])],
    }

def enrich_run(r):
    enriched = dict(r)
    p = ROOT / r.get("artifact", "") if r.get("artifact") else pathlib.Path("")
    if not p.is_absolute():
        p = ROOT / p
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
                "controlled_latency": compact_controlled_latency(payload.get("controlled_latency", {})),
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

def _median(values):
    s = sorted(values)
    n = len(s)
    if not n:
        return None
    if n % 2:
        return s[n // 2]
    return (s[n // 2 - 1] + s[n // 2]) / 2.0

def _mean(values):
    vals = [float(v) for v in values if v is not None]
    return sum(vals) / len(vals) if vals else None

def _stat_summary(values):
    vals = [float(v) for v in values if v is not None]
    if not vals:
        return None
    out = {"mean": _mean(vals), "min": min(vals), "max": max(vals), "n": len(vals)}
    if len(vals) > 1:
        out["stdev_sample"] = statistics.stdev(vals)
    return out

def _row_metric_summary(rows):
    return {
        "clean_accuracy": _stat_summary([r["clean_accuracy"] for r in rows]),
        "clean_macro_f1": _stat_summary([r["clean_macro_f1"] for r in rows]),
        "corrupt_accuracy": _stat_summary([r["corrupt_accuracy"] for r in rows]),
        "corrupt_macro_f1": _stat_summary([r["corrupt_macro_f1"] for r in rows]),
        "clean_selective_0.70_accuracy": _stat_summary([r["selective_0.70"]["clean"]["accuracy"] for r in rows if r["selective_0.70"]["clean"]["accuracy"] is not None]),
        "clean_selective_0.70_coverage": _stat_summary([r["selective_0.70"]["clean"]["coverage"] for r in rows if r["selective_0.70"]["clean"]["coverage"] is not None]),
        "corrupt_selective_0.70_accuracy": _stat_summary([r["selective_0.70"]["corrupt"]["accuracy"] for r in rows if r["selective_0.70"]["corrupt"]["accuracy"] is not None]),
        "corrupt_selective_0.70_coverage": _stat_summary([r["selective_0.70"]["corrupt"]["coverage"] for r in rows if r["selective_0.70"]["corrupt"]["coverage"] is not None]),
        "clean_non_overlap_accuracy": _stat_summary([r["clean_non_overlap_accuracy"] for r in rows if r.get("clean_non_overlap_accuracy") is not None]),
        "corrupt_non_overlap_accuracy": _stat_summary([r["corrupt_non_overlap_accuracy"] for r in rows if r.get("corrupt_non_overlap_accuracy") is not None]),
    }

def result_specs():
    return [
        {"seed": 233, "corrupt_seed": 701, "source": "existing_wave_233_234", "path": ROOT / "artifacts" / PREV_ARTIFACT / "hvb-asr-calibrated-small-gpuhub-a-20270101" / "result.json"},
        {"seed": 234, "corrupt_seed": 702, "source": "existing_wave_233_234", "path": ROOT / "artifacts" / PREV_ARTIFACT / "hvb-asr-calibrated-small-gpuhub-b-20270101" / "result.json"},
        {"seed": 235, "corrupt_seed": 701, "source": "new_wave_235_236", "path": ARTIFACT_ROOT / "hvb-asr-calibrated-small-gpuhub-a-20270101" / "result.json"},
        {"seed": 236, "corrupt_seed": 702, "source": "new_wave_235_236", "path": ARTIFACT_ROOT / "hvb-asr-calibrated-small-gpuhub-b-20270101" / "result.json"},
    ]

def metric_row_from_result(payload, spec, path):
    m = payload["metrics"]
    clean, corrupt = m["clean"], m["corrupt"]
    return {
        "seed": int(payload["seed"]), "corrupt_seed": int(payload["corrupt_seed"]), "source": spec["source"],
        "result_json": rel_posix(path), "result_json_sha256": sha256_file(path),
        "checkpoint_sha256": payload["checkpoint_sha256"], "checkpoint_bytes": int(payload["checkpoint_bytes"]),
        "hidden_units": int(payload["hidden_units"]), "dropout": float(payload["student"]["dropout"]),
        "clean_accuracy": clean["accuracy"], "clean_macro_f1": clean["macro_f1"],
        "corrupt_accuracy": corrupt["accuracy"], "corrupt_macro_f1": corrupt["macro_f1"],
        "clean_non_overlap_accuracy": clean["non_overlap_accuracy"], "corrupt_non_overlap_accuracy": corrupt["non_overlap_accuracy"],
        "selective_0.70": {"clean": clean["selective"]["0.70"], "corrupt": corrupt["selective"]["0.70"]},
        "single_shot_latency_head_only_ms": {"p50": m.get("p50_ms_head_only"), "p95": m.get("p95_ms_head_only"), "p99": m.get("p99_ms_head_only")},
        "eval_mode_before_metrics": payload.get("student", {}).get("eval_mode_before_metrics"),
    }

def build_four_seed_comparison():
    rows, payloads, errors = [], {}, []
    for spec in result_specs():
        path = spec["path"]
        if not path.exists():
            errors.append("missing result.json: " + str(path))
            continue
        payload = json.loads(path.read_text(encoding="utf-8"))
        if int(payload.get("seed", -1)) != spec["seed"] or int(payload.get("corrupt_seed", -1)) != spec["corrupt_seed"]:
            errors.append("seed/corrupt_seed mismatch: " + str(path))
            continue
        rows.append(metric_row_from_result(payload, spec, path))
        payloads[spec["seed"]] = {"payload": payload, "spec": spec, "path": path}
    return {"seeds": [233, 234, 235, 236], "rows": rows, "summary": _row_metric_summary(rows), "errors": errors}, payloads

def build_teacher_top6_comparison(payloads, student_rows):
    rows = []
    for seed in (233, 234, 235, 236):
        if seed not in payloads:
            continue
        p = payloads[seed]["payload"]
        t = p["teacher_top6_metrics"]
        rows.append({
            "seed": seed, "corrupt_seed": payloads[seed]["spec"]["corrupt_seed"], "source": payloads[seed]["spec"]["source"],
            "clean_accuracy": t["clean_accuracy"], "clean_macro_f1": t["clean_macro_f1"],
            "corrupt_accuracy": t["corrupt_accuracy"], "corrupt_macro_f1": t["corrupt_macro_f1"],
            "clean_non_overlap_accuracy": t["clean"]["non_overlap_accuracy"], "corrupt_non_overlap_accuracy": t["corrupt"]["non_overlap_accuracy"],
            "selective_0.70": {"clean": t["clean"]["selective"]["0.70"], "corrupt": t["corrupt"]["selective"]["0.70"]},
            "single_shot_latency_head_only_ms": {"p50": t.get("p50_ms_head_only"), "p95": t.get("p95_ms_head_only"), "p99": t.get("p99_ms_head_only")},
            "aggregation": t.get("aggregation"), "head_count": t.get("head_count"),
            "member_names": t.get("member_names"), "total_checkpoint_bytes": t.get("total_checkpoint_bytes"),
        })
    by_corrupt = {}
    for r in rows:
        k = str(r["corrupt_seed"])
        if k not in by_corrupt:
            by_corrupt[k] = {
                "corrupt_seed": r["corrupt_seed"], "seeds_reporting": [r["seed"]],
                "clean_accuracy": r["clean_accuracy"], "clean_macro_f1": r["clean_macro_f1"],
                "corrupt_accuracy": r["corrupt_accuracy"], "corrupt_macro_f1": r["corrupt_macro_f1"],
                "selective_0.70": r["selective_0.70"],
            }
        else:
            by_corrupt[k]["seeds_reporting"].append(r["seed"])
    student_by_seed = {r["seed"]: r for r in student_rows}
    deltas = []
    for r in rows:
        s = student_by_seed.get(r["seed"])
        if s is None:
            continue
        deltas.append({
            "seed": r["seed"], "corrupt_seed": r["corrupt_seed"],
            "clean_accuracy_delta": s["clean_accuracy"] - r["clean_accuracy"],
            "clean_macro_f1_delta": s["clean_macro_f1"] - r["clean_macro_f1"],
            "corrupt_accuracy_delta": s["corrupt_accuracy"] - r["corrupt_accuracy"],
            "corrupt_macro_f1_delta": s["corrupt_macro_f1"] - r["corrupt_macro_f1"],
            "clean_selective_0.70_accuracy_delta": s["selective_0.70"]["clean"]["accuracy"] - r["selective_0.70"]["clean"]["accuracy"],
            "corrupt_selective_0.70_accuracy_delta": s["selective_0.70"]["corrupt"]["accuracy"] - r["selective_0.70"]["corrupt"]["accuracy"],
        })
    return {"note": "teacher_top6 rows for seeds 233/234 read from existing result.json; rows for 235/236 from the new runs; same corrupt_seed rows share identical features and teacher top6 evaluation", "rows": rows, "by_corrupt_seed": by_corrupt, "summary": _row_metric_summary(rows), "student_minus_teacher_same_run": deltas}

def _object_metrics(o):
    ar = o["across_rounds"]
    pa = o["pooled_all_rounds"]
    return {
        "kind": o.get("kind"), "head_count": o.get("head_count"), "includes_aggregation": o.get("includes_aggregation"),
        "includes_softmax": o.get("includes_softmax"), "aggregation": o.get("aggregation"), "operation": o.get("operation"),
        "batch_size": o.get("batch_size"), "head_only": o.get("head_only"), "eval_mode": o.get("eval_mode"),
        "median_round_p50_ms": ar["p50_ms"]["median"], "median_round_p95_ms": ar["p95_ms"]["median"], "median_round_p99_ms": ar["p99_ms"]["median"],
        "min_round_p50_ms": ar["p50_ms"]["min"], "max_round_p50_ms": ar["p50_ms"]["max"],
        "min_round_p95_ms": ar["p95_ms"]["min"], "max_round_p95_ms": ar["p95_ms"]["max"],
        "min_round_p99_ms": ar["p99_ms"]["min"], "max_round_p99_ms": ar["p99_ms"]["max"],
        "pooled_p50_ms": pa["p50_ms"], "pooled_p95_ms": pa["p95_ms"], "pooled_p99_ms": pa["p99_ms"],
        "pooled_min_ms": pa.get("min_ms"), "pooled_max_ms": pa.get("max_ms"), "pooled_mean_ms": pa.get("mean_ms"),
        "pooled_samples_total": pa.get("samples_total"),
    }

def build_controlled_summary():
    per_run = []
    objects_by_name = {}
    errors = []
    for tid, m in TASKS.items():
        path = ARTIFACT_ROOT / tid / "result.json"
        if not path.exists():
            errors.append("missing new result.json for controlled latency: " + str(path))
            continue
        payload = json.loads(path.read_text(encoding="utf-8"))
        cl = payload.get("controlled_latency", {})
        if not cl or not cl.get("objects"):
            errors.append("missing controlled_latency in " + str(path))
            continue
        run_entry = {
            "task_id": tid, "resource": m["resource"], "seed": m["seed"], "corrupt_seed": m["corrupt_seed"],
            "gpu_name": cl.get("protocol", {}).get("gpu_name"), "device": cl.get("protocol", {}).get("device"),
            "protocol": cl.get("protocol"),
            "round_order": [{"round": r.get("round"), "order": r.get("order")} for r in cl.get("round_order", [])],
            "extra_student_sources": cl.get("extra_student_sources"), "objects": [],
        }
        for o in cl.get("objects", []):
            om = _object_metrics(o)
            om["name"] = o.get("name")
            om["seed"] = o.get("seed")
            om["checkpoint_sha256"] = o.get("checkpoint_sha256")
            om["per_round"] = [{k: rr.get(k) for k in ("round", "position", "samples", "p50_ms", "p95_ms", "p99_ms", "mean_ms", "min_ms", "max_ms")} for rr in o.get("per_round", [])]
            run_entry["objects"].append(om)
            base_entry = {
                "run_task_id": tid, "run_resource": m["resource"], "run_seed": m["seed"], "corrupt_seed": m["corrupt_seed"],
                "gpu_name": cl.get("protocol", {}).get("gpu_name"),
            }
            for k in ("kind", "head_count", "includes_aggregation", "includes_softmax", "aggregation", "operation", "batch_size", "head_only", "eval_mode",
                      "median_round_p50_ms", "median_round_p95_ms", "median_round_p99_ms",
                      "min_round_p50_ms", "max_round_p50_ms", "min_round_p95_ms", "max_round_p95_ms", "min_round_p99_ms", "max_round_p99_ms",
                      "pooled_p50_ms", "pooled_p95_ms", "pooled_p99_ms", "pooled_min_ms", "pooled_max_ms", "pooled_mean_ms", "pooled_samples_total"):
                base_entry[k] = om[k]
            objects_by_name.setdefault(o.get("name"), []).append(base_entry)
        per_run.append(run_entry)
    table = []
    for name in OBJECT_ORDER:
        entries = objects_by_name.get(name, [])
        if not entries:
            table.append({"name": name, "missing": True, "runs": []})
            continue
        combined = {}
        for metric in ("median_round_p50_ms", "median_round_p95_ms", "median_round_p99_ms", "pooled_p50_ms", "pooled_p95_ms", "pooled_p99_ms"):
            vals = [e[metric] for e in entries]
            combined[metric] = {"median": _median(vals), "min": min(vals), "max": max(vals), "n_runs": len(vals)}
        first = entries[0]
        table.append({
            "name": name, "kind": first["kind"], "head_count": first["head_count"], "includes_aggregation": first["includes_aggregation"],
            "includes_softmax": first.get("includes_softmax"), "aggregation": first["aggregation"], "operation": first["operation"],
            "batch_size": 1, "head_only": True, "runs": entries, "combined_across_runs": combined,
        })
    comparison_details = []
    grouped = {}
    for run_entry in per_run:
        objmap = {o["name"]: o for o in run_entry["objects"]}
        students_here = [n for n in objmap if objmap[n].get("kind") in ("student", "extra_student")]
        for sname in sorted(students_here):
            s = objmap[sname]
            for tname in REQUIRED_CONTROLLED_TEACHERS:
                if tname not in objmap:
                    continue
                t = objmap[tname]
                s_round = {rr["round"]: rr for rr in s["per_round"]}
                t_round = {rr["round"]: rr for rr in t["per_round"]}
                common_rounds = sorted(set(s_round) & set(t_round))
                per_rd = {}
                for metric in ("p50_ms", "p95_ms", "p99_ms"):
                    deltas = [s_round[r][metric] - t_round[r][metric] for r in common_rounds]
                    per_rd[metric] = {"deltas_ms": deltas, "median_delta_ms": _median(deltas), "min_delta_ms": min(deltas), "max_delta_ms": max(deltas), "rounds_student_slower": sum(1 for d in deltas if d > 0), "rounds_total": len(deltas)}
                detail = {
                    "run_task_id": run_entry["task_id"], "run_resource": run_entry["resource"], "run_seed": run_entry["seed"],
                    "gpu_name": run_entry["gpu_name"], "student": sname, "teacher": tname,
                    "student_median_round_p50_ms": s["median_round_p50_ms"], "teacher_median_round_p50_ms": t["median_round_p50_ms"],
                    "student_median_round_p95_ms": s["median_round_p95_ms"], "teacher_median_round_p95_ms": t["median_round_p95_ms"],
                    "student_median_round_p99_ms": s["median_round_p99_ms"], "teacher_median_round_p99_ms": t["median_round_p99_ms"],
                    "median_round_p50_delta_ms": s["median_round_p50_ms"] - t["median_round_p50_ms"],
                    "median_round_p95_delta_ms": s["median_round_p95_ms"] - t["median_round_p95_ms"],
                    "median_round_p99_delta_ms": s["median_round_p99_ms"] - t["median_round_p99_ms"],
                    "pooled_p50_delta_ms": s["pooled_p50_ms"] - t["pooled_p50_ms"],
                    "pooled_p95_delta_ms": s["pooled_p95_ms"] - t["pooled_p95_ms"],
                    "pooled_p99_delta_ms": s["pooled_p99_ms"] - t["pooled_p99_ms"],
                    "per_round_deltas": per_rd,
                }
                comparison_details.append(detail)
                grouped.setdefault((sname, tname), []).append(detail)
    comparisons = []
    for (sname, tname), details in sorted(grouped.items()):
        per_rd_all = {}
        for metric in ("p50_ms", "p95_ms", "p99_ms"):
            all_deltas = []
            for d in details:
                all_deltas.extend(d["per_round_deltas"][metric]["deltas_ms"])
            per_rd_all[metric] = {
                "deltas_ms_all_rounds": all_deltas,
                "median_delta_ms": _median(all_deltas), "min_delta_ms": min(all_deltas), "max_delta_ms": max(all_deltas),
                "rounds_student_slower": sum(1 for x in all_deltas if x > 0), "rounds_total": len(all_deltas),
                "sign_consistent_across_rounds": (min(all_deltas) > 0) or (max(all_deltas) < 0),
            }
        comp = {
            "student": sname, "teacher": tname, "n_runs": len(details),
            "run_task_ids": [d["run_task_id"] for d in details],
            "median_round_p50_delta_ms_across_runs": _median([d["median_round_p50_delta_ms"] for d in details]),
            "median_round_p95_delta_ms_across_runs": _median([d["median_round_p95_delta_ms"] for d in details]),
            "median_round_p99_delta_ms_across_runs": _median([d["median_round_p99_delta_ms"] for d in details]),
            "pooled_p50_delta_ms_across_runs": _median([d["pooled_p50_delta_ms"] for d in details]),
            "pooled_p95_delta_ms_across_runs": _median([d["pooled_p95_delta_ms"] for d in details]),
            "pooled_p99_delta_ms_across_runs": _median([d["pooled_p99_delta_ms"] for d in details]),
            "paired_round_deltas": per_rd_all,
            "per_run": details,
        }
        p95 = per_rd_all["p95_ms"]
        if p95["sign_consistent_across_rounds"] and abs(p95["median_delta_ms"]) > 0.02:
            cls = "reproducible_difference_gt_0.02ms"
        elif abs(p95["median_delta_ms"]) <= 0.02 and not p95["sign_consistent_across_rounds"]:
            cls = "approx_within_round_noise"
        elif abs(p95["median_delta_ms"]) <= 0.02:
            cls = "approx_small_consistent_delta_le_0.02ms"
        else:
            cls = "mixed_round_direction_delta_gt_0.02ms"
        comp["descriptive_classification"] = cls
        comp["classification_rule"] = "post-hoc descriptive: reproducible_difference if paired-round p95 deltas have consistent sign across all rounds and |median| > 0.02 ms; approx* if |median paired-round p95 delta| <= 0.02 ms; else mixed. Not a formal equivalence test."
        comparisons.append(comp)
    return {
        "note": "Each GPU run is a separate process on one GPU with its own 5 shuffled interleaved rounds; per-sample ns timings are stored in each run result.json controlled_latency.objects[].per_round[].samples_ns while aggregate keeps per-round p50/p95/p99 and order.",
        "per_run": per_run,
        "object_table": table,
        "student_vs_same_arch_single_teacher": {
            "same_architecture": "student 192-hidden head and teacher single heads are both LayerNorm(1536)->Linear(1536,192)->GELU->Dropout(0.10)->Linear(192,2) in eval mode; single-head objects measure forward logits only (no softmax/aggregation)",
            "comparisons": comparisons,
            "all_comparison_details": comparison_details,
        },
        "measurement_uncertainty": "single process per GPU run; round-to-round medians can vary with GPU clock/state; two GPUHub runs (gpuhub-a seed235 and gpuhub-b seed236) provide separate-GPU replication for student 233/234 and teacher objects; pooled 1000 samples per object per run are not independent due to clock drift; interpret microsecond differences and the descriptive classification with the reported round-level min/median/max and round order.",
        "errors": errors,
    }

def build_stability_finding(four_seed, teacher_top6):
    s_sum = four_seed["summary"]
    t_sum = teacher_top6["summary"]
    per_seed = []
    trows_by_seed = {r["seed"]: r for r in teacher_top6["rows"]}
    for r in four_seed["rows"]:
        t = trows_by_seed.get(r["seed"])
        if t is None:
            continue
        per_seed.append({
            "seed": r["seed"], "corrupt_seed": r["corrupt_seed"],
            "student_clean_accuracy": r["clean_accuracy"], "teacher_top6_clean_accuracy": t["clean_accuracy"],
            "student_corrupt_accuracy": r["corrupt_accuracy"], "teacher_top6_corrupt_accuracy": t["corrupt_accuracy"],
            "clean_accuracy_delta_vs_same_run_teacher_top6": r["clean_accuracy"] - t["clean_accuracy"],
            "clean_macro_f1_delta_vs_same_run_teacher_top6": r["clean_macro_f1"] - t["clean_macro_f1"],
            "corrupt_accuracy_delta_vs_same_run_teacher_top6": r["corrupt_accuracy"] - t["corrupt_accuracy"],
            "corrupt_macro_f1_delta_vs_same_run_teacher_top6": r["corrupt_macro_f1"] - t["corrupt_macro_f1"],
        })
    mean_deltas = {}
    for k, v in s_sum.items():
        if v and k in t_sum and t_sum[k]:
            mean_deltas[k + "_mean_delta"] = v["mean"] - t_sum[k]["mean"]
    all_clean_close = bool(per_seed) and all(abs(x["clean_accuracy_delta_vs_same_run_teacher_top6"]) <= 0.01 for x in per_seed)
    all_corrupt_close = bool(per_seed) and all(abs(x["corrupt_accuracy_delta_vs_same_run_teacher_top6"]) <= 0.01 for x in per_seed)
    mean_corrupt_gap = abs(mean_deltas.get("corrupt_accuracy_mean_delta", 99.0))
    mean_clean_gap = abs(mean_deltas.get("clean_accuracy_mean_delta", 99.0))
    candidate = all_clean_close and all_corrupt_close and mean_corrupt_gap <= 0.005 and mean_clean_gap <= 0.005
    failed = []
    for x in per_seed:
        if abs(x["clean_accuracy_delta_vs_same_run_teacher_top6"]) > 0.01:
            failed.append("seed%d clean_accuracy gap vs same-run teacher top6 = %.6f > 0.01" % (x["seed"], x["clean_accuracy_delta_vs_same_run_teacher_top6"]))
        if abs(x["corrupt_accuracy_delta_vs_same_run_teacher_top6"]) > 0.01:
            failed.append("seed%d corrupt_accuracy gap vs same-run teacher top6 = %.6f > 0.01" % (x["seed"], x["corrupt_accuracy_delta_vs_same_run_teacher_top6"]))
    if mean_corrupt_gap > 0.005:
        failed.append("4-seed mean corrupt_accuracy gap vs teacher top6 mean = %.6f > 0.005" % mean_deltas.get("corrupt_accuracy_mean_delta"))
    if mean_clean_gap > 0.005:
        failed.append("4-seed mean clean_accuracy gap vs teacher top6 mean = %.6f > 0.005" % mean_deltas.get("clean_accuracy_mean_delta"))
    return {
        "diagnostic_rule": "post-hoc descriptive stability standard (not used for tuning): candidate_standard if every seed clean and corrupt accuracy on its same corrupt seed is within 0.01 of same-run teacher top6 AND 4-seed mean clean and corrupt accuracy gaps vs teacher top6 mean are within 0.005; otherwise mixed_diagnostic.",
        "per_seed_vs_same_run_teacher_top6": per_seed,
        "four_seed_mean_minus_teacher_top6_mean": mean_deltas,
        "four_seed_summary": s_sum,
        "teacher_top6_summary": t_sum,
        "candidate_standard_checks": {"all_clean_within_0.01": all_clean_close, "all_corrupt_within_0.01": all_corrupt_close, "mean_corrupt_gap_le_0.005": mean_corrupt_gap <= 0.005, "mean_clean_gap_le_0.005": mean_clean_gap <= 0.005},
        "failed_conditions": failed,
        "classification": "candidate_standard" if candidate else "mixed_diagnostic",
    }

def build_latency_finding(controlled_summary):
    comps = controlled_summary["student_vs_same_arch_single_teacher"]["comparisons"]
    compact = []
    for c in comps:
        p95 = c["paired_round_deltas"]["p95_ms"]
        compact.append({
            "student": c["student"], "teacher": c["teacher"], "n_runs": c["n_runs"],
            "median_round_p50_delta_ms": c["median_round_p50_delta_ms_across_runs"],
            "median_round_p95_delta_ms": c["median_round_p95_delta_ms_across_runs"],
            "median_round_p99_delta_ms": c["median_round_p99_delta_ms_across_runs"],
            "pooled_p95_delta_ms": c["pooled_p95_delta_ms_across_runs"],
            "paired_round_p95_delta_median_ms": p95["median_delta_ms"],
            "paired_round_p95_delta_min_ms": p95["min_delta_ms"],
            "paired_round_p95_delta_max_ms": p95["max_delta_ms"],
            "paired_round_p95_rounds_student_slower": p95["rounds_student_slower"],
            "paired_round_p95_rounds_total": p95["rounds_total"],
            "descriptive_classification": c["descriptive_classification"],
        })
    return {
        "description": "Controlled interleaved latency comparison of 192-hidden student heads (233/234/235/236) against same-architecture single teacher heads (consistency_seed227/228, retry3_seed213) and teacher_top6, per GPU run and paired-round deltas.",
        "comparisons": compact,
        "measurement_uncertainty": controlled_summary["measurement_uncertainty"],
    }

def main():
    ARTIFACT_ROOT.mkdir(parents=True, exist_ok=True)
    manifest = build_teacher_manifest()
    extra_manifest = build_extra_students_manifest()
    published_reference = build_published_reference()
    rows, rels = local_preflight(manifest, published_reference, extra_manifest)
    (ARTIFACT_ROOT / "teacher_manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    (ARTIFACT_ROOT / "extra_students_manifest.json").write_text(json.dumps(extra_manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    (ARTIFACT_ROOT / "published_reference.json").write_text(json.dumps(published_reference, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log("manifest teachers=" + str(len(manifest["members"])) + " extra_students=" + str(len(extra_manifest["members"])) + " aggregation=" + manifest["aggregation"] + " artifact_root=" + str(ARTIFACT_ROOT))
    store = QueueStore(QUEUE)
    existing = {t["id"]: t for t in store.status()["plan"]["tasks"]}
    for tid, m in TASKS.items():
        if tid not in existing:
            store.enqueue(task_obj(tid, m), OWNER)
        elif existing[tid]["state"] in {"done", "failed", "expired", "cancelled"}:
            store.requeue(tid, OWNER, detail="reused terminal calibrated-small slot for ensemble-distill seed=%d corrupt_seed=%d" % (m["seed"], m["corrupt_seed"]))
    results = []
    with concurrent.futures.ThreadPoolExecutor(2) as ex:
        futs = {ex.submit(claim_run, tid, m, manifest, rels, extra_manifest, store): (tid, m) for tid, m in TASKS.items()}
        for fut, item in futs.items():
            try:
                results.append(fut.result())
            except Exception as exc:
                results.append({"task_id": item[0], "resource": item[1]["resource"], "seed": item[1]["seed"], "corrupt_seed": item[1]["corrupt_seed"], "returncode": -1, "missing_result": True, "missing_pt": True, "result_verified": False, "controlled_latency_verified": False, "error": repr(exc)})
    run_summaries = [enrich_run(r) for r in results]
    four_seed, payloads = build_four_seed_comparison()
    teacher_top6 = build_teacher_top6_comparison(payloads, four_seed["rows"])
    controlled_summary = build_controlled_summary()
    stability_finding = build_stability_finding(four_seed, teacher_top6)
    latency_finding = build_latency_finding(controlled_summary)
    st = store.status()
    our_active = [l for l in st["leases"] if l.get("task_id") in TASKS or l.get("owner") == OWNER]
    queue_leases_clear = len(our_active) == 0 and len(st["leases"]) == 0
    runs_ok = all(r.get("returncode") == 0 and not r.get("missing_result") and not r.get("missing_pt") and r.get("result_verified") is True and r.get("controlled_latency_verified") is True for r in run_summaries)
    overall_success = runs_ok and queue_leases_clear and not four_seed["errors"] and not controlled_summary["errors"]
    aggregate = {
        "schema": AGGREGATE_SCHEMA,
        "owner": OWNER, "group": GROUP,
        "artifact_root": rel_posix(ARTIFACT_ROOT),
        "teacher_manifest": {"path": rel_posix(ARTIFACT_ROOT / "teacher_manifest.json"), "sha256": sha256_file(ARTIFACT_ROOT / "teacher_manifest.json"), "aggregation": manifest["aggregation"], "members": [{"name": m["name"], "seed": m["seed"], "family": m["family"], "checkpoint_sha256": m["checkpoint_sha256"], "bytes": m["bytes"]} for m in manifest["members"]]},
        "extra_students_manifest": {"path": rel_posix(ARTIFACT_ROOT / "extra_students_manifest.json"), "sha256": sha256_file(ARTIFACT_ROOT / "extra_students_manifest.json"), "members": [{"name": m["name"], "seed": m["seed"], "corrupt_seed": m["corrupt_seed"], "checkpoint_sha256": m["checkpoint_sha256"], "bytes": m["bytes"], "source_artifact": m["source_artifact"], "source_run": m["source_run"]} for m in extra_manifest["members"]]},
        "published_reference_path": rel_posix(ARTIFACT_ROOT / "published_reference.json"),
        "published_reference_sha256": sha256_file(ARTIFACT_ROOT / "published_reference.json"),
        "runs": run_summaries,
        "four_seed_student_comparison": four_seed,
        "teacher_top6_same_run_comparison": teacher_top6,
        "controlled_latency_summary": controlled_summary,
        "findings": {"four_seed_stability": stability_finding, "latency": latency_finding},
        "overall_success": overall_success,
        "queue": {"audit": st["audit"], "revision": st["plan"]["revision"], "lease_count": len(st["leases"]), "leases": st["leases"], "our_active_leases": our_active, "digest": st["digest"], "queue_leases_clear": queue_leases_clear},
    }
    (ARTIFACT_ROOT / "aggregate.json").write_text(json.dumps(aggregate, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    log(json.dumps({"schema": AGGREGATE_SCHEMA, "overall_success": overall_success, "classification": stability_finding["classification"], "four_seed_summary": four_seed["summary"], "latency_classifications": [{"student": c["student"], "teacher": c["teacher"], "median_p95_delta_ms": c["median_round_p95_delta_ms"], "classification": c["descriptive_classification"]} for c in latency_finding["comparisons"]], "queue": aggregate["queue"]}, ensure_ascii=False, indent=2))
    return 0 if overall_success else 1

if __name__ == "__main__":
    raise SystemExit(main())
